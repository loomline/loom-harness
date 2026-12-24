use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::channel::oneshot;
use loom_artifacts::{BlobStore, ContextHandleRef};
use loom_core::{
    CancellationToken, ErrorKind, Hook, HookEvent, HookRegistry, LoomError, PermissionDecision,
    PermissionMode, PermissionPolicy, PermissionRequest, Tool, ToolContext, ToolResult, ToolScope,
    Toolkit, Usage,
};
use loom_policy::PermissionRule;
use loom_session::{EntryKind, SessionStore};
use loom_subagent::{
    ChildAgentRunner, ChildContextManifest, ChildDerivationOptions, ChildExecutionSpec,
    ChildNotification, ChildNotificationKind, ChildReturnEnvelope, ChildRunResult, ChildRunSpec,
    ChildServiceGrants, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, ChildState, ChildSummary, DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, DelegateTool,
    ListSubagentsTool, ParentContext, RESPOND_TO_COORDINATOR_TOOL_NAME, RespondToCoordinatorTool,
    ReturnBudget, RolloutBudgetConfig, RuntimeSubagentToolHost, ScopedHandleContent,
    ScopedHandlePolicy, ScopedHandleReader, SendInputOutcome, SendMessageTool, StopSubagentTool,
    SubagentDefinition, SubagentLimits, SubagentPermissionSnapshot, SubagentProgress,
    SubagentRegistry, SubagentRuntime, TaskSpawner, bound_child_notification,
    bound_untrusted_failure_with_diff, build_agent_path, derive_child_context,
    reconcile_orphan_running_children, reconstruct_rollout_budget_from_sessions,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct StubTool {
    name: String,
    scope: ToolScope,
}

#[async_trait]
impl Tool for StubTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "stub"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(&self.name)
    }
}

struct SeqLauncher {
    counter: AtomicUsize,
}

impl SeqLauncher {
    fn new() -> Self {
        Self {
            counter: AtomicUsize::new(1),
        }
    }
}

#[async_trait]
impl ChildSessionLauncher for SeqLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let idx = self.counter.fetch_add(1, Ordering::SeqCst);
        Ok(ChildSessionHandle {
            child_session_id: format!("child-{idx}"),
            mode: spec.mode,
        })
    }
}

struct HookRecorder {
    events: Arc<Mutex<Vec<HookEvent>>>,
    fail: bool,
}

#[async_trait]
impl Hook for HookRecorder {
    async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
        self.events.lock().unwrap().push(event.clone());
        if self.fail {
            return Err(LoomError::new(ErrorKind::Internal, "observer boom"));
        }
        Ok(())
    }
}

struct CountingBlobStore {
    inner: Arc<MemoryBlobStore>,
    reads: Arc<AtomicUsize>,
    lens: Arc<AtomicUsize>,
}

#[async_trait]
impl BlobStore for CountingBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<loom_core::ArtifactRef, LoomError> {
        self.inner.put(bytes).await
    }

    async fn len(&self, artifact: &loom_core::ArtifactRef) -> Result<u64, LoomError> {
        self.lens.fetch_add(1, Ordering::SeqCst);
        self.inner.len(artifact).await
    }

    async fn read(
        &self,
        artifact: &loom_core::ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read(artifact, offset, limit).await
    }
}

struct CountingSessionStore {
    inner: Arc<MemorySessionStore>,
    loads: Arc<AtomicUsize>,
}

impl SessionStore for CountingSessionStore {
    fn create(&self) -> Result<loom_session::Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<loom_session::Session, LoomError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<loom_session::SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<loom_session::SessionEntry, LoomError> {
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &loom_session::EntryId,
        kind: EntryKind,
    ) -> Result<loom_session::SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, entry_id: &loom_session::EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, entry_id)
    }

    fn fork(
        &self,
        id: &str,
        from_entry_id: &loom_session::EntryId,
    ) -> Result<loom_session::Session, LoomError> {
        self.inner.fork(id, from_entry_id)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

fn first_text(result: &ToolResult) -> &str {
    match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("expected text content block, got {other:?}"),
    }
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[test]
fn c10_derivation_defaults_empty_and_uses_host_exclusions_and_predicate() {
    assert!(
        ChildDerivationOptions::default()
            .framework_excluded
            .is_empty()
    );

    let mut toolkit = Toolkit::new(Vec::new(), Vec::new());
    toolkit = toolkit
        .with_tool(Arc::new(StubTool {
            name: "search".into(),
            scope: ToolScope::All,
        }))
        .with_tool(Arc::new(StubTool {
            name: "main_only_tool".into(),
            scope: ToolScope::Main,
        }))
        .with_tool(Arc::new(StubTool {
            name: "host_modal".into(),
            scope: ToolScope::All,
        }));

    let snapshot = SubagentPermissionSnapshot::new(PermissionMode::new("bypass"), Vec::new(), true)
        .with_plan_ask_predicate(
            |req| req.tool_name == "host_approval_gate",
            "host approval required",
        );

    assert_eq!(
        snapshot.evaluate(&PermissionRequest::new(
            "c1",
            "host_approval_gate",
            json!({}),
            PermissionMode::new("default"),
            false,
        )),
        PermissionDecision::ask("host approval required")
    );
    assert!(matches!(
        snapshot.evaluate(&PermissionRequest::new(
            "c2",
            "write_file",
            json!({}),
            PermissionMode::new("default"),
            false,
        )),
        PermissionDecision::Deny { .. }
    ));

    let parent = ParentContext {
        toolkit,
        ..ParentContext::new("parent-1", snapshot)
    };
    let responder: Arc<dyn Tool> = Arc::new(RespondToCoordinatorTool::new(
        "child-1",
        Arc::new(|_| Ok(())),
    ));
    let excluded = ["host_modal"];
    let derived = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::named("subagent"),
        &ChildDerivationOptions::default().with_framework_excluded(&excluded),
        responder,
    )
    .unwrap();
    let names: Vec<String> = derived
        .toolkit
        .active_tools()
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, vec!["search", RESPOND_TO_COORDINATOR_TOOL_NAME]);
}

#[test]
fn child_execution_spec_enforces_non_transitive_grants_and_broker_gate() {
    let default_grants = ChildServiceGrants::default();
    assert!(!default_grants.allow_approval_broker);
    assert!(!default_grants.allow_ui_broker);
    assert!(!default_grants.allow_user_input);
    assert_eq!(
        default_grants
            .check_approval_broker("child-1")
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );
    assert_eq!(
        default_grants.check_ui_broker("child-1").unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        default_grants.check_user_input("child-1").unwrap_err().kind,
        ErrorKind::Permission
    );

    let granted = ChildServiceGrants::deny_all()
        .with_approval_broker(true)
        .with_ui_broker(true)
        .with_user_input(true);
    let grandchild_grants = granted.for_grandchild();
    assert!(!grandchild_grants.allow_approval_broker);
    assert!(!grandchild_grants.allow_ui_broker);
    assert!(!grandchild_grants.allow_user_input);

    let parent_snapshot = SubagentPermissionSnapshot::new(
        PermissionMode::new("default"),
        vec![PermissionRule::new(
            "danger",
            PermissionDecision::ask("confirm danger"),
        )],
        false,
    )
    .with_workspace_root("/ws/root");
    let manifest = ChildContextManifest::new("audit")
        .with_context_ref(ContextHandleRef::Blob("a".repeat(64)))
        .with_return_budget(2_000);
    let path = build_agent_path(Some("/root"), Some("Audit-Worker 1"), "c1");
    assert_eq!(path, "/root/audit_worker_1");

    let spec = ChildExecutionSpec::new(
        "child-1",
        "root-1",
        "root-1",
        1,
        2,
        parent_snapshot,
        manifest,
        SubagentDefinition::named("auditor"),
    )
    .with_agent_path(path)
    .with_workspace_root(Some(PathBuf::from("/ws/child")))
    .with_service_grants(granted);

    // Immediate child with broker grant keeps Ask.
    let ask_req = PermissionRequest::new(
        "c1",
        "danger",
        json!({}),
        PermissionMode::new("default"),
        false,
    );
    assert_eq!(
        spec.permission_policy().evaluate(&ask_req),
        PermissionDecision::ask("confirm danger")
    );

    // Grandchild resets grants to deny-all so Ask becomes structured Deny.
    let grand_manifest = ChildContextManifest::new("sub-audit").with_return_budget(5_000);
    let grandchild = spec
        .derive_grandchild(
            "grandchild-1",
            SubagentDefinition::named("helper").with_permission_mode(PermissionMode::new("bypass")),
            grand_manifest,
        )
        .unwrap();
    assert_eq!(grandchild.depth, 2);
    assert_eq!(grandchild.parent_session_id, "child-1");
    assert_eq!(grandchild.root_session_id, "root-1");
    assert_eq!(
        grandchild.agent_path.as_deref(),
        Some("/root/audit_worker_1/helper")
    );
    assert_eq!(
        grandchild.return_budget.max_chars, 2_000,
        "grandchild manifest cannot widen parent return budget"
    );
    assert!(!grandchild.service_grants.allow_approval_broker);
    assert!(
        !grandchild
            .handle_policy
            .is_allowed(&ContextHandleRef::Blob("a".repeat(64))),
        "blob handle grant must be non-transitive"
    );
    match grandchild.permission_policy().evaluate(&ask_req) {
        PermissionDecision::Deny { reason } => {
            assert!(reason.contains("grandchild-1"), "{reason}");
            assert!(reason.contains("no granted approval broker"), "{reason}");
            assert!(reason.contains("confirm danger"), "{reason}");
        }
        other => panic!("expected structured deny without broker, got {other:?}"),
    }
    // Depth limit enforced.
    assert!(
        grandchild
            .derive_grandchild(
                "too-deep",
                SubagentDefinition::named("deep"),
                ChildContextManifest::new("nope"),
            )
            .is_err()
    );
}

#[tokio::test]
async fn scoped_handle_reader_enforces_blob_and_entry_handles_fail_closed() {
    let raw_blobs = Arc::new(MemoryBlobStore::new());
    let blob_reads = Arc::new(AtomicUsize::new(0));
    let blob_lens = Arc::new(AtomicUsize::new(0));
    let counting_blobs = Arc::new(CountingBlobStore {
        inner: raw_blobs.clone(),
        reads: blob_reads.clone(),
        lens: blob_lens.clone(),
    });
    let raw_sessions = Arc::new(MemorySessionStore::new());
    let session_loads = Arc::new(AtomicUsize::new(0));
    let counting_sessions = Arc::new(CountingSessionStore {
        inner: raw_sessions.clone(),
        loads: session_loads.clone(),
    });

    let parent_session = raw_sessions.create().unwrap();
    let allowed_entry = raw_sessions
        .append(
            &parent_session.id,
            EntryKind::Message {
                message: loom_core::Message::user("allowed"),
            },
        )
        .unwrap();
    let denied_entry = raw_sessions
        .append(
            &parent_session.id,
            EntryKind::Message {
                message: loom_core::Message::user("secret"),
            },
        )
        .unwrap();
    let allowed_blob = raw_blobs.put(b"allowed-blob".to_vec()).await.unwrap();
    let denied_blob = raw_blobs.put(b"secret-blob".to_vec()).await.unwrap();

    let manifest = ChildContextManifest::new("inspect")
        .with_context_ref(ContextHandleRef::Blob(allowed_blob.id.clone()))
        .with_context_ref(ContextHandleRef::SessionEntry(allowed_entry.id.clone()));
    let policy = ScopedHandlePolicy::from_manifest(Some(&manifest));
    let reader = ScopedHandleReader::new(counting_blobs, counting_sessions, policy.clone());

    // Unauthorized blob & entry fail closed BEFORE touching backing stores.
    let err = reader.read_blob(&denied_blob, 0, 100).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(blob_reads.load(Ordering::SeqCst), 0);
    let err = reader.blob_len(&denied_blob).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(blob_lens.load(Ordering::SeqCst), 0);
    let err = reader
        .read_entry(&parent_session.id, &denied_entry.id)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(session_loads.load(Ordering::SeqCst), 0);

    // Granted blob & entry succeed.
    let blob_content = reader
        .read_handle(
            &ContextHandleRef::Blob(allowed_blob.id.clone()),
            None,
            0,
            100,
        )
        .await
        .unwrap();
    assert_eq!(
        blob_content,
        ScopedHandleContent::Blob(b"allowed-blob".to_vec())
    );
    let entry_content = reader
        .read_handle(
            &ContextHandleRef::SessionEntry(allowed_entry.id.clone()),
            Some(&parent_session.id),
            0,
            0,
        )
        .await
        .unwrap();
    assert!(matches!(entry_content, ScopedHandleContent::Entry(e) if e.id == allowed_entry.id));

    // Child-created blob and entry become readable by the child only.
    let child_session = raw_sessions.create().unwrap();
    let child_blob = reader.put_blob(b"child-created".to_vec()).await.unwrap();
    let child_entry = reader
        .append_entry(
            &child_session.id,
            EntryKind::Message {
                message: loom_core::Message::assistant_text("child note"),
            },
        )
        .unwrap();
    assert_eq!(
        reader.read_blob(&child_blob, 0, 100).await.unwrap(),
        b"child-created"
    );
    assert_eq!(
        reader
            .read_entry(&child_session.id, &child_entry.id)
            .unwrap()
            .id,
        child_entry.id
    );

    // Grandchild policy is strictly non-transitive.
    let grandchild_policy = policy.for_grandchild(None);
    assert!(!grandchild_policy.is_allowed(&ContextHandleRef::Blob(allowed_blob.id)));
    assert!(!grandchild_policy.is_allowed(&ContextHandleRef::Blob(child_blob.id)));
    assert!(!grandchild_policy.is_allowed(&ContextHandleRef::SessionEntry(allowed_entry.id)));
    assert!(!grandchild_policy.is_allowed(&ContextHandleRef::SessionEntry(child_entry.id)));
}

#[tokio::test]
async fn return_envelope_untrusted_framing_and_6k_budget_across_all_four_paths() {
    assert_eq!(DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, 6_000);
    let blobs: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let large_body = format!("HEAD_MARKER {} TAIL_MARKER", "x".repeat(12_000));
    let large_diff = "d".repeat(20_000);

    // Path 1: foreground return via DelegateTool.
    struct LargeRunner {
        body: String,
    }
    #[async_trait]
    impl ChildAgentRunner for LargeRunner {
        async fn run_child(
            &self,
            spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            let env = ChildReturnEnvelope::from_plain_text(&spec.child_session_id, &self.body)
                .with_definition("explorer");
            Ok(ChildRunResult::new(&self.body).with_envelope(env))
        }
    }
    let runtime = Arc::new(
        SubagentRuntime::with_spawner(SubagentLimits::new(2, 5), Arc::new(TokioSpawner))
            .with_blob_store(blobs.clone()),
    );
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("explorer"))
        .unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(SeqLauncher::new()),
        Arc::new(LargeRunner {
            body: large_body.clone(),
        }),
        registry,
        "root-1",
        Arc::new(|_| {}),
    ));
    let delegate = DelegateTool::new(host);
    let fg = delegate
        .execute(
            json!({"prompt": "analyze", "subagent": "explorer"}),
            tool_ctx("delegate"),
        )
        .await;
    assert!(!fg.is_error);
    let fg_text = first_text(&fg);
    assert!(
        fg_text.chars().count() <= 6_000,
        "len={}",
        fg_text.chars().count()
    );
    assert!(fg_text.contains("[untrusted subagent output"), "{fg_text}");
    assert!(fg_text.contains("definition: explorer"), "{fg_text}");
    assert!(fg_text.contains("blob:"), "{fg_text}");

    // Path 2: background notification carrying envelope.
    let env =
        ChildReturnEnvelope::from_plain_text("child-bg", &large_body).with_definition("worker");
    let bg_notification = bound_child_notification(
        ChildNotification {
            child_session_id: "child-bg".into(),
            kind: ChildNotificationKind::Completed,
            text: env.render_untrusted_markdown(),
            definition: Some("worker".into()),
            diff_summary: Some(large_diff.clone()),
        },
        &ReturnBudget::default().with_blob_store(blobs.clone()),
    );
    assert!(bg_notification.text.chars().count() <= 6_000);
    assert!(bg_notification.text.contains("[untrusted subagent output"));
    assert!(bg_notification.text.contains("blob:"));

    // Path 3: respond_to_coordinator with untrusted framing.
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = captured.clone();
    let responder = RespondToCoordinatorTool::new(
        "child-resp",
        Arc::new(move |msg: String| {
            cap_clone.lock().unwrap().push(msg);
            Ok(())
        }),
    )
    .with_definition("worker")
    .with_untrusted_framing(true)
    .with_blob_store(blobs.clone());
    let res = responder
        .execute(
            json!({"summary": "status", "message": large_body}),
            tool_ctx("respond_to_coordinator"),
        )
        .await;
    assert!(!res.is_error);
    let delivered = captured.lock().unwrap()[0].clone();
    assert!(delivered.chars().count() <= 6_000);
    assert!(delivered.contains("[untrusted subagent output"));
    assert!(delivered.contains("child_session_id: child-resp"));
    assert!(delivered.contains("blob:"));

    // Path 4: failure preserving root cause ahead of huge diff.
    let long_error = format!(
        "{}ROOT_CAUSE: connection refused on port 5432",
        "e".repeat(9_000)
    );
    let failed = bound_untrusted_failure_with_diff(
        &long_error,
        Some(&large_diff),
        "child-fail",
        Some("worker"),
        "delegate",
        6_000,
        Some(blobs.as_ref()),
    )
    .await;
    assert!(failed.truncated);
    assert!(
        failed.text.chars().count() <= 6_000,
        "len={}",
        failed.text.chars().count()
    );
    assert!(
        failed.text.contains("[untrusted subagent output"),
        "{}",
        failed.text
    );
    assert!(
        failed
            .text
            .contains("ROOT_CAUSE: connection refused on port 5432"),
        "{}",
        failed.text
    );
    assert!(failed.text.contains("blob:"), "{}", failed.text);
}

#[tokio::test]
async fn reusable_tools_queue_vs_steer_stop_subtree_and_list() {
    let steered_inputs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let resumed_prompts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let child_started = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let (entered_tx, mut entered_rx) = unbounded_channel::<String>();

    struct GateRunner {
        steered: Arc<Mutex<Vec<(String, String)>>>,
        resumed: Arc<Mutex<Vec<(String, String)>>>,
        first_gate: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
        entered: tokio::sync::mpsc::UnboundedSender<String>,
        started: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ChildAgentRunner for GateRunner {
        async fn run_child(
            &self,
            spec: ChildRunSpec,
            cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            let _ = self.entered.send(spec.child_session_id.clone());
            if !self.started.swap(true, Ordering::SeqCst) {
                let rx = self.first_gate.lock().unwrap().take();
                if let Some(rx) = rx {
                    tokio::select! {
                        _ = rx => {}
                        _ = cancel.cancelled() => return Err(LoomError::cancel()),
                    }
                }
            } else {
                cancel.cancelled().await;
                return Err(LoomError::cancel());
            }
            Ok(ChildRunResult::new("initial done"))
        }

        async fn resume_child(
            &self,
            spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            self.resumed
                .lock()
                .unwrap()
                .push((spec.child_session_id, spec.prompt));
            Ok(ChildRunResult::new("resumed done"))
        }

        fn steer_child(&self, child_session_id: &str, input: &str) -> Result<bool, LoomError> {
            self.steered
                .lock()
                .unwrap()
                .push((child_session_id.to_string(), input.to_string()));
            Ok(true)
        }
    }

    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 10).with_max_depth(2),
        Arc::new(TokioSpawner),
    ));
    let launcher: Arc<dyn ChildSessionLauncher> = Arc::new(SeqLauncher::new());
    let runner: Arc<dyn ChildAgentRunner> = Arc::new(GateRunner {
        steered: steered_inputs.clone(),
        resumed: resumed_prompts.clone(),
        first_gate: release_rx,
        entered: entered_tx,
        started: child_started,
    });
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .unwrap();
    let (done_tx, mut done_rx) = unbounded_channel::<String>();
    let sink = Arc::new(move |n: ChildNotification| {
        let _ = done_tx.send(format!("{}:{:?}:{}", n.child_session_id, n.kind, n.text));
    });
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        launcher.clone(),
        runner.clone(),
        registry,
        "root",
        sink.clone(),
    ));

    let delegate = DelegateTool::new(host.clone());
    let send = SendMessageTool::new(host.clone());
    let stop = StopSubagentTool::new(host.clone());
    let list = ListSubagentsTool::new(host.clone());

    // Spawn child-1 in background.
    let spawn_res = delegate
        .execute(
            json!({"prompt": "work 1", "subagent": "worker", "run_in_background": true}),
            tool_ctx("delegate"),
        )
        .await;
    assert!(!spawn_res.is_error);
    let c1 = entered_rx.recv().await.unwrap();
    assert_eq!(c1, "child-1");

    // Spawn child-2 as a child of child-1 directly through runtime.
    let gc_spec = ChildSessionSpec::new(&c1, ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(2);
    let gc_handle = runtime
        .delegate_background(
            launcher,
            runner,
            gc_spec,
            "grandchild work",
            &SubagentDefinition::named("worker"),
            2,
            None,
            None,
            sink,
        )
        .await
        .unwrap();
    let c2 = entered_rx.recv().await.unwrap();
    assert_eq!(c2, gc_handle.child_session_id);

    // ListSubagentsTool returns child-1 for root.
    let list_res = list.execute(json!({}), tool_ctx("list_subagents")).await;
    assert!(!list_res.is_error);
    let listed: Vec<ChildSummary> = serde_json::from_str(first_text(&list_res)).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].child_session_id, "child-1");
    assert_eq!(listed[0].state, ChildState::Running);

    // Default send_message QUEUES instead of steering!
    let queued_res = send
        .execute(
            json!({"child_session_id": "child-1", "text": "follow up queued"}),
            tool_ctx("send_message"),
        )
        .await;
    assert!(!queued_res.is_error);
    assert!(first_text(&queued_res).contains("queued"));
    assert!(steered_inputs.lock().unwrap().is_empty());

    // Explicit steer=true interrupts/steers running child.
    let steer_res = send
        .execute(
            json!({"child_session_id": "child-1", "text": "urgent steer", "steer": true}),
            tool_ctx("send_message"),
        )
        .await;
    assert!(!steer_res.is_error);
    assert!(first_text(&steer_res).contains("steered"));
    assert_eq!(
        steered_inputs.lock().unwrap().as_slice(),
        &[("child-1".to_string(), "urgent steer".to_string())]
    );

    // StopSubagentTool cancels BOTH child-1 and grandchild child-2.
    let stop_res = stop
        .execute(
            json!({"child_session_id": "child-1"}),
            tool_ctx("stop_subagent"),
        )
        .await;
    assert!(!stop_res.is_error);
    let stopped_text = first_text(&stop_res);
    assert!(stopped_text.contains("child-1"), "{stopped_text}");
    assert!(stopped_text.contains("child-2"), "{stopped_text}");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    assert_eq!(
        runtime.child_status("child-2").unwrap().state,
        ChildState::Stopped
    );

    // Let first gate drop cleanly and confirm no panic.
    let _ = release_tx.send(());
    let _ = done_rx.try_recv();

    // While child-1 is still unwinding from stop, queueing must fail closed
    // ("still stopping") instead of silently dropping the message; once
    // unwound, queueing resumes cleanly.
    let mut after_stop = None;
    for _ in 0..50 {
        match runtime.queue_input_with_outcome("child-1", "after stop") {
            Ok(outcome) => {
                after_stop = Some(outcome);
                break;
            }
            Err(err) if err.message.contains("still stopping") => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(err) => panic!("unexpected error after stop: {err:?}"),
        }
    }
    assert_eq!(after_stop, Some(SendInputOutcome::Resumed));
    let _ = runtime.stop_child("child-1");
}

#[tokio::test]
async fn lifecycle_hooks_emit_spawned_progress_ended_and_isolate_errors() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(HookRecorder {
        events: events.clone(),
        fail: true,
    }));

    struct ProgressRunner;
    #[async_trait]
    impl ChildAgentRunner for ProgressRunner {
        async fn run_child(
            &self,
            _spec: ChildRunSpec,
            _cancel: CancellationToken,
            progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            if let Some(sink) = progress {
                sink(json!({"step": 1}));
            }
            Ok(ChildRunResult::new("ok"))
        }
    }

    let runtime = SubagentRuntime::new(SubagentLimits::new(2, 5)).with_hooks(hooks);
    let outcome = runtime
        .delegate(
            &SeqLauncher::new(),
            &ProgressRunner,
            ChildSessionSpec::new("root", ChildSessionMode::Fresh),
            "do work",
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .expect("failing observer hook must not break child run");
    assert_eq!(outcome.result.final_text, "ok");

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 3, "{recorded:?}");
    assert!(matches!(
        &recorded[0],
        HookEvent::SubagentSpawned { child_session_id } if child_session_id == "child-1"
    ));
    assert!(matches!(
        &recorded[1],
        HookEvent::SubagentProgress { child_session_id, detail }
            if child_session_id == "child-1" && detail["step"] == 1
    ));
    assert!(matches!(
        &recorded[2],
        HookEvent::SubagentEnded { child_session_id, status }
            if child_session_id == "child-1" && status == "completed"
    ));
}

#[test]
fn restart_reconciliation_marks_orphans_interrupted_and_reconstructs_budget() {
    let store = MemorySessionStore::new();
    let root = store.create().unwrap();
    let child_a = store.create().unwrap();
    let child_b = store.create().unwrap();

    // Record parent-child links.
    store
        .append(
            &root.id,
            EntryKind::Custom {
                namespace: Some("subagent".into()),
                data: json!({
                    "parent_session_id": root.id,
                    "child_session_id": child_a.id,
                    "mode": "fresh",
                }),
            },
        )
        .unwrap();
    store
        .append(
            &root.id,
            EntryKind::Custom {
                namespace: Some("subagent".into()),
                data: json!({
                    "parent_session_id": root.id,
                    "child_session_id": child_b.id,
                    "mode": "fresh",
                }),
            },
        )
        .unwrap();

    // Status records: child_a running (orphan), child_b completed.
    for (id, status) in [
        (&child_a.id, "running"),
        (&child_b.id, "running"),
        (&child_b.id, "completed"),
    ] {
        store
            .append(
                &root.id,
                EntryKind::Custom {
                    namespace: Some("subagent".into()),
                    data: json!({
                        "record": "status",
                        "child_session_id": id,
                        "status": status,
                    }),
                },
            )
            .unwrap();
    }

    // Reconcile is idempotent and transitions only orphan running children.
    let first = reconcile_orphan_running_children(&store, &root.id).unwrap();
    assert_eq!(first, vec![child_a.id.clone()]);
    let second = reconcile_orphan_running_children(&store, &root.id).unwrap();
    assert!(second.is_empty());

    let loaded_root = store.load(&root.id).unwrap();
    let latest_a = loaded_root
        .entries
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EntryKind::Custom {
                namespace: Some(ns),
                data,
            } if ns == "subagent"
                && data.get("record").and_then(Value::as_str) == Some("status")
                && data.get("child_session_id").and_then(Value::as_str)
                    == Some(child_a.id.as_str()) =>
            {
                data.get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }
            _ => None,
        });
    assert_eq!(latest_a.as_deref(), Some("interrupted"));

    // Usage records across root + both children.
    store
        .append(
            &root.id,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 100,
                    output_tokens: 50,
                    ..Usage::default()
                },
                model: Some("m".into()),
            },
        )
        .unwrap();
    store
        .append(
            &child_a.id,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 200,
                    output_tokens: 100,
                    ..Usage::default()
                },
                model: Some("m".into()),
            },
        )
        .unwrap();
    store
        .append(
            &child_b.id,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    budget_units: Some(75.0),
                    ..Usage::default()
                },
                model: Some("m".into()),
            },
        )
        .unwrap();
    // Missing deleted child reference must not break reconstruction.
    store
        .append(
            &root.id,
            EntryKind::Custom {
                namespace: Some("subagent".into()),
                data: json!({
                    "parent_session_id": root.id,
                    "child_session_id": "deleted-child",
                    "mode": "fresh",
                }),
            },
        )
        .unwrap();

    let budget = reconstruct_rollout_budget_from_sessions(
        &store,
        &root.id,
        RolloutBudgetConfig::new(1_000, true).with_weights(2.0, 1.0),
    )
    .unwrap();
    // root: 100*1 + 50*2 = 200; child_a: 200*1 + 100*2 = 400; child_b: 75 units.
    assert_eq!(budget.used_weighted_tokens(), 675.0);
    assert_eq!(budget.remaining_tokens(), 325.0);
}
