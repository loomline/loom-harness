use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_artifacts::FileBlobStore;
use loom_collab::{FileBoardStore, FileMilestoneIndex, MilestoneArtifactStore, SharedBoardService};
use loom_core::CancellationToken;
use loom_embed::EmbeddingBuilder;
use loom_ext::abi::{
    ARTIFACTS_READ, ARTIFACTS_WRITE, AbiExecutionScope, AbiManifest, BOARD_READ, BOARD_WRITE,
    CallLeaseClaims, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
    LifecycleEvent, SERVICE_ARTIFACTS, SERVICE_BOARD, SERVICE_SESSION_CONTROL, SERVICE_SUBAGENT,
    SERVICE_TIMER, SESSION_CONTROL, SESSION_HANDOFF, SUBAGENT_CONTROL, ServiceCall, ServiceError,
    TIMER_SCHEDULE,
};
use loom_ext_host::{InMemoryExtensionSource, NativeExtension, StaticRustAdapter};
use loom_runtime::{RuntimeConfig, RuntimeExtensionController, SubagentControlPort};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::TempDir;

struct FakeSubagentPort {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl SubagentControlPort for FakeSubagentPort {
    async fn spawn(
        &self,
        _scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("spawn".to_string());
        Ok(json!({ "child_session_id": "child-1", "params": params }))
    }

    async fn send_message(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("send_message".to_string());
        Ok(json!({ "delivered": true }))
    }

    async fn stop(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("stop".to_string());
        Ok(json!({ "stopped": true }))
    }

    async fn list(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("list".to_string());
        Ok(json!({ "children": ["child-1"] }))
    }

    async fn status(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("status".to_string());
        Ok(json!({ "state": "idle" }))
    }

    async fn switch_model(
        &self,
        _scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("switch_model".to_string());
        Ok(json!({ "model": params.get("model") }))
    }

    async fn wake(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push("wake".to_string());
        Ok(json!({ "woken": true }))
    }
}

#[tokio::test]
async fn secondary_host_wires_collab_timer_subagent_and_handoff_without_coding_agent() {
    let dir = TempDir::new().unwrap();
    let sessions = Arc::new(MemorySessionStore::new());
    let board = Arc::new(SharedBoardService::new(Arc::new(FileBoardStore::new(
        dir.path(),
    ))));
    let milestones = Arc::new(MilestoneArtifactStore::new(
        Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))),
        Arc::new(FileMilestoneIndex::new(dir.path())),
    ));
    let subagent_port = Arc::new(FakeSubagentPort {
        calls: Mutex::new(Vec::new()),
    });

    let timer_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    struct CollabTestExt {
        manifest: AbiManifest,
        timer_events: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl NativeExtension for CollabTestExt {
        fn id(&self) -> &str {
            "collab-ext"
        }
        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::Builtin
        }
        fn manifest(&self) -> AbiManifest {
            self.manifest.clone()
        }
        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, loom_core::LoomError> {
            Ok(ExtensionContribution::new(
                "collab-ext",
                ExtensionOrigin::Builtin,
            ))
        }
        async fn on_lifecycle(
            &self,
            event: LifecycleEvent,
            _scope: AbiExecutionScope,
            _generation: u64,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), loom_core::LoomError> {
            if let LifecycleEvent::TimerFired { tag, .. } = event {
                self.timer_events.lock().unwrap().push(tag);
            }
            Ok(())
        }
    }

    let mut manifest = AbiManifest::minimal("collab-ext", "0.1.0");
    manifest.runtime = Some("native".to_string());
    manifest.requires = vec![
        BOARD_READ.to_string(),
        BOARD_WRITE.to_string(),
        ARTIFACTS_READ.to_string(),
        ARTIFACTS_WRITE.to_string(),
        SUBAGENT_CONTROL.to_string(),
        TIMER_SCHEDULE.to_string(),
        SESSION_CONTROL.to_string(),
        SESSION_HANDOFF.to_string(),
    ];

    let adapter = Arc::new(
        StaticRustAdapter::new().with_extension(Arc::new(CollabTestExt {
            manifest: manifest.clone(),
            timer_events: Arc::clone(&timer_events),
        })),
    );

    let controller = RuntimeExtensionController::builder(sessions)
        .with_adapter(adapter)
        .with_default_runtime("native")
        .with_subagent_port(subagent_port.clone())
        .with_board(board.clone())
        .with_milestones(milestones.clone())
        .with_handoff_callback(Arc::new(|scope, params| {
            Box::pin(async move {
                Ok(json!({
                    "new_session_id": "successor-1",
                    "from": scope.session_id,
                    "summary": params.get("summary"),
                }))
            })
        }))
        .build();

    let spec = ExtensionLoadSpec {
        id: "collab-ext".to_string(),
        origin: ExtensionOrigin::Builtin,
        manifest,
        root_dir: None,
        config: Value::Object(serde_json::Map::new()),
        consented_capabilities: Some(BTreeSet::from_iter([
            BOARD_READ.to_string(),
            BOARD_WRITE.to_string(),
            ARTIFACTS_READ.to_string(),
            ARTIFACTS_WRITE.to_string(),
            SUBAGENT_CONTROL.to_string(),
            TIMER_SCHEDULE.to_string(),
            SESSION_CONTROL.to_string(),
            SESSION_HANDOFF.to_string(),
        ])),
    };

    let scope = AbiExecutionScope::root("coord-1").with_agent_id("coord");
    let source = InMemoryExtensionSource::new(vec![spec]);
    let report = controller.host.load(&source, scope.clone()).await.unwrap();
    let generation = report.generation;
    let router = controller.host.router();
    let invoke = |service: &str, method: &str, params: Value| {
        let router = router.clone();
        let scope = scope.clone();
        let service = service.to_string();
        let method = method.to_string();
        async move {
            let cancel = CancellationToken::new();
            let guard = router.leases().mint_guarded(
                CallLeaseClaims {
                    extension_id: "collab-ext".to_string(),
                    generation,
                    session_id: scope.session_id.clone(),
                    invocation_id: "test-invoke".to_string(),
                    operation_id: None,
                    scope: scope.clone(),
                },
                None,
                cancel.clone(),
            );
            router
                .invoke(
                    ServiceCall::new(
                        "collab-ext",
                        generation,
                        scope,
                        cancel,
                        service,
                        method,
                        params,
                    )
                    .with_lease(guard.lease().clone()),
                )
                .await
        }
    };

    // Board service round-trip through router.
    invoke(
        SERVICE_BOARD,
        "register_group",
        json!({ "board_id": "b1", "group": "workers", "members": ["w1", "w2"] }),
    )
    .await
    .unwrap();
    let posted = invoke(
        SERVICE_BOARD,
        "post",
        json!({ "board_id": "b1", "body": "start @workers" }),
    )
    .await
    .unwrap();
    assert_eq!(posted.get("seq").and_then(Value::as_u64), Some(1));

    // Milestone artifact service round-trip through router.
    let put = invoke(
        SERVICE_ARTIFACTS,
        "put",
        json!({ "scope_id": "b1", "name": "brief", "kind": "markdown", "content": "goal v1" }),
    )
    .await
    .unwrap();
    assert_eq!(put.get("version").and_then(Value::as_u64), Some(1));
    let read = invoke(
        SERVICE_ARTIFACTS,
        "read",
        json!({ "scope_id": "b1", "name": "brief" }),
    )
    .await
    .unwrap();
    assert_eq!(read.get("content").and_then(Value::as_str), Some("goal v1"));

    // Subagent service round-trip.
    let spawned = invoke(SERVICE_SUBAGENT, "spawn", json!({ "name": "w1" }))
        .await
        .unwrap();
    assert_eq!(
        spawned.get("child_session_id").and_then(Value::as_str),
        Some("child-1")
    );

    // Session handoff service round-trip.
    let handoff = invoke(
        SERVICE_SESSION_CONTROL,
        "handoff",
        json!({ "summary": "next round" }),
    )
    .await
    .unwrap();
    assert_eq!(
        handoff.get("new_session_id").and_then(Value::as_str),
        Some("successor-1")
    );

    // Timer service fires TimerFired lifecycle event into adapter.
    let _timer = invoke(
        SERVICE_TIMER,
        "schedule",
        json!({ "delay_ms": 20, "tag": "silence-check", "payload": { "n": 1 } }),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(timer_events.lock().unwrap().clone(), vec!["silence-check"]);

    // Verify loom-embed EmbeddingBuilder accepts with_subagent_runtime + with_collab.
    let mut builder = EmbeddingBuilder::in_memory()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_config(RuntimeConfig {
            model: Some("test-model".to_string()),
            provider: Some("scripted".to_string()),
            ..RuntimeConfig::default()
        })
        .with_extension_host(loom_embed::ExtensionHostOption::Default)
        .with_subagent_runtime(subagent_port)
        .with_collab(board.clone(), Some(milestones));
    let _ = &mut builder;
    let options = builder.session_options();
    let spec = options.extension_host.expect("extension host spec wired");
    assert!(spec.subagent_port.is_some());
    assert!(spec.board.is_some());
    assert!(spec.milestones.is_some());
    // Clear session cancels timers cleanly.
    controller.clear_session("coord-1").await;
    let _ = BTreeMap::<String, Value>::new();
}
