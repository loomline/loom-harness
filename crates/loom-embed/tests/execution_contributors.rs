//! Integration tests for async session contributors, execution-backend
//! decorator stacking, rollback ordering, async shutdown, and app-server
//! composition in `loom-embed` (without `loom-coding-agent`).

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_app_client::{ClientConfig, connect_stream};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, LoomError, Message,
    ModelEvent, PendingInteraction, PermissionDecision, PermissionRequest,
};
use loom_embed::{
    ApprovalRecorderWrapper, AsyncShutdownHook, BackendRequest, CommandSpec, EmbeddingBuilder,
    ExecutionAttachContext, ExecutionBackends, ExecutionContributor, LaunchAuthorityDescriptor,
    ModelCatalog, PermissionOverlay, RunningTask, RuntimeConfig, SessionAttachContext,
    SessionContribution, SessionContributor, ShellBackend, ShellExecOutput, ShellExecRequest,
    ShellOutputSink, TaskBackend, TaskExit, TaskOutcome, TaskOutputSink, TaskSpec,
};
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction};
use loom_protocol::ui_descriptors::{UiDescriptor, UiSlot};
use loom_session::SessionStore;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;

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

struct LogSyncShutdown {
    label: String,
    log: Arc<Mutex<Vec<String>>>,
}

impl loom_embed::ShutdownHook for LogSyncShutdown {
    fn shutdown(&self) {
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
                output: format!("executed:{}", request.command),
                exit_code: Some(0),
                signal: None,
            }),
        }
    }
}

struct DoneTask;

impl RunningTask for DoneTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        Box::pin(async { Ok(TaskOutcome::Exited(TaskExit::code(0))) })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        Box::pin(async { Ok(()) })
    }
}

struct RecordingTaskBackend {
    tag: String,
    log: Arc<Mutex<Vec<String>>>,
    inner: Option<Arc<dyn TaskBackend>>,
}

impl TaskBackend for RecordingTaskBackend {
    fn spawn(
        &self,
        spec: TaskSpec,
        cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{}", self.tag, spec.label));
        match &self.inner {
            Some(inner) => inner.spawn(spec, cancel, output),
            None => Box::pin(async { Ok(Box::new(DoneTask) as Box<dyn RunningTask>) }),
        }
    }
}

struct ShellAndTaskDecorator {
    tag: String,
    log: Arc<Mutex<Vec<String>>>,
    shutdown_log: Arc<Mutex<Vec<String>>>,
    fail: bool,
}

#[async_trait]
impl ExecutionContributor for ShellAndTaskDecorator {
    async fn attach(
        &self,
        _ctx: &ExecutionAttachContext<'_>,
        backends: &mut ExecutionBackends,
    ) -> Result<SessionContribution, LoomError> {
        let prev_shell = backends.tools.shell_backend.take();
        backends.tools.shell_backend = Some(Arc::new(RecordingShell {
            tag: format!("shell:{}", self.tag),
            log: Arc::clone(&self.log),
            inner: prev_shell,
        }));
        let prev_task = backends.task_backend.take();
        backends.task_backend = Some(Arc::new(RecordingTaskBackend {
            tag: format!("task:{}", self.tag),
            log: Arc::clone(&self.log),
            inner: prev_task,
        }));
        if self.fail {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!("contributor {} failed", self.tag),
            ));
        }
        Ok(
            SessionContribution::new().with_async_shutdown_hook(Arc::new(LogAsyncShutdown {
                label: format!("exec:{}", self.tag),
                log: Arc::clone(&self.shutdown_log),
            })),
        )
    }
}

struct SessionShutdownContributor {
    label: String,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SessionContributor for SessionShutdownContributor {
    async fn attach(
        &self,
        _ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError> {
        Ok(
            SessionContribution::new().with_async_shutdown_hook(Arc::new(LogAsyncShutdown {
                label: self.label.clone(),
                log: Arc::clone(&self.log),
            })),
        )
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
                reason: format!("{} denied by overlay", self.tool_name),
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

struct BlockAlwaysAllowRecorder {
    inner: Arc<dyn loom_app_server::ApprovalRecorder>,
    reason: String,
}

impl loom_app_server::ApprovalRecorder for BlockAlwaysAllowRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn loom_app_server::RememberedApproval>, LoomError> {
        self.inner.remember_tool_approval(interaction)
    }

    fn always_allow_unavailable_reason(&self, _interaction: &PendingInteraction) -> Option<String> {
        Some(self.reason.clone())
    }
}

fn base_builder(
    provider: Arc<dyn loom_core::ModelProvider>,
    session_store: Arc<MemorySessionStore>,
) -> EmbeddingBuilder {
    EmbeddingBuilder::in_memory()
        .with_config(RuntimeConfig {
            model: Some("claude-sonnet-4-5".to_string()),
            provider: Some("anthropic".to_string()),
            permission_mode: Some("bypass".to_string()),
            ..RuntimeConfig::default()
        })
        .with_model_catalog(ModelCatalog::builtin())
        .with_provider(provider)
        .with_session_store(session_store)
        .with_blob_store(Arc::new(MemoryBlobStore::default()))
}

#[tokio::test]
async fn stacked_execution_decorators_wrap_tools_and_task_backends() {
    let call_log = Arc::new(Mutex::new(Vec::new()));
    let shutdown_log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "tc1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "echo hi" }),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let store = Arc::new(MemorySessionStore::default());
    let base_shell = Arc::new(RecordingShell {
        tag: "shell:base".to_string(),
        log: Arc::clone(&call_log),
        inner: None,
    });
    let base_task = Arc::new(RecordingTaskBackend {
        tag: "task:base".to_string(),
        log: Arc::clone(&call_log),
        inner: None,
    });
    let tools_cfg = loom_embed::BaseToolsConfig::new().with_shell_backend(base_shell);

    let builder = base_builder(provider, store)
        .with_tools_config(tools_cfg)
        .with_task_backend(base_task)
        .with_execution_contributor(Arc::new(ShellAndTaskDecorator {
            tag: "inner".to_string(),
            log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail: false,
        }))
        .with_execution_contributor(Arc::new(ShellAndTaskDecorator {
            tag: "outer".to_string(),
            log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail: false,
        }));

    let sync_err = match builder.build_session() {
        Ok(_) => panic!("sync build_session must fail closed when async contributors exist"),
        Err(error) => error,
    };
    assert_eq!(sync_err.kind, ErrorKind::InvalidRequest);

    let mut session = builder
        .build_session_async()
        .await
        .expect("async build succeeds");
    let mut events: Vec<AgentEvent> = Vec::new();
    let reason = session
        .run_turn(loom_embed::TurnRequest::new("run bash").with_on_event(
            &mut |event: &AgentEvent| {
                events.push(event.clone());
            },
        ))
        .await
        .expect("turn succeeds");
    assert_eq!(reason, AgentEndReason::Completed);

    let registry = session.task_registry().expect("task registry installed");
    let authority = LaunchAuthorityDescriptor::new(session.session_id(), "bg", "digest", 0);
    let _task = registry
        .spawn(TaskSpec::new(
            session.session_id(),
            "bg",
            "build",
            json!({}),
            authority,
        ))
        .await
        .expect("task spawn succeeds");

    let recorded = call_log.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "shell:outer:echo hi",
            "shell:inner:echo hi",
            "shell:base:echo hi",
            "task:outer:build",
            "task:inner:build",
            "task:base:build",
        ]
    );

    session.close().await;
    assert_eq!(
        *shutdown_log.lock().unwrap(),
        vec!["exec:outer", "exec:inner"]
    );
}

#[tokio::test]
async fn async_contributor_failure_rolls_back_in_reverse_order() {
    let call_log = Arc::new(Mutex::new(Vec::new()));
    let shutdown_log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let store = Arc::new(MemorySessionStore::default());

    let builder = base_builder(provider, Arc::clone(&store))
        .with_execution_contributor(Arc::new(ShellAndTaskDecorator {
            tag: "a".to_string(),
            log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail: false,
        }))
        .with_session_contributor(Arc::new(SessionShutdownContributor {
            label: "sess:b".to_string(),
            log: Arc::clone(&shutdown_log),
        }))
        .with_execution_contributor(Arc::new(ShellAndTaskDecorator {
            tag: "c".to_string(),
            log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail: true,
        }));

    let err = match builder.build_session_async().await {
        Ok(_) => panic!("failing contributor must abort session construction"),
        Err(error) => error,
    };
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(*shutdown_log.lock().unwrap(), vec!["sess:b", "exec:a"]);
    assert!(
        store.list().expect("list sessions").is_empty(),
        "failed session creation must clean up persisted session"
    );
}

#[tokio::test]
async fn embedded_session_close_runs_async_shutdown_once_without_drop_double_fire() {
    let shutdown_log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let store = Arc::new(MemorySessionStore::default());

    let builder = base_builder(provider, store)
        .with_hooks(
            loom_embed::RuntimeHooks::new().add_shutdown_hook(Arc::new(LogSyncShutdown {
                label: "s1".to_string(),
                log: Arc::clone(&shutdown_log),
            })),
        )
        .with_async_shutdown_hook(Arc::new(LogAsyncShutdown {
            label: "h1".to_string(),
            log: Arc::clone(&shutdown_log),
        }))
        .with_async_shutdown_hook(Arc::new(LogAsyncShutdown {
            label: "h2".to_string(),
            log: Arc::clone(&shutdown_log),
        }))
        .with_session_contributor(Arc::new(SessionShutdownContributor {
            label: "h3".to_string(),
            log: Arc::clone(&shutdown_log),
        }));

    let session = builder.build_session_async().await.expect("build");
    session.close().await;
    assert_eq!(*shutdown_log.lock().unwrap(), vec!["h3", "h2", "h1", "s1"]);
}

#[tokio::test]
async fn app_server_async_factory_enforces_overlays_wrapper_and_shutdown() {
    let call_log = Arc::new(Mutex::new(Vec::new()));
    let shutdown_log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "tc1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "rm -rf /" }),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("blocked"))],
    ]));
    let store = Arc::new(MemorySessionStore::default());
    let wrapper: ApprovalRecorderWrapper = Arc::new(|inner| {
        Arc::new(BlockAlwaysAllowRecorder {
            inner,
            reason: "blocked by contributor".to_string(),
        })
    });

    let builder = base_builder(provider, store)
        .with_default_tools()
        .with_permission_overlay(Arc::new(DenyToolOverlay {
            tool_name: "bash".to_string(),
        }))
        .with_permission_overlay(Arc::new(AllowAllOverlay))
        .with_approval_recorder_wrapper(wrapper)
        .with_command_specs([CommandSpec::action_only(CommandInfo {
            name: "diag".to_string(),
            description: "run diag".to_string(),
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
        })])
        .with_ui_descriptors_provider(Arc::new(|| {
            (
                vec![UiDescriptor {
                    extension: "contrib".to_string(),
                    id: "contrib.footer".to_string(),
                    slot: UiSlot::Footer,
                    text: "contrib".to_string(),
                    title: None,
                    detail: None,
                    level: None,
                    progress: None,
                    custom_type: None,
                    ephemeral: false,
                    ttl_ms: None,
                    lines: Vec::new(),
                }],
                Vec::new(),
            )
        }))
        .with_execution_contributor(Arc::new(ShellAndTaskDecorator {
            tag: "srv".to_string(),
            log: Arc::clone(&call_log),
            shutdown_log: Arc::clone(&shutdown_log),
            fail: false,
        }));

    let sync_factory_err = match builder.session_factory() {
        Ok(_) => panic!("sync session_factory must fail closed when async contributors exist"),
        Err(error) => error,
    };
    assert_eq!(sync_factory_err.kind, ErrorKind::InvalidRequest);

    let (_cfg, factory) = builder
        .build_app_server_async()
        .expect("build_app_server_async succeeds");
    let mut backend = factory(BackendRequest::default())
        .await
        .expect("factory creates backend");

    let recorder = backend
        .approval_recorder()
        .expect("approval recorder present");
    let probe = PendingInteraction::tool_approval("i1", "tc1", "bash", json!({}), None);
    assert_eq!(
        recorder.always_allow_unavailable_reason(&probe).as_deref(),
        Some("blocked by contributor")
    );

    let session_id = backend.session_id();
    let commands = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .expect("list commands");
    assert!(commands.iter().any(|cmd| cmd.name == "diag"));

    let (descriptors, _) = backend.ui_facet().expect("ui facet").client_ui_state();
    assert!(
        descriptors
            .iter()
            .any(|desc| desc.id == "contrib.footer" && desc.slot == UiSlot::Footer)
    );

    let mut tool_errors = Vec::new();
    let reason = backend
        .run_turn(
            loom_core::AgentInput::text("try bash"),
            CancellationToken::new(),
            &mut |event| {
                if let AgentEvent::ToolExecutionEnd { result, .. } = event {
                    tool_errors.push(result.is_error);
                }
            },
        )
        .await
        .expect("turn finishes");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(tool_errors, vec![true]);
    assert!(
        call_log.lock().unwrap().is_empty(),
        "denied bash call must never reach shell backend"
    );

    backend.shutdown().await;
    assert_eq!(*shutdown_log.lock().unwrap(), vec!["exec:srv"]);

    // Verify serve_app_server_async initializes over duplex stream.
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let builder_clone = builder.clone();
    let server =
        tokio::spawn(async move { builder_clone.serve_app_server_async(reader, writer).await });
    let (client, events) = connect_stream(client_io, ClientConfig::new("test", "0.1.0"))
        .await
        .expect("connect");
    drop(client);
    drop(events);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("serve_app_server_async shutdown timeout")
        .expect("join");
    assert!(joined.is_ok(), "serve_app_server_async failed: {joined:?}");
}
