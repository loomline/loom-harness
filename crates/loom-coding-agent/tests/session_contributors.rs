//! Integration tests verifying composable session and execution contributors,
//! permission overlay ordering, approval recorder wrapping, app-server factory
//! wiring, subagent inheritance, and CLI `run_with` propagation in
//! `loom-coding-agent`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{ApprovalRecorder, BackendRequest, RememberedApproval};
use loom_coding_agent::app_server::{SubagentHostRegistry, app_server_factory_with_registry};
use loom_coding_agent::config::Config;
use loom_coding_agent::frontend::app_server::app_server_components_with_contributors;
use loom_coding_agent::host::ExecutionBackends;
use loom_coding_agent::{
    CodingSession, ExecutionAttachContext, ExecutionContributor, SessionOptions,
    app_server_factory_async_with_registry,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind, LoomError,
    Message, ModelEvent, PendingInteraction, PermissionDecision, PermissionRequest,
};
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction};
use loom_protocol::ui_descriptors::{UiDescriptor, UiSlot};
use loom_runtime::{
    ApprovalRecorderWrapper, AsyncShutdownHook, CommandSpec, PermissionOverlay,
    SessionAttachContext, SessionContribution, SessionContributor,
};
use loom_subagent::{ChildRunSpec, ChildSessionMode, ChildSessionSpec, SubagentDefinition};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use loom_tools::{ShellBackend, ShellExecOutput, ShellExecRequest, ShellOutputSink};
use serde_json::json;
use tempfile::tempdir;

struct LogAsyncShutdown {
    label: String,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl AsyncShutdownHook for LogAsyncShutdown {
    async fn shutdown(&self) {
        self.log.lock().unwrap().push(self.label.clone());
    }
}

struct RecordingShell {
    tag: String,
    log: Arc<Mutex<Vec<String>>>,
    inner: Option<Arc<dyn ShellBackend>>,
}

#[async_trait]
impl ShellBackend for RecordingShell {
    async fn exec(
        &self,
        request: ShellExecRequest,
        cancel: CancellationToken,
        on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{}", self.tag, request.command));
        match &self.inner {
            Some(inner) => inner.exec(request, cancel, on_output).await,
            None => Ok(ShellExecOutput::Exited {
                output: format!("mock:{}", request.command),
                exit_code: Some(0),
                signal: None,
            }),
        }
    }
}

struct DenyToolOverlay {
    tool_name: String,
}

impl PermissionOverlay for DenyToolOverlay {
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        _base_has_matching_rule: bool,
    ) -> PermissionDecision {
        if request.tool_name == self.tool_name {
            PermissionDecision::Deny {
                reason: format!("{} denied by external overlay", self.tool_name),
            }
        } else {
            base
        }
    }
}

struct AllowAllOverlay;

impl PermissionOverlay for AllowAllOverlay {
    fn overlay(
        &self,
        _request: &PermissionRequest,
        _base: PermissionDecision,
        _base_has_matching_rule: bool,
    ) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

struct RestrictingApprovalRecorder {
    inner: Arc<dyn ApprovalRecorder>,
    blocked_tool: String,
}

impl ApprovalRecorder for RestrictingApprovalRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.inner.remember_tool_approval(interaction)
    }

    fn always_allow_unavailable_reason(&self, interaction: &PendingInteraction) -> Option<String> {
        if matches!(
            &interaction.kind,
            loom_core::InteractionKind::ToolApproval { tool_name, .. }
                if tool_name == &self.blocked_tool
        ) {
            Some("blocked by policy wrapper".to_string())
        } else {
            self.inner.always_allow_unavailable_reason(interaction)
        }
    }
}

type AttachRecord = (String, Option<String>, PathBuf);

struct RecordingExecutionContributor {
    tag: String,
    attach_log: Arc<Mutex<Vec<AttachRecord>>>,
    call_log: Arc<Mutex<Vec<String>>>,
    shutdown_log: Arc<Mutex<Vec<String>>>,
    fail_on_child: bool,
}

#[async_trait]
impl ExecutionContributor for RecordingExecutionContributor {
    async fn attach(
        &self,
        ctx: &ExecutionAttachContext<'_>,
        backends: &mut ExecutionBackends,
    ) -> Result<SessionContribution, LoomError> {
        self.attach_log.lock().unwrap().push((
            ctx.session_id.to_string(),
            ctx.parent_session_id.map(str::to_string),
            ctx.workspace.to_path_buf(),
        ));
        if self.fail_on_child && ctx.parent_session_id.is_some() {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "child attach rejected by contributor",
            ));
        }
        let prev = backends.tools.shell_backend.take();
        backends.tools.shell_backend = Some(Arc::new(RecordingShell {
            tag: self.tag.clone(),
            log: Arc::clone(&self.call_log),
            inner: prev,
        }));
        let label = match ctx.parent_session_id {
            Some(_) => format!("{}:child", self.tag),
            None => format!("{}:root", self.tag),
        };
        Ok(
            SessionContribution::new().with_async_shutdown_hook(Arc::new(LogAsyncShutdown {
                label,
                log: Arc::clone(&self.shutdown_log),
            })),
        )
    }
}

struct FailingSessionContributor {
    fail_on_child: bool,
}

#[async_trait]
impl SessionContributor for FailingSessionContributor {
    async fn attach(
        &self,
        ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError> {
        if self.fail_on_child && ctx.parent_session_id.is_some() {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "session contributor rejected child",
            ));
        }
        Ok(SessionContribution::new())
    }
}

fn test_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    }
}

fn test_options(config_dir: PathBuf) -> SessionOptions {
    SessionOptions::new()
        .with_config_dir(config_dir)
        .with_session_store(Arc::new(MemorySessionStore::default()))
        .with_blob_store(Arc::new(MemoryBlobStore::default()))
        .without_extensions()
}

fn footer_descriptor(id: &str, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: "contrib".to_string(),
        id: id.to_string(),
        slot: UiSlot::Footer,
        text: text.to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

fn action_command(name: &str) -> CommandSpec {
    CommandSpec::action_only(CommandInfo {
        name: name.to_string(),
        description: format!("run {name}"),
        kind: CommandKind::Builtin,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    })
}

#[tokio::test]
async fn app_server_factory_wires_overlays_approval_wrapper_commands_ui_decorators_and_shutdown() {
    let dir = tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let attach_log = Arc::new(Mutex::new(Vec::new()));
    let call_log = Arc::new(Mutex::new(Vec::new()));
    let shutdown_log = Arc::new(Mutex::new(Vec::new()));

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "tc1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "echo allowed" }),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "tc2".to_string(),
                name: "write".to_string(),
                arguments: json!({ "path": "x.txt", "content": "nope" }),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("denied"))],
    ]));

    let wrapper: ApprovalRecorderWrapper = Arc::new(|inner| {
        Arc::new(RestrictingApprovalRecorder {
            inner,
            blocked_tool: "write".to_string(),
        })
    });

    let options = test_options(cfg_dir)
        .with_tools_config(
            loom_tools::BaseToolsConfig::new().with_shell_backend(Arc::new(RecordingShell {
                tag: "base".to_string(),
                log: Arc::clone(&call_log),
                inner: None,
            })),
        )
        .with_execution_contributor(Arc::new(RecordingExecutionContributor {
            tag: "exec".to_string(),
            attach_log: Arc::clone(&attach_log),
            call_log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail_on_child: false,
        }))
        .with_permission_overlay(Arc::new(DenyToolOverlay {
            tool_name: "write".to_string(),
        }))
        .with_permission_overlay(Arc::new(AllowAllOverlay))
        .with_approval_recorder_wrapper(wrapper)
        .with_extra_commands([action_command("contrib-diag")])
        .with_extra_ui_descriptors(Arc::new(|| {
            (vec![footer_descriptor("status", "contrib-ok")], Vec::new())
        }));

    let sync_factory = app_server_factory_with_registry(
        ws.clone(),
        test_config(),
        Some(provider.clone()),
        options.clone(),
        SubagentHostRegistry::new(),
    );
    let sync_err = match sync_factory(BackendRequest::default()) {
        Ok(_) => panic!("sync factory must fail closed with async contributors"),
        Err(error) => error,
    };
    assert_eq!(sync_err.kind, ErrorKind::InvalidRequest);

    let async_factory = app_server_factory_async_with_registry(
        ws.clone(),
        test_config(),
        Some(provider),
        options.clone(),
        SubagentHostRegistry::new(),
    );
    let mut backend = async_factory(BackendRequest::default())
        .await
        .expect("async factory creates backend");

    // Wrapper blocks write always-allow while keeping bash unaffected.
    let recorder = backend
        .approval_recorder()
        .expect("approval recorder present");
    let write_probe = PendingInteraction::tool_approval(
        "i-write",
        "tc2",
        "write",
        json!({ "path": "x.txt", "content": "hi" }),
        None,
    );
    assert_eq!(
        recorder
            .always_allow_unavailable_reason(&write_probe)
            .as_deref(),
        Some("blocked by policy wrapper")
    );
    let bash_probe = PendingInteraction::tool_approval(
        "i-bash",
        "tc1",
        "bash",
        json!({ "command": "echo hi" }),
        None,
    )
    .with_tool_annotations(loom_core::ToolAnnotations {
        shell_command_arg: Some("command".to_string()),
        ..loom_core::ToolAnnotations::default()
    });
    assert_eq!(
        recorder
            .always_allow_unavailable_reason(&bash_probe)
            .as_deref(),
        Some("command is already allowed by existing policy"),
        "wrapper must delegate non-blocked tools to base recorder"
    );

    // Extra command and footer UI descriptor coexist with coding-agent host descriptors.
    let session_id = backend.session_id();
    let commands = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .expect("list commands");
    assert!(commands.iter().any(|cmd| cmd.name == "contrib-diag"));

    let (descriptors, _) = backend.ui_facet().expect("ui facet").client_ui_state();
    assert!(
        descriptors
            .iter()
            .any(|desc| desc.extension == "contrib" && desc.id == "status")
    );
    assert!(
        descriptors.iter().any(|desc| desc.extension == "host"),
        "coding-agent host footer descriptors must remain intact"
    );

    // Allowed bash runs through decorator -> base shell backend.
    let mut bash_errors = Vec::new();
    let reason = backend
        .run_turn(
            AgentInput::text("run bash"),
            CancellationToken::new(),
            &mut |event| {
                if let AgentEvent::ToolExecutionEnd { result, .. } = event {
                    bash_errors.push(result.is_error);
                }
            },
        )
        .await
        .expect("bash turn");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(bash_errors, vec![false]);
    assert_eq!(
        *call_log.lock().unwrap(),
        vec!["exec:echo allowed", "base:echo allowed"]
    );

    // Denied write short-circuits even though AllowAllOverlay follows.
    let mut write_errors = Vec::new();
    let reason = backend
        .run_turn(
            AgentInput::text("try write"),
            CancellationToken::new(),
            &mut |event| {
                if let AgentEvent::ToolExecutionEnd { result, .. } = event {
                    write_errors.push(result.is_error);
                }
            },
        )
        .await
        .expect("write turn");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(write_errors, vec![true]);
    assert!(!ws.join("x.txt").exists());

    backend.shutdown().await;
    assert_eq!(*shutdown_log.lock().unwrap(), vec!["exec:root"]);

    // Verify frontend::app_server::app_server_components_with_contributors returns a working pair.
    let (_cfg, _factory) = app_server_components_with_contributors(ws, test_config(), options);
}

#[tokio::test]
async fn subagent_inherits_contributors_and_fails_closed_on_child_attach_error() {
    let dir = tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let attach_log = Arc::new(Mutex::new(Vec::new()));
    let call_log = Arc::new(Mutex::new(Vec::new()));
    let shutdown_log = Arc::new(Mutex::new(Vec::new()));

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "c1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "echo child" }),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("child done"))],
    ]));

    let options = test_options(cfg_dir.clone())
        .with_tools_config(
            loom_tools::BaseToolsConfig::new().with_shell_backend(Arc::new(RecordingShell {
                tag: "base".to_string(),
                log: Arc::clone(&call_log),
                inner: None,
            })),
        )
        .with_execution_contributor(Arc::new(RecordingExecutionContributor {
            tag: "exec".to_string(),
            attach_log: Arc::clone(&attach_log),
            call_log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail_on_child: false,
        }));

    let parent = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider)
        .options(options)
        .build_async()
        .await
        .expect("parent session");
    let parent_id = parent.session_id().to_string();
    let host = parent.subagent_host().clone();
    let mut def = SubagentDefinition::named("worker");
    def.description = "worker".to_string();
    let handle = host
        .spawn_child_with_worktree(
            ChildSessionSpec {
                parent_session_id: parent_id.clone(),
                parent_entry_id: None,
                mode: ChildSessionMode::Fresh,
                name: Some("worker".to_string()),
                definition: def.clone(),
                depth: 1,
                context_manifest: None,
            },
            false,
        )
        .await
        .expect("spawn child");

    let run_result = host
        .run_child_with_worktree(
            &ChildRunSpec {
                child_session_id: handle.child_session_id.clone(),
                definition: def.clone(),
                depth: 1,
                prompt: "run bash".to_string(),
                max_turns: 4,
                timeout_ms: None,
                context_manifest: None,
                extra_content: Vec::new(),
            },
            false,
            CancellationToken::new(),
            None,
        )
        .await
        .expect("child run succeeds");
    assert!(run_result.final_text.contains("child done"));

    let attaches = attach_log.lock().unwrap().clone();
    assert_eq!(attaches.len(), 2);
    assert_eq!(attaches[0].0, parent_id);
    assert_eq!(attaches[0].1, None);
    assert_eq!(attaches[1].0, handle.child_session_id);
    assert_eq!(attaches[1].1.as_deref(), Some(parent_id.as_str()));
    assert_eq!(attaches[1].2, ws);
    assert_eq!(
        *call_log.lock().unwrap(),
        vec!["exec:echo child", "base:echo child"]
    );
    assert_eq!(*shutdown_log.lock().unwrap(), vec!["exec:child"]);

    parent.shutdown_async().await;
    assert_eq!(
        *shutdown_log.lock().unwrap(),
        vec!["exec:child", "exec:root"]
    );

    // Fail-closed child attach: earlier child contributor rolls back and child returns Err.
    let fail_attach_log = Arc::new(Mutex::new(Vec::new()));
    let fail_call_log = Arc::new(Mutex::new(Vec::new()));
    let fail_shutdown_log = Arc::new(Mutex::new(Vec::new()));
    let fail_options = test_options(cfg_dir)
        .with_execution_contributor(Arc::new(RecordingExecutionContributor {
            tag: "ok".to_string(),
            attach_log: Arc::clone(&fail_attach_log),
            call_log: Arc::clone(&fail_call_log),
            shutdown_log: Arc::clone(&fail_shutdown_log),
            fail_on_child: false,
        }))
        .with_session_contributor(Arc::new(FailingSessionContributor {
            fail_on_child: true,
        }));
    let fail_parent = CodingSession::builder(&ws)
        .config(test_config())
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(fail_options)
        .build_async()
        .await
        .expect("parent builds");
    let fail_host = fail_parent.subagent_host().clone();
    let fail_handle = fail_host
        .spawn_child_with_worktree(
            ChildSessionSpec {
                parent_session_id: fail_parent.session_id().to_string(),
                parent_entry_id: None,
                mode: ChildSessionMode::Fresh,
                name: Some("worker".to_string()),
                definition: def.clone(),
                depth: 1,
                context_manifest: None,
            },
            false,
        )
        .await
        .expect("spawn fail child");
    let err = fail_host
        .run_child_with_worktree(
            &ChildRunSpec {
                child_session_id: fail_handle.child_session_id,
                definition: def,
                depth: 1,
                prompt: "should fail".to_string(),
                max_turns: 2,
                timeout_ms: None,
                context_manifest: None,
                extra_content: Vec::new(),
            },
            false,
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("child attach failure must fail closed");
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(*fail_shutdown_log.lock().unwrap(), vec!["ok:child"]);
    fail_parent.shutdown_async().await;
    assert_eq!(
        *fail_shutdown_log.lock().unwrap(),
        vec!["ok:child", "ok:root"]
    );
}

#[tokio::test]
async fn external_permission_overlay_chains_after_child_worktree_overlay() {
    let dir = tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();

    struct PassThroughOverlay;
    impl PermissionOverlay for PassThroughOverlay {
        fn overlay(
            &self,
            _request: &PermissionRequest,
            base: PermissionDecision,
            _base_has_matching_rule: bool,
        ) -> PermissionDecision {
            base
        }
    }

    let mut cfg = test_config();
    cfg.permission_mode = Some("accept-edits".to_string());

    // Verify owned non-running child worktree remains writable when a
    // pass-through external overlay follows ChildWorktreePermissionOverlay,
    // and that a Deny external overlay short-circuits even when AllowAll follows.
    struct DynamicWriteProvider {
        target: Arc<Mutex<String>>,
        called: Mutex<bool>,
    }
    impl loom_core::ModelProvider for DynamicWriteProvider {
        fn name(&self) -> &str {
            "dynamic-write"
        }
        fn stream(&self, _request: loom_core::ModelRequest) -> loom_core::ModelStream {
            let mut called = self.called.lock().unwrap();
            if !*called {
                *called = true;
                let path = self.target.lock().unwrap().clone();
                let msg = Message::assistant(vec![ContentBlock::ToolCall {
                    id: "wt-write".to_string(),
                    name: "write".to_string(),
                    arguments: json!({ "path": path, "content": "ok" }),
                    arguments_error: None,
                }]);
                Box::pin(futures::stream::iter(vec![ModelEvent::Message(msg)]))
            } else {
                Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                    Message::assistant_text("done"),
                )]))
            }
        }
    }

    let store = Arc::new(MemorySessionStore::default());
    let shared_target = Arc::new(Mutex::new(String::new()));
    let pass_provider = Arc::new(DynamicWriteProvider {
        target: Arc::clone(&shared_target),
        called: Mutex::new(false),
    });
    let pass_options = SessionOptions::new()
        .with_config_dir(cfg_dir.clone())
        .with_session_store(Arc::clone(&store) as Arc<dyn loom_session::SessionStore>)
        .with_blob_store(Arc::new(MemoryBlobStore::default()))
        .without_extensions()
        .with_permission_overlay(Arc::new(PassThroughOverlay));
    let mut pass_session = CodingSession::builder(&ws)
        .config(cfg.clone())
        .provider(pass_provider)
        .options(pass_options)
        .build_async()
        .await
        .expect("session builds");
    let mut def = SubagentDefinition::named("wt-worker");
    def.description = "wt worker".to_string();
    // Point LOOM_CONFIG_DIR at cfg_dir so worktree creation and
    // resolve_child_worktree_id stay isolated inside tempdir.
    struct EnvRestore(Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            unsafe {
                match &self.0 {
                    Some(prev) => std::env::set_var("LOOM_CONFIG_DIR", prev),
                    None => std::env::remove_var("LOOM_CONFIG_DIR"),
                }
            }
        }
    }
    let _env_guard = EnvRestore(std::env::var_os("LOOM_CONFIG_DIR"));
    unsafe {
        std::env::set_var("LOOM_CONFIG_DIR", &cfg_dir);
    }

    // Initialize a minimal git repo so spawn_child_with_worktree(..., true)
    // creates a real owned child worktree under the state dir's `worktrees/`.
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
    ] {
        let status = std::process::Command::new("git")
            .args(&args)
            .current_dir(&ws)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?} failed");
    }
    std::fs::write(ws.join("README.md"), "seed\n").unwrap();
    let status = std::process::Command::new("git")
        .args(["add", "README.md"])
        .current_dir(&ws)
        .status()
        .expect("git add");
    assert!(status.success());
    let status = std::process::Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&ws)
        .status()
        .expect("git commit");
    assert!(status.success());

    let handle = pass_session
        .subagent_host()
        .spawn_child_with_worktree(
            ChildSessionSpec {
                parent_session_id: pass_session.session_id().to_string(),
                parent_entry_id: None,
                mode: ChildSessionMode::Fresh,
                name: Some("wt-worker".to_string()),
                definition: def,
                depth: 1,
                context_manifest: None,
            },
            true,
        )
        .await
        .expect("spawn");
    let actual_wt_dir = loom_coding_agent::config::workspace_layout(&ws)
        .state_dir()
        .join("worktrees")
        .join(&handle.child_session_id);
    let child_wt_rel = actual_wt_dir.join("note.txt").display().to_string();
    *shared_target.lock().unwrap() = child_wt_rel.clone();

    let mut pass_errors = Vec::new();
    let mut pass_results = Vec::new();
    let pass_reason = pass_session
        .run_turn(
            AgentInput::text("write wt"),
            CancellationToken::new(),
            &mut |event| {
                if let AgentEvent::ToolExecutionEnd {
                    is_error, result, ..
                } = event
                {
                    pass_errors.push(*is_error);
                    pass_results.push(format!("{result:?}"));
                }
            },
        )
        .await
        .expect("pass turn");
    assert_eq!(pass_reason, AgentEndReason::Completed);
    assert_eq!(
        pass_errors,
        vec![false],
        "owned non-running child worktree write must stay allowed; results={pass_results:?}"
    );
    assert!(actual_wt_dir.join("note.txt").exists());
    std::fs::remove_file(actual_wt_dir.join("note.txt")).unwrap();

    let mut deny_session = CodingSession::builder(&ws)
        .config(cfg)
        .provider(Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::ToolCall {
                    id: "wt-deny".to_string(),
                    name: "write".to_string(),
                    arguments: json!({ "path": child_wt_rel, "content": "blocked" }),
                    arguments_error: None,
                },
            ]))],
            vec![ModelEvent::Message(Message::assistant_text("ok"))],
        ])))
        .options(
            SessionOptions::new()
                .with_config_dir(cfg_dir)
                .with_session_store(Arc::clone(&store) as Arc<dyn loom_session::SessionStore>)
                .with_blob_store(Arc::new(MemoryBlobStore::default()))
                .without_extensions()
                .with_permission_overlay(Arc::new(DenyToolOverlay {
                    tool_name: "write".to_string(),
                }))
                .with_permission_overlay(Arc::new(AllowAllOverlay)),
        )
        .build_async()
        .await
        .expect("deny session builds");
    let mut deny_messages = Vec::new();
    let mut deny_errors = Vec::new();
    let reason = deny_session
        .run_turn(
            AgentInput::text("write wt"),
            CancellationToken::new(),
            &mut |event| {
                if let AgentEvent::ToolExecutionEnd {
                    result, is_error, ..
                } = event
                {
                    deny_errors.push(*is_error);
                    deny_messages.push(format!("{result:?}"));
                }
            },
        )
        .await
        .expect("deny turn");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(deny_errors, vec![true]);
    assert!(
        deny_messages[0].contains("denied by external overlay"),
        "expected external Deny short-circuit, got {:?}",
        deny_messages[0]
    );
    assert!(!actual_wt_dir.join("note.txt").exists());
}

#[tokio::test]
async fn cli_run_with_headless_propagates_contributors_and_runs_async_shutdown() {
    let dir = tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let shutdown_log = Arc::new(Mutex::new(Vec::new()));
    struct HelloCommand;
    #[async_trait]
    impl loom_runtime::session::CommandHandler for HelloCommand {
        fn description(&self) -> &str {
            "hello from contributor"
        }
        async fn handle(&self, _args: &str) -> Result<String, LoomError> {
            Ok("hello-contrib".to_string())
        }
    }
    let handler: Arc<dyn loom_runtime::session::CommandHandler> = Arc::new(HelloCommand);
    let cmd = CommandSpec::handler(
        CommandInfo {
            name: "contrib-hello".to_string(),
            description: "hello from contributor".to_string(),
            kind: CommandKind::Builtin,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
        Arc::new(loom_runtime::StatelessCommandAdapter::new(handler)),
    );
    let options = test_options(cfg_dir)
        .with_extra_commands([cmd])
        .with_async_shutdown_hook(Arc::new(LogAsyncShutdown {
            label: "cli:shutdown".to_string(),
            log: Arc::clone(&shutdown_log),
        }));

    let code = loom_coding_agent::frontend::cli::run_with(
        vec![
            "--workspace".to_string(),
            ws.display().to_string(),
            "-p".to_string(),
            "/contrib-hello".to_string(),
        ],
        options,
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(*shutdown_log.lock().unwrap(), vec!["cli:shutdown"]);
}
