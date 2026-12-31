use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::{
    BlobStore, ContextHandleRef, extract_context_handle_refs, read_artifact_page,
};
use loom_core::{
    ArtifactRef, CancellationToken, ErrorKind, LoomError, PermissionMode, Tool, ToolContext,
};
use loom_subagent::{
    ChildAgentRunner, ChildContextManifest, ChildExecutionSpec, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionSpec, DelegateTool,
    RuntimeSubagentToolHost, SubagentDefinition, SubagentLimits, SubagentPermissionSnapshot,
    SubagentProgress, SubagentRegistry, SubagentRuntime, SubagentToolHost,
};
use loom_testing::MemoryBlobStore;
use serde_json::json;

struct SeqLauncher {
    prefix: &'static str,
    next: AtomicUsize,
}

impl SeqLauncher {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            next: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ChildSessionLauncher for SeqLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let n = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ChildSessionHandle {
            child_session_id: format!("{}-{n}", self.prefix),
            mode: spec.mode,
        })
    }
}

struct CapturingRunner {
    response: String,
    seen_specs: Arc<Mutex<Vec<ChildRunSpec>>>,
}

#[async_trait]
impl ChildAgentRunner for CapturingRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.seen_specs.lock().unwrap().push(spec);
        Ok(ChildRunResult::new(self.response.clone()))
    }
}

#[tokio::test]
async fn runtime_host_fails_closed_for_untracked_non_root_and_auto_tracks_multi_hop_descendants() {
    let allowed_blob = "a".repeat(64);
    let unauthorized_blob = "b".repeat(64);
    let runtime = Arc::new(SubagentRuntime::new(
        SubagentLimits::new(4, 4).with_max_depth(4),
    ));
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .unwrap();
    let seen_specs = Arc::new(Mutex::new(Vec::<ChildRunSpec>::new()));
    let runner = Arc::new(CapturingRunner {
        response: "ok".to_string(),
        seen_specs: seen_specs.clone(),
    });
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher::new("desc")),
        runner,
        registry,
        "root",
        Arc::new(|_| {}),
    ));

    // 1. Untracked non-root caller must fail closed when granting any context_ref.
    let err = host
        .authorize_context_refs(
            "untracked-child",
            &[ContextHandleRef::Blob(allowed_blob.clone())],
        )
        .expect_err("unregistered non-root caller must fail closed");
    assert_eq!(err.kind, ErrorKind::Permission, "{err}");

    let untracked_tool =
        DelegateTool::at_depth(host.clone(), 1).with_parent_session("untracked-child");
    let rejected_untracked = untracked_tool
        .execute(
            json!({
                "prompt": "steal",
                "subagent": "worker",
                "context_refs": [format!("blob:{allowed_blob}")],
            }),
            ToolContext::default(),
        )
        .await;
    assert!(rejected_untracked.is_error);
    assert_eq!(
        rejected_untracked.error.as_ref().map(|e| e.kind),
        Some(ErrorKind::Permission)
    );

    // 2. Multi-hop root -> desc-1 (granted A) -> desc-2 (granted A) -> desc-3 (tries B)
    //    WITHOUT manual with_caller_handle_policy registration.
    let root_tool = DelegateTool::at_depth(host.clone(), 0).with_parent_session("root");
    let hop1 = root_tool
        .execute(
            json!({
                "prompt": "hop1",
                "subagent": "worker",
                "context_refs": [format!("blob:{allowed_blob}")],
            }),
            ToolContext::default(),
        )
        .await;
    assert!(!hop1.is_error, "{hop1:?}");

    let child_tool = DelegateTool::at_depth(host.clone(), 1).with_parent_session("desc-1");
    let hop2 = child_tool
        .execute(
            json!({
                "prompt": "hop2",
                "subagent": "worker",
                "context_refs": [format!("blob:{allowed_blob}")],
            }),
            ToolContext::default(),
        )
        .await;
    assert!(!hop2.is_error, "authorized re-grant must succeed: {hop2:?}");

    let grandchild_tool = DelegateTool::at_depth(host.clone(), 2).with_parent_session("desc-2");
    let hop3_escalate = grandchild_tool
        .execute(
            json!({
                "prompt": "hop3 escalate",
                "subagent": "worker",
                "context_refs": [format!("blob:{unauthorized_blob}")],
            }),
            ToolContext::default(),
        )
        .await;
    assert!(
        hop3_escalate.is_error,
        "multi-hop unauthorized handle grant must fail closed: {hop3_escalate:?}"
    );
    assert_eq!(
        hop3_escalate.error.as_ref().map(|e| e.kind),
        Some(ErrorKind::Permission)
    );
}

#[tokio::test]
async fn runtime_host_monotonically_narrows_context_budget_across_nested_delegations() {
    let runtime = Arc::new(SubagentRuntime::new(
        SubagentLimits::new(4, 4).with_max_depth(3),
    ));
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .unwrap();
    let seen_specs = Arc::new(Mutex::new(Vec::<ChildRunSpec>::new()));
    let runner = Arc::new(CapturingRunner {
        response: "ok".to_string(),
        seen_specs: seen_specs.clone(),
    });
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher::new("cb")),
        runner,
        registry,
        "root",
        Arc::new(|_| {}),
    ));

    // Root spawns cb-1 with context_budget = 2_000.
    let root_tool = DelegateTool::at_depth(host.clone(), 0).with_parent_session("root");
    let res1 = root_tool
        .execute(
            json!({"prompt": "parent", "subagent": "worker", "context_budget": 2000}),
            ToolContext::default(),
        )
        .await;
    assert!(!res1.is_error, "{res1:?}");

    // cb-1 spawns cb-2 requesting a WIDER context_budget = 50_000 -> clamped to 2_000.
    let child_tool = DelegateTool::at_depth(host.clone(), 1).with_parent_session("cb-1");
    let res2 = child_tool
        .execute(
            json!({"prompt": "wider", "subagent": "worker", "context_budget": 50000}),
            ToolContext::default(),
        )
        .await;
    assert!(!res2.is_error, "{res2:?}");

    // cb-1 spawns cb-3 with NO context_budget -> inherits ceiling 2_000.
    let res3 = child_tool
        .execute(
            json!({"prompt": "omitted", "subagent": "worker"}),
            ToolContext::default(),
        )
        .await;
    assert!(!res3.is_error, "{res3:?}");

    let specs = seen_specs.lock().unwrap();
    assert_eq!(specs.len(), 3);
    assert_eq!(
        specs[1]
            .context_manifest
            .as_ref()
            .and_then(|m| m.context_budget),
        Some(2_000),
        "grandchild must not widen parent context_budget"
    );
    assert_eq!(
        specs[2]
            .context_manifest
            .as_ref()
            .and_then(|m| m.context_budget),
        Some(2_000),
        "grandchild omitting context_budget must inherit parent ceiling"
    );
}

#[test]
fn child_execution_spec_narrows_return_budget_from_definition_and_manifest() {
    let parent_snapshot =
        SubagentPermissionSnapshot::new(PermissionMode::new("default"), Vec::new(), false);
    let mut def = SubagentDefinition::named("worker");
    def.return_budget = Some(500);
    let spec = ChildExecutionSpec::new(
        loom_subagent::ChildLineage::new("child-1", "root-1", "root-1", 1, 2),
        parent_snapshot,
        ChildContextManifest::new("work"),
        def,
    );
    assert_eq!(
        spec.return_budget.max_chars, 500,
        "ChildExecutionSpec::new must narrow return_budget by definition.return_budget"
    );

    let mut gc_def = SubagentDefinition::named("helper");
    gc_def.return_budget = Some(300);
    let gc = spec
        .derive_grandchild("gc-1", gc_def, ChildContextManifest::new("sub"))
        .unwrap();
    assert_eq!(
        gc.return_budget.max_chars, 300,
        "derive_grandchild must narrow return_budget by grandchild definition.return_budget"
    );
}

#[tokio::test]
async fn foreground_delegate_single_spills_original_payload_under_tight_return_budget() {
    struct CountingBlobStore {
        inner: MemoryBlobStore,
        puts: AtomicUsize,
    }
    #[async_trait]
    impl BlobStore for CountingBlobStore {
        async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
            self.puts.fetch_add(1, Ordering::SeqCst);
            self.inner.put(bytes).await
        }
        async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
            self.inner.len(artifact).await
        }
        async fn read(
            &self,
            artifact: &ArtifactRef,
            offset: usize,
            limit: usize,
        ) -> Result<Vec<u8>, LoomError> {
            self.inner.read(artifact, offset, limit).await
        }
        async fn erase(&self, id: &str) -> Result<bool, LoomError> {
            self.inner.erase(id).await
        }
    }

    let blobs = Arc::new(CountingBlobStore {
        inner: MemoryBlobStore::new(),
        puts: AtomicUsize::new(0),
    });
    let original_payload = format!(
        "HEAD-ORIG {} MID-ORIG-SENTINEL {} TAIL-ORIG",
        "a".repeat(5_000),
        "b".repeat(5_000),
    );
    let runtime = Arc::new(
        SubagentRuntime::new(SubagentLimits::new(2, 4))
            .with_blob_store(blobs.clone() as Arc<dyn BlobStore>),
    );
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher::new("fg-single")),
        Arc::new(CapturingRunner {
            response: original_payload,
            seen_specs: Arc::new(Mutex::new(Vec::new())),
        }),
        registry,
        "root",
        Arc::new(|_| {}),
    ));

    let tool = DelegateTool::new(host);
    let result = tool
        .execute(
            json!({"prompt": "work", "subagent": "worker", "return_budget": 420}),
            ToolContext::default(),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let text = match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(
        text.chars().count() <= 420,
        "expected <= 420 chars, got {}: {text}",
        text.chars().count()
    );
    assert_eq!(
        blobs.puts.load(Ordering::SeqCst),
        1,
        "foreground delegate must spill at most once (no double-spill of truncated wrapper)"
    );
    let handle = extract_context_handle_refs(text)
        .into_iter()
        .find_map(|h| match h {
            ContextHandleRef::Blob(id) => Some(id),
            ContextHandleRef::SessionEntry(_) => None,
        })
        .expect("returned text must contain spilled blob handle");
    let page = read_artifact_page(blobs.as_ref(), &handle, 0, 20_000)
        .await
        .unwrap();
    assert!(
        page.content.contains("MID-ORIG-SENTINEL"),
        "spilled blob must contain original un-truncated payload, got: {}",
        page.content
    );
}

#[tokio::test]
async fn duplicate_child_id_collision_rollback_preserves_live_child_policy_and_budget() {
    use loom_subagent::{ChildSessionMode, TaskSpawner};

    struct TokioSpawner;
    impl TaskSpawner for TokioSpawner {
        fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
            tokio::spawn(future);
        }
    }

    struct CollidingLauncher {
        aborted: Arc<Mutex<Vec<String>>>,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl ChildSessionLauncher for CollidingLauncher {
        async fn spawn_child(
            &self,
            spec: ChildSessionSpec,
        ) -> Result<ChildSessionHandle, LoomError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let id = if n < 2 {
                "child-1".to_string()
            } else {
                format!("gc-{n}")
            };
            Ok(ChildSessionHandle {
                child_session_id: id,
                mode: spec.mode,
            })
        }
        async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
            self.aborted
                .lock()
                .unwrap()
                .push(child_session_id.to_string());
            Ok(())
        }
    }

    struct BlockingOrCapturingRunner {
        seen_specs: Arc<Mutex<Vec<ChildRunSpec>>>,
    }
    #[async_trait]
    impl ChildAgentRunner for BlockingOrCapturingRunner {
        async fn run_child(
            &self,
            spec: ChildRunSpec,
            cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            self.seen_specs.lock().unwrap().push(spec.clone());
            if spec.child_session_id == "child-1" {
                cancel.cancelled().await;
                return Err(LoomError::cancel());
            }
            Ok(ChildRunResult::new("gc ok"))
        }
    }

    let allowed_blob = "a".repeat(64);
    let unauthorized_blob = "b".repeat(64);
    let aborted = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_specs = Arc::new(Mutex::new(Vec::<ChildRunSpec>::new()));
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 4).with_max_depth(3),
        Arc::new(TokioSpawner),
    ));
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(CollidingLauncher {
            aborted: aborted.clone(),
            calls: AtomicUsize::new(0),
        }),
        Arc::new(BlockingOrCapturingRunner {
            seen_specs: seen_specs.clone(),
        }),
        registry,
        "root",
        Arc::new(|_| {}),
    ));

    // Spawn live background child-1 with blob:A and context_budget = 2_000.
    let spec1 = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1)
        .with_context_manifest(
            ChildContextManifest::new("first")
                .with_context_ref(ContextHandleRef::Blob(allowed_blob.clone()))
                .with_context_budget(2_000),
        );
    let handle = host
        .delegate_background(spec1, "first", None)
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");

    // Colliding background spawn also returning "child-1" with empty refs & wider budget
    // fails admission and triggers abort_child("child-1").
    let spec_collide = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1)
        .with_context_manifest(ChildContextManifest::new("collide").with_context_budget(50_000));
    let err = host
        .delegate_background(spec_collide, "collide", None)
        .await
        .expect_err("duplicate child-1 must fail admission");
    assert_eq!(err.kind, ErrorKind::InvalidRequest, "{err}");
    assert_eq!(*aborted.lock().unwrap(), vec!["child-1".to_string()]);

    // Live child-1's handle policy must remain intact: blob:A still allowed, blob:B denied.
    host.authorize_context_refs("child-1", &[ContextHandleRef::Blob(allowed_blob)])
        .expect("collision rollback must not delete live child-1 handle policy");
    let deny_err = host
        .authorize_context_refs("child-1", &[ContextHandleRef::Blob(unauthorized_blob)])
        .expect_err("unauthorized blob:B must remain denied for child-1");
    assert_eq!(deny_err.kind, ErrorKind::Permission, "{deny_err}");

    // Live child-1's context_budget (2_000) must also remain intact when spawning a grandchild.
    let gc_spec = ChildSessionSpec::new("child-1", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(2)
        .with_context_manifest(ChildContextManifest::new("gc").with_context_budget(50_000));
    host.delegate_foreground(gc_spec, "gc", CancellationToken::new(), None)
        .await
        .unwrap();
    let gc_run = seen_specs
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.child_session_id == "gc-2")
        .cloned()
        .expect("gc-2 ran");
    assert_eq!(
        gc_run
            .context_manifest
            .as_ref()
            .and_then(|m| m.context_budget),
        Some(2_000),
        "collision rollback must preserve live child-1's 2_000 context_budget ceiling"
    );
    runtime.shutdown();
}

#[tokio::test]
async fn runtime_host_uses_parent_blob_store_resolver_and_grants_spilled_blobs_on_all_paths() {
    use loom_subagent::{ChildNotification, ChildSessionMode, TaskSpawner};
    use std::time::Duration;

    struct TokioSpawner;
    impl TaskSpawner for TokioSpawner {
        fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
            tokio::spawn(future);
        }
    }

    enum ScriptedOutcome {
        Ok(String),
        Err(String),
    }

    struct ScriptedRunner {
        outcomes: Mutex<std::collections::VecDeque<ScriptedOutcome>>,
    }
    #[async_trait]
    impl ChildAgentRunner for ScriptedRunner {
        async fn run_child(
            &self,
            _spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            match self.outcomes.lock().unwrap().pop_front().unwrap() {
                ScriptedOutcome::Ok(text) => Ok(ChildRunResult::new(text)),
                ScriptedOutcome::Err(msg) => Err(LoomError::new(ErrorKind::ToolError, msg)),
            }
        }
    }

    let root_blobs = Arc::new(MemoryBlobStore::new());
    let child_parent_blobs = Arc::new(MemoryBlobStore::new());
    let resolver_store = child_parent_blobs.clone();

    let runtime = Arc::new(
        SubagentRuntime::with_spawner(
            SubagentLimits::new(4, 4).with_max_depth(3),
            Arc::new(TokioSpawner),
        )
        .with_blob_store(root_blobs.clone() as Arc<dyn BlobStore>)
        .with_parent_blob_store_resolver(Arc::new(move |parent_id: &str| {
            if parent_id == "child-1" {
                Some(resolver_store.clone() as Arc<dyn BlobStore>)
            } else {
                None
            }
        })),
    );
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .unwrap();
    let notifications = Arc::new(Mutex::new(Vec::<ChildNotification>::new()));
    let captured_notifs = notifications.clone();

    // Script 4 grandchild runs (all parented by child-1):
    // 1. Foreground framing spill: raw output is 380 chars (<= 420, so foreground.rs does NOT spill),
    //    but untrusted markdown framing pushes it over 420 -> RuntimeSubagentToolHost spills!
    // 2. Foreground failure spill: 5,000-char error -> foreground.rs spills!
    // 3. Background completion spill: 5,000-char output -> background.rs spills!
    // 4. Background failure spill: 5,000-char error -> background.rs spills!
    let runner = Arc::new(ScriptedRunner {
        outcomes: Mutex::new(std::collections::VecDeque::from([
            ScriptedOutcome::Ok(format!("FRAMING-PAYLOAD-{}", "f".repeat(360))),
            ScriptedOutcome::Err(format!("{}FG_FAIL_ROOT_CAUSE", "e".repeat(5_000))),
            ScriptedOutcome::Ok(format!("BG-OK-{}", "g".repeat(5_000))),
            ScriptedOutcome::Err(format!("{}BG_FAIL_ROOT_CAUSE", "h".repeat(5_000))),
        ])),
    });
    let host = Arc::new(
        RuntimeSubagentToolHost::new(
            runtime.clone(),
            Arc::new(SeqLauncher::new("gc")),
            runner,
            registry,
            "root",
            Arc::new(move |n| captured_notifs.lock().unwrap().push(n)),
        )
        .with_caller_handle_policy("child-1", loom_subagent::ScopedHandlePolicy::new()),
    );

    // Path A: Foreground framing spill must use child_parent_blobs AND grant to child-1.
    let spec_framing = ChildSessionSpec::new("child-1", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(2)
        .with_context_manifest(ChildContextManifest::new("framing").with_return_budget(420));
    let outcome_framing = host
        .delegate_foreground(spec_framing, "framing", CancellationToken::new(), None)
        .await
        .unwrap();
    let framing_blob_id = extract_context_handle_refs(&outcome_framing.result.final_text)
        .into_iter()
        .find_map(|h| match h {
            ContextHandleRef::Blob(id) => Some(id),
            ContextHandleRef::SessionEntry(_) => None,
        })
        .expect("framing spill must contain blob handle");
    let framing_page = read_artifact_page(child_parent_blobs.as_ref(), &framing_blob_id, 0, 4096)
        .await
        .expect(
            "foreground framing spill must write to parent_blob_store_resolver store, not root",
        );
    assert!(framing_page.content.contains("FRAMING-PAYLOAD-"));
    host.authorize_context_refs("child-1", &[ContextHandleRef::Blob(framing_blob_id)])
        .expect("child-1 must be granted its foreground-framing spilled blob");

    // Path B: Foreground failure spill must grant to child-1.
    let spec_fg_fail = ChildSessionSpec::new("child-1", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(2)
        .with_context_manifest(ChildContextManifest::new("fg-fail").with_return_budget(420));
    let fg_err = host
        .delegate_foreground(spec_fg_fail, "fg-fail", CancellationToken::new(), None)
        .await
        .expect_err("expected foreground failure");
    let fg_fail_blob_id = extract_context_handle_refs(&fg_err.message)
        .into_iter()
        .find_map(|h| match h {
            ContextHandleRef::Blob(id) => Some(id),
            ContextHandleRef::SessionEntry(_) => None,
        })
        .expect("foreground failure spill must contain blob handle");
    host.authorize_context_refs("child-1", &[ContextHandleRef::Blob(fg_fail_blob_id)])
        .expect("child-1 must be granted its foreground-failure spilled blob");

    // Path C: Background completion spill must grant to child-1.
    let spec_bg_ok = ChildSessionSpec::new("child-1", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(2)
        .with_context_manifest(ChildContextManifest::new("bg-ok").with_return_budget(420));
    host.delegate_background(spec_bg_ok, "bg-ok", None)
        .await
        .unwrap();

    // Path D: Background failure spill must grant to child-1.
    let spec_bg_fail = ChildSessionSpec::new("child-1", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(2)
        .with_context_manifest(ChildContextManifest::new("bg-fail").with_return_budget(420));
    host.delegate_background(spec_bg_fail, "bg-fail", None)
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if notifications.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for background notifications"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let delivered = notifications.lock().unwrap().clone();
    assert_eq!(delivered.len(), 2);
    for notif in &delivered {
        let blob_id = extract_context_handle_refs(&notif.text)
            .into_iter()
            .find_map(|h| match h {
                ContextHandleRef::Blob(id) => Some(id),
                ContextHandleRef::SessionEntry(_) => None,
            })
            .expect("background notification spill must contain blob handle");
        host.authorize_context_refs("child-1", &[ContextHandleRef::Blob(blob_id)])
            .expect("child-1 must be granted background spilled blob");
    }

    runtime.shutdown();
}
