use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PendingInteraction,
    PermissionBroker,
};
use loom_protocol::jsonrpc::Request;
use loom_protocol::methods;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use tokio::sync::Mutex as AsyncMutex;

use super::session::resolve_interaction;
use crate::backend::{BackendRequest, SessionBackend, SteerSink};
use crate::runtime::{RuntimeShared, SessionRuntime};
use crate::server::{ConnectionState, ServerConfig};

struct NullSteer;
impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct MinimalBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
}

#[async_trait]
impl SessionBackend for MinimalBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }
    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        Ok(AgentEndReason::Completed)
    }
    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[tokio::test]
async fn resolve_interaction_routes_authoritatively_by_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let other_id = store.create().unwrap().id;
    let target_id = store.create().unwrap().id;
    store
        .append(
            &target_id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    "int-1",
                    "call-1",
                    "write",
                    serde_json::json!({}),
                    None,
                )
                .with_session_id(&target_id)
                .with_execution_correlation(Some("inv-1".into()), Some("op-1".into()), Some(1))
                .with_argument_digest("sha256:expected"),
            },
        )
        .unwrap();
    let (outbound, _rx) = tokio::sync::mpsc::channel(16);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))));
    let factory: crate::backend::BackendFactory = Arc::new(|_request: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    for id in [&other_id, &target_id] {
        let shared = Arc::new(RuntimeShared::new(
            id.clone(),
            store.clone(),
            outbound.clone(),
            8,
        ));
        state
            .ownership
            .insert(
                id.clone(),
                Arc::new(SessionRuntime {
                    shared,
                    backend: AsyncMutex::new(Box::new(MinimalBackend {
                        session_id: id.clone(),
                        store: store.clone(),
                    })),
                    extension_ui: None,
                    extensions_enabled: true,
                    ownership: crate::runtime::RuntimeOwnership::Standalone,
                    detached: std::sync::atomic::AtomicBool::new(false),
                    background_tasks: StdMutex::new(Vec::new()),
                }),
            )
            .await;
    }
    // Wrong session_id must NOT scan and resolve target_id.
    let wrong = Request::new(1, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
        "session_id": other_id,
        "interaction_id": "int-1",
        "invocation_id": "inv-1",
        "operation_id": "op-1",
        "attempt": 1,
        "argument_digest": "sha256:expected",
        "resolution": {"type": "approved"}
    }));
    let res = resolve_interaction(&state, &wrong).await.unwrap();
    assert_eq!(res["status"], serde_json::json!("unknown"));
    // Missing required correlation fields fail closed as invalid params.
    let missing_corr =
        Request::new(2, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
            "session_id": target_id,
            "interaction_id": "int-1",
            "resolution": {"type": "approved"}
        }));
    assert_eq!(
        resolve_interaction(&state, &missing_corr)
            .await
            .unwrap_err()
            .code,
        loom_protocol::error_codes::INVALID_PARAMS
    );
    // Mismatched invocation_id, operation_id, attempt, or digest all fail closed.
    for (id, inv, op, attempt, digest) in [
        (3, "inv-wrong", "op-1", 1, "sha256:expected"),
        (4, "inv-1", "op-wrong", 1, "sha256:expected"),
        (5, "inv-1", "op-1", 2, "sha256:expected"),
        (6, "inv-1", "op-1", 1, "sha256:wrong"),
    ] {
        let bad = Request::new(id, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
            "session_id": target_id,
            "interaction_id": "int-1",
            "invocation_id": inv,
            "operation_id": op,
            "attempt": attempt,
            "argument_digest": digest,
            "resolution": {"type": "approved"}
        }));
        assert_eq!(
            resolve_interaction(&state, &bad).await.unwrap_err().code,
            loom_protocol::error_codes::INVALID_PARAMS
        );
    }
    // Correct session_id + authoritative correlation resolves cleanly.
    let ok = Request::new(7, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
        "session_id": target_id,
        "interaction_id": "int-1",
        "invocation_id": "inv-1",
        "operation_id": "op-1",
        "attempt": 1,
        "argument_digest": "sha256:expected",
        "resolution": {"type": "approved"}
    }));
    let value = resolve_interaction(&state, &ok).await.unwrap();
    assert_eq!(value["status"], serde_json::json!("resolved"));
}

#[tokio::test]
async fn compact_rejected_as_killed_clears_follow_ups_without_starting_wake_turn() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct KillableBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        killed: Arc<AtomicBool>,
        turn_runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl SessionBackend for KillableBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn is_killed(&self) -> bool {
            self.killed.load(Ordering::SeqCst)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            self.turn_runs.fetch_add(1, Ordering::SeqCst);
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let killed = Arc::new(AtomicBool::new(false));
    let turn_runs = Arc::new(AtomicUsize::new(0));
    let (outbound, _rx) = tokio::sync::mpsc::channel(16);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))));
    let factory: crate::backend::BackendFactory = Arc::new(|_request: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let shared = Arc::new(RuntimeShared::new(
        session_id.clone(),
        store.clone(),
        outbound,
        8,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: AsyncMutex::new(Box::new(KillableBackend {
            session_id: session_id.clone(),
            store,
            killed: killed.clone(),
            turn_runs: turn_runs.clone(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;

    // Hold backend lock across compact's wait while transitioning to killed and
    // queuing a wake follow-up during the compacting window.
    let backend_guard = runtime.backend.lock().await;
    let state_for_compact = state.clone();
    let req_session_id = session_id.clone();
    let compact_task = tokio::spawn(async move {
        let req = Request::new(7, methods::SESSION_COMPACT).with_params(serde_json::json!({
            "session_id": req_session_id,
        }));
        super::session::compact(&state_for_compact, &req).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if shared.state.lock().await.is_compacting() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("compact marked session compacting");
    {
        let mut runtime_state = shared.state.lock().await;
        runtime_state
            .follow_ups
            .push_back(crate::runtime::QueuedTurn {
                turn_id: "wake-queued".to_string(),
                input: AgentInput::text("wake"),
                wake: true,
                entry_backed: false,
            });
    }
    killed.store(true, Ordering::SeqCst);
    drop(backend_guard);

    let err = compact_task
        .await
        .expect("compact task joined")
        .expect_err("compact must reject killed session");
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    assert_eq!(
        err.data
            .as_ref()
            .and_then(|d| d.details.as_ref())
            .and_then(|d| d.get("reason"))
            .and_then(serde_json::Value::as_str),
        Some("session_killed")
    );
    tokio::task::yield_now().await;
    let runtime_state = shared.state.lock().await;
    assert!(
        runtime_state.active_turn().is_none(),
        "killed compact must not activate a wake follow-up turn"
    );
    assert!(
        runtime_state.follow_ups.is_empty(),
        "killed compact must clear queued follow-ups"
    );
    assert_eq!(turn_runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn error_turn_clears_queued_follow_up_without_starting_second_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailAfterGateBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        turn_runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl SessionBackend for FailAfterGateBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            let run = self.turn_runs.fetch_add(1, Ordering::SeqCst);
            if run == 0 {
                self.started.notify_one();
                self.release.notified().await;
                Err(LoomError::provider("upstream failure"))
            } else {
                Ok(AgentEndReason::Completed)
            }
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let turn_runs = Arc::new(AtomicUsize::new(0));
    let (outbound, _rx) = tokio::sync::mpsc::channel(32);
    let shared = Arc::new(RuntimeShared::new(
        session_id.clone(),
        store.clone(),
        outbound,
        8,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: AsyncMutex::new(Box::new(FailAfterGateBackend {
            session_id: session_id.clone(),
            store,
            started: started.clone(),
            release: release.clone(),
            turn_runs: turn_runs.clone(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });

    let active = crate::runtime::ActiveTurnState::new("turn-1".to_string(), false);
    let cancel = active.cancel.clone();
    let index = active.index.clone();
    let task = {
        let mut state = shared.state.lock().await;
        state.set_active_turn(active);
        crate::turn::activate_turn_locked(
            &runtime,
            &mut state,
            crate::turn::ActivateTurnArgs {
                turn_id: "turn-1".to_string(),
                input: AgentInput::text("first"),
                cancel,
                index,
                wake: false,
                entry_backed: false,
            },
        )
        .await;
        state
            .active_turn_mut()
            .and_then(|active| active.task.take())
    }
    .expect("turn task spawned");

    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");

    {
        let mut state = shared.state.lock().await;
        state.follow_ups.push_back(crate::runtime::QueuedTurn {
            turn_id: "turn-2".to_string(),
            input: AgentInput::text("follow up"),
            wake: false,
            entry_backed: false,
        });
        shared.sync_user_input_pending(&state);
    }
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("turn task joined")
        .expect("turn task ok");

    assert_eq!(turn_runs.load(Ordering::SeqCst), 1);
    let state = shared.state.lock().await;
    assert!(state.active_turn().is_none());
    assert!(state.follow_ups.is_empty());
    assert!(!shared.user_input_pending.load(Ordering::SeqCst));
}

#[tokio::test]
async fn compact_forwards_instructions_and_emits_tokens_and_summary() {
    struct InstructedCompactBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        seen_instructions: Arc<std::sync::Mutex<Option<String>>>,
    }

    #[async_trait]
    impl SessionBackend for InstructedCompactBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            Some("test-model".to_string())
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            panic!("compact_with_options should be called instead");
        }
        async fn compact_with_options(
            &mut self,
            instructions: Option<String>,
            _cancel: CancellationToken,
        ) -> Result<crate::CompactReport, LoomError> {
            *self.seen_instructions.lock().unwrap() = instructions;
            Ok(crate::CompactReport {
                compacted: true,
                tokens_before: Some(4200),
                summary: Some("kept key decisions".to_string()),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session = store.create().unwrap();
    let seen_instructions = Arc::new(std::sync::Mutex::new(None));
    let (outbound_tx, mut outbound_rx) = tokio::sync::mpsc::channel(32);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))));
    let factory: crate::backend::BackendFactory = Arc::new(|_request: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound_tx.clone()));
    let shared = Arc::new(RuntimeShared::new(
        session.id.clone(),
        store.clone(),
        outbound_tx,
        64,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared,
        backend: AsyncMutex::new(Box::new(InstructedCompactBackend {
            session_id: session.id.clone(),
            store: store.clone(),
            seen_instructions: seen_instructions.clone(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state.ownership.insert(session.id.clone(), runtime).await;
    let request = Request::new(1, methods::SESSION_COMPACT).with_params(serde_json::json!({
        "session_id": session.id,
        "instructions": "focus on open bugs"
    }));
    let result = super::session::compact(&state, &request)
        .await
        .expect("compact succeeds");
    assert_eq!(result["status"], "compacted");
    assert_eq!(
        seen_instructions.lock().unwrap().as_deref(),
        Some("focus on open bugs")
    );
    let mut saw_end = false;
    while let Ok(outbound) = outbound_rx.try_recv() {
        let crate::server::Outbound::Notification(notification) = outbound else {
            continue;
        };
        if let Some(params) = notification.params
            && let Ok(parsed) = serde_json::from_value::<loom_protocol::SessionEventParams>(params)
            && let loom_protocol::SessionEvent::CompactionEnd {
                tokens_before,
                summary,
                ..
            } = parsed.event
        {
            assert_eq!(tokens_before, Some(4200));
            assert_eq!(summary.as_deref(), Some("kept key decisions"));
            saw_end = true;
        }
    }
    assert!(saw_end, "expected CompactionEnd notification");
}

#[tokio::test]
async fn session_continue_rejects_compacting_branch_op_and_closed_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session = store.create().unwrap();
    let (outbound, _outbound_rx) = tokio::sync::mpsc::channel(16);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone());
    let factory: crate::backend::BackendFactory = Arc::new(|_request: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let shared = Arc::new(RuntimeShared::new(
        session.id.clone(),
        store.clone(),
        outbound,
        16,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: AsyncMutex::new(Box::new(MinimalBackend {
            session_id: session.id.clone(),
            store: store.clone(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state.ownership.insert(session.id.clone(), runtime).await;
    let request = Request::new(1, methods::SESSION_CONTINUE).with_params(serde_json::json!({
        "session_id": session.id
    }));

    shared.state.lock().await.set_non_turn_op_for_test(
        crate::runtime::ExclusiveOpKind::Compaction,
        CancellationToken::new(),
    );
    let err = super::session::continue_work(&state, &request)
        .await
        .expect_err("continue during compaction must fail");
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    shared.state.lock().await.clear_exclusive_op_for_test();

    shared.state.lock().await.set_non_turn_op_for_test(
        crate::runtime::ExclusiveOpKind::BranchOp,
        CancellationToken::new(),
    );
    let err = super::session::continue_work(&state, &request)
        .await
        .expect_err("continue during branch operation must fail");
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    shared.state.lock().await.clear_exclusive_op_for_test();

    shared.mark_unsubscribed();
    let err = super::session::continue_work(&state, &request)
        .await
        .expect_err("continue after unsubscribe must fail");
    assert_eq!(err.code, loom_protocol::error_codes::SESSION_NOT_FOUND);

    let deleting_id = store.create().unwrap().id;
    let (out2, _rx2) = tokio::sync::mpsc::channel(16);
    let shared_del = Arc::new(RuntimeShared::new(
        deleting_id.clone(),
        store.clone(),
        out2,
        16,
    ));
    shared_del.mark_deleting();
    state
        .ownership
        .insert(
            deleting_id.clone(),
            Arc::new(SessionRuntime {
                shared: shared_del,
                backend: AsyncMutex::new(Box::new(MinimalBackend {
                    session_id: deleting_id.clone(),
                    store: store.clone(),
                })),
                extension_ui: None,
                extensions_enabled: false,
                ownership: crate::runtime::RuntimeOwnership::Standalone,
                detached: std::sync::atomic::AtomicBool::new(false),
                background_tasks: StdMutex::new(Vec::new()),
            }),
        )
        .await;
    let del_req = Request::new(2, methods::SESSION_CONTINUE)
        .with_params(serde_json::json!({ "session_id": deleting_id }));
    let err = super::session::continue_work(&state, &del_req)
        .await
        .expect_err("continue while deleting must fail");
    assert_eq!(err.code, loom_protocol::error_codes::SESSION_NOT_FOUND);

    let deleted_id = store.create().unwrap().id;
    let (out3, _rx3) = tokio::sync::mpsc::channel(16);
    let shared_gone = Arc::new(RuntimeShared::new(
        deleted_id.clone(),
        store.clone(),
        out3,
        16,
    ));
    shared_gone.mark_deleted();
    state
        .ownership
        .insert(
            deleted_id.clone(),
            Arc::new(SessionRuntime {
                shared: shared_gone,
                backend: AsyncMutex::new(Box::new(MinimalBackend {
                    session_id: deleted_id.clone(),
                    store: store.clone(),
                })),
                extension_ui: None,
                extensions_enabled: false,
                ownership: crate::runtime::RuntimeOwnership::Standalone,
                detached: std::sync::atomic::AtomicBool::new(false),
                background_tasks: StdMutex::new(Vec::new()),
            }),
        )
        .await;
    let gone_req = Request::new(3, methods::SESSION_CONTINUE)
        .with_params(serde_json::json!({ "session_id": deleted_id }));
    let err = super::session::continue_work(&state, &gone_req)
        .await
        .expect_err("continue after delete must fail");
    assert_eq!(err.code, loom_protocol::error_codes::SESSION_NOT_FOUND);
}
