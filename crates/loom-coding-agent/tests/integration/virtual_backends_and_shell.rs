//! Integration tests for backend injection via `CodingHostOptions` /
//! `SessionOptions`, `BackgroundBashTool` shell/task backend alignment and
//! timeout enforcement, and `ShellCommandHandler` permission & cancellation
//! behavior.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_coding_agent::host::{CodingHostOptions, CodingHostSession};
use loom_coding_agent::tasks::{BackgroundBashTool, ShellTaskBackend, ShellTaskPayload};
use loom_coding_agent::{Config, SessionOptions};
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, LoomError, PermissionBroker, PermissionDecision,
    PermissionRequest, Tool, ToolContext, ToolResult,
};
use loom_policy::{PermissionRule, RuleSource};
use loom_tasks::{
    RunningTask, TaskBackend, TaskClocks, TaskExit, TaskOutcome, TaskOutputSink, TaskOutputTool,
    TaskRegistry, TaskSpec,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use loom_tools::{
    BaseToolsConfig, FsBackend, FsError, FsMetadata, FsWriteOptions, GlobRequest, GrepRequest,
    SearchBackend, ShellBackend, ShellExecOutput, ShellExecRequest, ShellOutputSink,
};
use serde_json::json;

#[derive(Default)]
struct VirtualFs {
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
}

#[async_trait]
impl FsBackend for VirtualFs {
    async fn metadata(
        &self,
        path: &Path,
        _cancel: CancellationToken,
    ) -> Result<FsMetadata, FsError> {
        let files = self.files.lock().unwrap();
        let data = files
            .get(path)
            .ok_or_else(|| FsError::tool_error("missing"))?;
        Ok(FsMetadata {
            len: data.len() as u64,
            is_file: true,
            is_dir: false,
            is_symlink: false,
        })
    }

    async fn read_bytes(
        &self,
        path: &Path,
        _cancel: CancellationToken,
    ) -> Result<Vec<u8>, FsError> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| FsError::tool_error("missing"))
    }

    async fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        _options: FsWriteOptions,
        _cancel: CancellationToken,
    ) -> Result<(), FsError> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }
}

#[derive(Default)]
struct RecordingShellBackend {
    calls: Mutex<Vec<(String, PathBuf, bool)>>,
    wait_for_cancel: bool,
    started: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl ShellBackend for RecordingShellBackend {
    async fn exec(
        &self,
        request: ShellExecRequest,
        cancel: CancellationToken,
        _on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        self.calls.lock().unwrap().push((
            request.command.clone(),
            request.workdir.clone(),
            cancel.is_cancelled(),
        ));
        if cancel.is_cancelled() {
            return Ok(ShellExecOutput::Cancelled {
                partial_output: String::new(),
            });
        }
        if self.wait_for_cancel {
            if let Some(started) = &self.started {
                started.notify_one();
            }
            cancel.cancelled().await;
            return Ok(ShellExecOutput::Cancelled {
                partial_output: "aborted".to_string(),
            });
        }
        Ok(ShellExecOutput::Exited {
            output: format!("vsh@{}:{}", request.workdir.display(), request.command),
            exit_code: Some(0),
            signal: None,
        })
    }
}

struct VirtualSearch {
    fs: Arc<VirtualFs>,
}

#[async_trait]
impl SearchBackend for VirtualSearch {
    async fn glob(&self, request: GlobRequest, _cancel: CancellationToken) -> ToolResult {
        let names: Vec<String> = self
            .fs
            .files
            .lock()
            .unwrap()
            .keys()
            .filter_map(|p| p.strip_prefix(&request.root).ok())
            .map(|p| p.display().to_string())
            .collect();
        ToolResult::text(names.join("\n"))
    }

    async fn grep(&self, request: GrepRequest, _cancel: CancellationToken) -> ToolResult {
        let files = self.fs.files.lock().unwrap();
        let hits: Vec<String> = files
            .iter()
            .filter_map(|(p, bytes)| {
                let rel = p.strip_prefix(&request.root).ok()?;
                let text = String::from_utf8_lossy(bytes);
                text.contains(&request.pattern)
                    .then(|| format!("{}:1: {}", rel.display(), text.trim()))
            })
            .collect();
        ToolResult::text(hits.join("\n"))
    }
}

struct RecordingRunningTask {
    output: String,
}

impl RunningTask for RecordingRunningTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let _ = &self.output;
        Box::pin(async { Ok(TaskOutcome::Exited(TaskExit::ok())) })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct RecordingTaskBackend {
    spawns: Mutex<Vec<(ShellTaskPayload, Option<u64>)>>,
}

impl TaskBackend for RecordingTaskBackend {
    fn spawn(
        &self,
        spec: TaskSpec,
        _cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        let payload: ShellTaskPayload = serde_json::from_value(spec.payload)
            .map_err(|err| LoomError::new(ErrorKind::InvalidRequest, err.to_string()))
            .expect("shell task payload");
        let max_lifetime = spec.clocks.and_then(|c| c.max_lifetime_ms);
        let msg = format!(
            "vtask@{}:{}",
            payload
                .workdir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            payload.command
        );
        self.spawns.lock().unwrap().push((payload, max_lifetime));
        output.push_str(&msg);
        Box::pin(async move { Ok(Box::new(RecordingRunningTask { output: msg }) as Box<_>) })
    }
}

struct StaticBroker {
    decision: PermissionDecision,
    calls: AtomicUsize,
}

impl StaticBroker {
    fn new(decision: PermissionDecision) -> Self {
        Self {
            decision,
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PermissionBroker for StaticBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision.clone()
    }
}

struct WaitingBroker {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl PermissionBroker for WaitingBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        self.started.notify_one();
        std::future::pending().await
    }
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn base_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        permission_mode: Some("default".to_string()),
        ..Config::default()
    }
}

fn tool_by_name(host: &CodingHostSession, name: &str) -> Arc<dyn Tool> {
    host.session()
        .toolkit()
        .all_tools_with_origins()
        .into_iter()
        .find_map(|(tool, _)| (tool.name() == name).then_some(tool))
        .unwrap_or_else(|| panic!("tool `{name}` missing"))
}

#[tokio::test]
async fn injected_backends_route_base_tools_background_bash_and_shell_command() {
    let virtual_root = PathBuf::from("/nonexistent/loom-virtual-workspace");
    assert!(!virtual_root.exists());

    let fs = Arc::new(VirtualFs::default());
    let shell = Arc::new(RecordingShellBackend::default());
    let search = Arc::new(VirtualSearch {
        fs: Arc::clone(&fs),
    });
    let task_backend = Arc::new(RecordingTaskBackend::default());
    let session_store = Arc::new(MemorySessionStore::new());
    let blob_store = Arc::new(MemoryBlobStore::new());

    let tools_config = BaseToolsConfig::new()
        .with_file_backend(Arc::clone(&fs) as Arc<dyn FsBackend>)
        .with_shell_backend(Arc::clone(&shell) as Arc<dyn ShellBackend>)
        .with_search_backend(search);

    let cfg_dir = tempfile::tempdir().unwrap();
    let options = CodingHostOptions::from_session(
        SessionOptions::new()
            .with_session_store(session_store)
            .with_blob_store(blob_store)
            .with_config_dir(cfg_dir.path())
            .without_extensions()
            .with_tools_config(tools_config)
            .with_task_backend(Arc::clone(&task_backend) as Arc<dyn TaskBackend>),
    );

    let mut host = CodingHostSession::new_with_options(
        &virtual_root,
        base_config(),
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .expect("host with virtual backends should start without host workspace");

    // Base fs tools (write, read, edit) route strictly through VirtualFs.
    let write = tool_by_name(&host, "write");
    let read = tool_by_name(&host, "read");
    let edit = tool_by_name(&host, "edit");
    let glob = tool_by_name(&host, "glob");
    let grep = tool_by_name(&host, "grep");
    let bash = tool_by_name(&host, "bash");

    let w = write
        .execute(
            json!({ "path": "notes.txt", "content": "alpha\nbeta\n" }),
            ToolContext::new("w1", "write", CancellationToken::new()),
        )
        .await;
    assert!(!w.is_error, "{}", text_of(&w));

    let e = edit
        .execute(
            json!({ "path": "notes.txt", "old_string": "beta", "new_string": "gamma" }),
            ToolContext::new("e1", "edit", CancellationToken::new()),
        )
        .await;
    assert!(!e.is_error, "{}", text_of(&e));

    let r = read
        .execute(
            json!({ "path": "notes.txt" }),
            ToolContext::new("r1", "read", CancellationToken::new()),
        )
        .await;
    assert!(!r.is_error, "{}", text_of(&r));
    assert!(text_of(&r).contains("gamma"), "{}", text_of(&r));

    let gl = glob
        .execute(
            json!({ "pattern": "*.txt" }),
            ToolContext::new("gl1", "glob", CancellationToken::new()),
        )
        .await;
    assert!(!gl.is_error, "{}", text_of(&gl));
    assert!(text_of(&gl).contains("notes.txt"));

    let gr = grep
        .execute(
            json!({ "pattern": "gamma" }),
            ToolContext::new("gr1", "grep", CancellationToken::new()),
        )
        .await;
    assert!(!gr.is_error, "{}", text_of(&gr));
    assert!(text_of(&gr).contains("notes.txt"));

    // Foreground bash uses injected ShellBackend with host-nonexistent workdir.
    let fg = bash
        .execute(
            json!({ "command": "echo fg", "workdir": "sub/dir" }),
            ToolContext::new("b1", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!fg.is_error, "{}", text_of(&fg));
    assert_eq!(
        text_of(&fg),
        "vsh@/nonexistent/loom-virtual-workspace/sub/dir:echo fg"
    );

    // Background bash uses injected TaskBackend with host-nonexistent workdir
    // and forwards `timeout` as `clocks.max_lifetime_ms`.
    let bg = bash
        .execute(
            json!({
                "command": "echo bg",
                "workdir": "bg/dir",
                "run_in_background": true,
                "timeout": 5
            }),
            ToolContext::new("b2", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!bg.is_error, "{}", text_of(&bg));
    assert!(text_of(&bg).contains("vtask@/nonexistent/loom-virtual-workspace/bg/dir:echo bg"));
    {
        let spawns = task_backend.spawns.lock().unwrap();
        assert_eq!(spawns.len(), 1);
        assert_eq!(
            spawns[0].0.workdir.as_deref(),
            Some(Path::new("/nonexistent/loom-virtual-workspace/bg/dir"))
        );
        assert_eq!(spawns[0].1, Some(5_000));
    }

    // /shell and /shell-local route through injected ShellBackend.
    let sh = host.run_command("shell", "echo slash").await.unwrap();
    assert!(
        sh.contains("vsh@/nonexistent/loom-virtual-workspace:echo slash"),
        "{sh}"
    );
    let sh_local = host.run_command("shell-local", "echo local").await.unwrap();
    assert!(
        sh_local.contains("vsh@/nonexistent/loom-virtual-workspace:echo local"),
        "{sh_local}"
    );

    assert!(!virtual_root.exists());
    let shell_calls = shell.calls.lock().unwrap();
    assert_eq!(shell_calls.len(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn background_bash_applies_timeout_and_terminates_task() {
    let ws = tempfile::tempdir().unwrap();
    let backend = Arc::new(ShellTaskBackend::new(ws.path()));
    let registry = Arc::new(TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 10,
        default_wait_ms: 200,
        idle_timeout_ms: None,
        max_lifetime_ms: Some(30_000),
        retention_ttl_ms: 60_000,
    }));
    let session_slot = Arc::new(Mutex::new("sess-timeout".to_string()));
    let bash = BackgroundBashTool::new(ws.path(), Arc::clone(&registry), Arc::clone(&session_slot));
    let output_tool =
        TaskOutputTool::new(Arc::clone(&registry), "").with_session_id_slot(session_slot);

    let zero = bash
        .execute(
            json!({
                "command": "sleep 5",
                "run_in_background": true,
                "timeout": 0
            }),
            ToolContext::new("bg-zero", "bash", CancellationToken::new()),
        )
        .await;
    assert!(zero.is_error);
    assert!(text_of(&zero).contains("greater than 0"));

    let bg = bash
        .execute(
            json!({
                "command": "sleep 30",
                "run_in_background": true,
                "timeout": 1,
                "yield_ms": 10
            }),
            ToolContext::new("bg-to", "bash", CancellationToken::new()),
        )
        .await;
    let task_id = bg.structured_output.expect("structured output")["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut timed_out = false;
    for _ in 0..20 {
        let out = output_tool
            .execute(
                json!({ "task_id": task_id, "cursor": 0, "wait_ms": 250 }),
                ToolContext::new("out", "task_output", CancellationToken::new()),
            )
            .await;
        let data = out.structured_output.unwrap();
        if data["is_terminal"].as_bool() == Some(true) {
            assert_eq!(data["state"]["state"].as_str(), Some("timed_out"));
            timed_out = true;
            break;
        }
    }
    assert!(timed_out, "background task should time out within 5s");
}

#[tokio::test]
async fn shell_command_enforces_policy_broker_and_cancellation() {
    let ws = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let shell = Arc::new(RecordingShellBackend::default());
    let broker = Arc::new(StaticBroker::new(PermissionDecision::deny(
        "should not ask",
    )));

    let cfg = base_config();

    let options = CodingHostOptions::new()
        .with_permission_broker(broker.clone())
        .with_tools_config(
            BaseToolsConfig::new().with_shell_backend(Arc::clone(&shell) as Arc<dyn ShellBackend>),
        );
    let options = CodingHostOptions {
        session: options
            .session
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_config_dir(cfg_dir.path())
            .without_extensions(),
        ..options
    };

    let mut host = CodingHostSession::new_with_options(
        ws.path(),
        cfg,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();
    host.session_mut()
        .add_permission_rule(
            PermissionRule::new("bash", PermissionDecision::deny("deny rule"))
                .with_command("echo denied*")
                .with_source(RuleSource::User),
        )
        .unwrap();
    host.session_mut()
        .add_permission_rule(
            PermissionRule::new("bash", PermissionDecision::ask("ask rule"))
                .with_command("git push*")
                .with_source(RuleSource::User),
        )
        .unwrap();

    // Ordinary command in default mode runs without prompting broker.
    let ok = host.run_command("shell", "ls").await.unwrap();
    assert!(ok.contains(":ls"), "{ok}");
    assert_eq!(broker.calls(), 0);

    // Explicit Deny rule and protected paths reject directly without prompting.
    let err = host
        .run_command("shell", "echo denied-x")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    for cmd in [
        "cat .git/HEAD",
        "echo x > .loom/config.toml",
        &format!("cat {}/credentials.toml", cfg_dir.path().display()),
    ] {
        let err = host.run_command("shell", cmd).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission, "command: {cmd}");
    }
    assert_eq!(broker.calls(), 0);

    // Plan mode rejects /shell directly without prompting.
    host.state().plan().set_active(true);
    let err = host.run_command("shell", "ls").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(broker.calls(), 0);
    host.state().plan().set_active(false);

    // Explicit Ask rule prompts broker: denied -> rejected, approved -> allowed, absent -> fail-closed.
    let err = host
        .run_command("shell", "git push origin main")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(broker.calls(), 1);

    let allow_broker = Arc::new(StaticBroker::new(PermissionDecision::allow()));
    host.session_mut()
        .set_permission_broker(Some(allow_broker.clone()))
        .unwrap();
    let pushed = host
        .run_command("shell", "git push origin main")
        .await
        .unwrap();
    assert!(pushed.contains("git push origin main"));
    assert_eq!(allow_broker.calls(), 1);

    // Dangerous command heuristic prompts broker and succeeds when approved.
    let danger = host.run_command("shell", "sudo id").await.unwrap();
    assert!(danger.contains("sudo id"));
    assert_eq!(allow_broker.calls(), 2);

    // Without a broker, Ask rule and dangerous command fail closed.
    host.session_mut().set_permission_broker(None).unwrap();
    let err = host
        .run_command("shell", "git push origin main")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    let err = host.run_command("shell", "sudo id").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // Cancellation while waiting on a broker aborts with ErrorKind::Cancelled.
    let started = Arc::new(tokio::sync::Notify::new());
    host.session_mut()
        .set_permission_broker(Some(Arc::new(WaitingBroker {
            started: Arc::clone(&started),
        })))
        .unwrap();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel_trigger.cancel();
    });
    let err = host
        .run_command_outcome_with_cancel("shell", "sudo id", cancel)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Cancelled);
}

#[tokio::test]
async fn shell_command_propagates_cancel_token_to_backend() {
    let ws = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let shell = Arc::new(RecordingShellBackend {
        calls: Mutex::new(Vec::new()),
        wait_for_cancel: true,
        started: Some(Arc::clone(&started)),
    });
    let options = CodingHostOptions::from_session(
        SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_config_dir(cfg_dir.path())
            .without_extensions()
            .with_tools_config(
                BaseToolsConfig::new()
                    .with_shell_backend(Arc::clone(&shell) as Arc<dyn ShellBackend>),
            ),
    );
    let mut host = CodingHostSession::new_with_options(
        ws.path(),
        base_config(),
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel_trigger.cancel();
    });
    let outcome = host
        .run_command_outcome_with_cancel("shell-local", "sleep 10", cancel)
        .await
        .unwrap();
    assert!(outcome.output.contains("[cancelled]"), "{}", outcome.output);
    let calls = shell.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].2, "command started before cancel fired");
}
