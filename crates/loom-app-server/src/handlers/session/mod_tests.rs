use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PendingInteraction,
    PermissionBroker,
};
use loom_protocol::SessionEvent;
use loom_protocol::jsonrpc::Request;
use loom_protocol::methods;
use loom_protocol::ui_descriptors::ClientUiCapabilities;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use tokio::sync::{mpsc, oneshot};

use super::{compact, load_or_get, read, resolve_interaction, unsubscribe};
use crate::backend::{BackendFactory, BackendRequest, SessionBackend, SteerSink};
use crate::runtime::{QueuedTurn, RuntimeShared, SessionRuntime};
use crate::server::{ConnectionState, Outbound, ServerConfig, SessionDetachPolicy};

struct NullSteer;
impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct TrackingBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    shutdowns: Arc<AtomicUsize>,
}

#[async_trait]
impl SessionBackend for TrackingBackend {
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
    async fn shutdown(&mut self) {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
    }
}

fn make_connection(
    dir: &std::path::Path,
    store: Arc<dyn SessionStore>,
    ownership: Arc<crate::ownership::SessionOwnershipRegistry>,
    shutdowns: Arc<AtomicUsize>,
) -> (Arc<ConnectionState>, mpsc::Receiver<Outbound>) {
    let (tx, rx) = mpsc::channel(32);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.join("blobs"))))
        .with_store(store.clone())
        .with_ownership(ownership)
        .with_detach_policy(SessionDetachPolicy::GracePeriod(
            std::time::Duration::from_secs(30),
        ))
        .with_idle_runtime_ttl(None);
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let session_id = request
            .session_id
            .unwrap_or_else(|| store.create().unwrap().id);
        Ok(Box::new(TrackingBackend {
            session_id,
            store: store.clone(),
            shutdowns: shutdowns.clone(),
        }))
    });
    (Arc::new(ConnectionState::new(config, factory, tx)), rx)
}

#[tokio::test]
async fn unsubscribe_from_unsubscribed_connection_preserves_zero_subscriber_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let session_id = store.create().unwrap().id;

    let (conn_a, _rx_a) = make_connection(
        dir.path(),
        store.clone(),
        ownership.clone(),
        shutdowns.clone(),
    );
    let (conn_b, _rx_b) = make_connection(
        dir.path(),
        store.clone(),
        ownership.clone(),
        shutdowns.clone(),
    );

    // Cold-load runtime with 0 subscribers and seed a queued follow-up.
    let runtime = load_or_get(&conn_a, &session_id).await.expect("cold load");
    assert_eq!(ownership.subscriber_count(&session_id), 0);
    {
        let mut rt_state = runtime.shared.state.lock().await;
        rt_state.follow_ups.push_back(QueuedTurn {
            turn_id: "follow-1".to_string(),
            input: AgentInput::text("keep me"),
            wake: false,
            entry_backed: false,
        });
    }

    // Unsubscribed connection calling session/unsubscribe must be a no-op.
    let req = Request::new(1, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": session_id }));
    let res = unsubscribe(&conn_b, &req).await.expect("unsubscribe");
    assert_eq!(res["unsubscribed"], false);
    assert!(ownership.get(&session_id).await.is_some());
    assert!(!runtime.shared.is_unsubscribed());
    assert_eq!(runtime.shared.state.lock().await.follow_ups.len(), 1);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 0);

    // Same when conn_a previously had a subscriber that was pruned / detached,
    // leaving the runtime in a 0-subscriber GracePeriod state.
    conn_a
        .subscriptions
        .lock()
        .await
        .insert(session_id.clone(), 999_999);
    let stale_req = Request::new(2, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": session_id }));
    let stale_res = unsubscribe(&conn_a, &stale_req)
        .await
        .expect("stale unsubscribe");
    assert_eq!(stale_res["unsubscribed"], false);
    assert!(conn_a.subscriptions.lock().await.get(&session_id).is_none());
    assert!(ownership.get(&session_id).await.is_some());
    assert!(!runtime.shared.is_unsubscribed());
    assert_eq!(runtime.shared.state.lock().await.follow_ups.len(), 1);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 0);

    // Once a connection actually subscribes, unsubscribe tears down normally.
    conn_a.ensure_subscribed(&session_id).await;
    let real_req = Request::new(3, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": session_id }));
    let real_res = unsubscribe(&conn_a, &real_req)
        .await
        .expect("real unsubscribe");
    assert_eq!(real_res["unsubscribed"], true);
    assert!(ownership.get(&session_id).await.is_none());
    assert!(runtime.shared.is_unsubscribed());
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn load_or_get_reuses_parent_hosted_child_shared_and_preserves_live_approval() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;

    let (conn, _rx) = make_connection(
        dir.path(),
        store.clone(),
        ownership.clone(),
        shutdowns.clone(),
    );
    let child_shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store.clone(),
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_narrowed_child(true);
    child_shared.set_parent_session_id(Some(parent_id.clone()));
    ownership
        .register_child_shared(child_id.clone(), child_shared.clone())
        .await;

    // Register a live approval waiter on child_shared, persist it, and emit
    // InteractionPending so pending_ui_prompt_ids tracks it.
    let interaction = PendingInteraction::tool_approval(
        "int-child-live",
        "call-1",
        "write",
        serde_json::json!({"path": "foo.txt"}),
        None,
    )
    .with_session_id(&child_id)
    .with_parent_session_id(&parent_id)
    .with_execution_correlation(Some("inv-1".into()), Some("op-1".into()), Some(1))
    .with_argument_digest("sha256:child-digest");
    let (waiter_tx, waiter_rx) = oneshot::channel();
    {
        let mut child_state = child_shared.state.lock().await;
        child_state
            .waiters
            .insert(interaction.id.clone(), waiter_tx);
    }
    store
        .append(
            &child_id,
            EntryKind::PendingInteraction {
                interaction: interaction.clone(),
            },
        )
        .unwrap();
    child_shared
        .emit(SessionEvent::InteractionPending {
            interaction: interaction.clone(),
        })
        .await;
    assert_eq!(child_shared.pending_ui_prompt_count(), 1);

    // Cold session/read on the child before load_or_get reflects child_shared.
    let read_req = Request::new(1, methods::SESSION_READ)
        .with_params(serde_json::json!({ "session_id": child_id }));
    let read_res = read(&conn, &read_req).await.expect("session/read child");
    assert_eq!(read_res["snapshot"]["pending_ui_prompt_count"], 1);

    // Cold-loading the child runtime must reuse child_shared, preserve
    // narrowed_child, and NOT deny the live approval as stale.
    let child_runtime: Arc<SessionRuntime> =
        load_or_get(&conn, &child_id).await.expect("load child");
    assert!(
        Arc::ptr_eq(&child_runtime.shared, &child_shared),
        "load_or_get must reuse registered child_shared"
    );
    assert!(child_runtime.shared.is_narrowed_child());
    assert_eq!(
        child_runtime.shared.parent_session_id().as_deref(),
        Some(parent_id.as_str())
    );
    let stored = store.load(&child_id).unwrap();
    let pending_after_load = loom_session::pending_interactions(&stored).unwrap();
    assert_eq!(pending_after_load.len(), 1);
    assert_eq!(pending_after_load[0].id, "int-child-live");

    // Snapshot built from the loaded child runtime reports pending_ui_prompt_count == 1.
    let snapshot = {
        let mut rt_state = child_runtime.shared.state.lock().await;
        child_runtime
            .snapshot_locked_for_client(&mut rt_state, &ClientUiCapabilities::none())
            .expect("child snapshot")
    };
    assert_eq!(snapshot.pending_ui_prompt_count, 1);
    assert_eq!(snapshot.pending_interactions.len(), 1);

    // Resolving the interaction wakes the original parent-hosted waiter.
    let resolve_req =
        Request::new(2, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
            "session_id": child_id,
            "interaction_id": "int-child-live",
            "invocation_id": "inv-1",
            "operation_id": "op-1",
            "attempt": 1,
            "argument_digest": "sha256:child-digest",
            "resolution": { "type": "approved" }
        }));
    let resolve_res = resolve_interaction(&conn, &resolve_req)
        .await
        .expect("resolve interaction");
    assert_eq!(resolve_res["status"], "resolved");
    let decision = waiter_rx.await.expect("original waiter must wake");
    assert!(matches!(decision, loom_core::PermissionDecision::Allow));
    assert_eq!(child_shared.pending_ui_prompt_count(), 0);

    // Unsubscribing the standalone child tab detaches the wrapper runtime
    // without marking the parent-hosted child_shared as unsubscribed.
    conn.ensure_subscribed(&child_id).await;
    let unsub_req = Request::new(3, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": child_id }));
    let unsub_res = unsubscribe(&conn, &unsub_req)
        .await
        .expect("unsubscribe child");
    assert_eq!(unsub_res["unsubscribed"], true);
    assert!(ownership.get(&child_id).await.is_none());
    assert!(!child_shared.is_unsubscribed());
}

#[tokio::test]
async fn load_or_get_seeds_pending_ui_prompt_count_from_child_shared_store() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;
    let (conn, _rx) = make_connection(dir.path(), store.clone(), ownership.clone(), shutdowns);

    let child_shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store.clone(),
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_parent_session_id(Some(parent_id));
    ownership
        .register_child_shared(child_id.clone(), child_shared.clone())
        .await;

    // Persist without emitting InteractionPending to confirm seeding on attach.
    let interaction = PendingInteraction::tool_approval(
        "int-seeded",
        "call-2",
        "bash",
        serde_json::json!({}),
        None,
    )
    .with_session_id(&child_id);
    store
        .append(&child_id, EntryKind::PendingInteraction { interaction })
        .unwrap();
    let runtime = load_or_get(&conn, &child_id).await.expect("load child");
    assert!(Arc::ptr_eq(&runtime.shared, &child_shared));
    assert_eq!(runtime.shared.pending_ui_prompt_count(), 1);
}

#[tokio::test]
async fn detached_child_wrapper_rejects_ensure_subscribed_and_try_subscribe() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;

    let (conn_a, _rx_a) = make_connection(
        dir.path(),
        store.clone(),
        ownership.clone(),
        shutdowns.clone(),
    );
    let (conn_b, _rx_b) = make_connection(dir.path(), store.clone(), ownership.clone(), shutdowns);

    let child_shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store,
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_parent_session_id(Some(parent_id));
    ownership
        .register_child_shared(child_id.clone(), child_shared.clone())
        .await;

    let wrapper = load_or_get(&conn_a, &child_id).await.expect("load child");
    conn_a.ensure_subscribed(&child_id).await;
    let unsub_req = Request::new(1, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": child_id }));
    let res = unsubscribe(&conn_a, &unsub_req).await.expect("unsubscribe");
    assert_eq!(res["unsubscribed"], true);

    assert!(wrapper.is_detached());
    assert!(!child_shared.is_unsubscribed());
    assert!(
        !conn_b.ensure_subscribed_for_runtime(&wrapper).await,
        "ensure_subscribed_for_runtime must reject detached parent-hosted child wrapper"
    );
    assert_eq!(ownership.subscriber_count(&child_id), 0);
}

#[tokio::test]
async fn concurrent_unsubscribe_from_last_two_subscribers_tears_down_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let session_id = store.create().unwrap().id;

    let (conn_a, _rx_a) = make_connection(
        dir.path(),
        store.clone(),
        ownership.clone(),
        shutdowns.clone(),
    );
    let (conn_b, _rx_b) = make_connection(
        dir.path(),
        store.clone(),
        ownership.clone(),
        shutdowns.clone(),
    );

    let runtime = load_or_get(&conn_a, &session_id).await.expect("load");
    conn_a.ensure_subscribed(&session_id).await;
    conn_b.ensure_subscribed(&session_id).await;
    assert_eq!(ownership.subscriber_count(&session_id), 2);

    let req_a = Request::new(1, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": session_id }));
    let req_b = Request::new(2, methods::SESSION_UNSUBSCRIBE)
        .with_params(serde_json::json!({ "session_id": session_id }));
    let (res_a, res_b) = tokio::join!(unsubscribe(&conn_a, &req_a), unsubscribe(&conn_b, &req_b));
    assert_eq!(res_a.expect("unsub a")["unsubscribed"], true);
    assert_eq!(res_b.expect("unsub b")["unsubscribed"], true);

    assert_eq!(ownership.subscriber_count(&session_id), 0);
    assert!(
        ownership.get(&session_id).await.is_none(),
        "runtime must not be orphaned after last two subscribers race unsubscribe"
    );
    assert!(runtime.is_detached());
    assert!(runtime.shared.is_unsubscribed());
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn load_or_get_child_shared_preserves_parent_metadata_and_skips_resolved_prompts() {
    struct NoopApproval;
    impl crate::backend::RememberedApproval for NoopApproval {
        fn matches(&self, _request: &loom_core::PermissionRequest) -> bool {
            false
        }
    }
    struct NamedRecorder(&'static str);
    impl crate::backend::ApprovalRecorder for NamedRecorder {
        fn remember_tool_approval(
            &self,
            _interaction: &PendingInteraction,
        ) -> Result<Arc<dyn crate::backend::RememberedApproval>, LoomError> {
            Ok(Arc::new(NoopApproval))
        }
        fn always_allow_unavailable_reason(
            &self,
            _interaction: &PendingInteraction,
        ) -> Option<String> {
            Some(self.0.to_string())
        }
    }
    struct RecorderBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        recorder: Arc<dyn crate::backend::ApprovalRecorder>,
    }
    #[async_trait]
    impl SessionBackend for RecorderBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn approval_recorder(&self) -> Option<Arc<dyn crate::backend::ApprovalRecorder>> {
            Some(self.recorder.clone())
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

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;
    let (tx, _rx) = mpsc::channel(16);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_idle_runtime_ttl(None);
    let store_ref = store.clone();
    let factory: BackendFactory = Arc::new(move |req| {
        Ok(Box::new(RecorderBackend {
            session_id: req.session_id.unwrap(),
            store: store_ref.clone(),
            recorder: Arc::new(NamedRecorder("standalone")),
        }))
    });
    let conn = Arc::new(ConnectionState::new(config, factory, tx));

    let child_shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store.clone(),
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_killed(true);
    child_shared.set_pause_reason(Some("parent_pause".to_string()));
    child_shared.set_parent_session_id(Some(parent_id.clone()));
    child_shared.set_subsession_descriptor(Some(loom_protocol::subsession::SubsessionDescriptor {
        child_session_id: child_id.clone(),
        parent_session_id: parent_id,
        root_session_id: None,
        label: "worker".to_string(),
        description: String::new(),
        state: loom_protocol::subsession::SubsessionState::Killed,
        pause_reason: Some("parent_pause".to_string()),
        phase: loom_protocol::subsession::SubsessionPhase::Finished,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: false,
        depth: Some(1),
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    }));
    child_shared.state.lock().await.approval_recorder = Some(Arc::new(NamedRecorder("parent")));
    ownership
        .register_child_shared(child_id.clone(), child_shared.clone())
        .await;

    // Seed an already-resolved interaction so store load must not re-seed it.
    let interaction = PendingInteraction::tool_approval(
        "int-done",
        "call-9",
        "bash",
        serde_json::json!({}),
        None,
    )
    .with_session_id(&child_id);
    store
        .append(&child_id, EntryKind::PendingInteraction { interaction })
        .unwrap();
    store
        .append(
            &child_id,
            EntryKind::InteractionResolved {
                interaction_id: "int-done".to_string(),
                resolution: loom_core::InteractionResolution::Denied {
                    reason: Some("done".to_string()),
                },
            },
        )
        .unwrap();

    let runtime = load_or_get(&conn, &child_id).await.expect("load child");
    assert!(Arc::ptr_eq(&runtime.shared, &child_shared));
    assert!(
        child_shared.is_killed(),
        "killed must stay true monotonically"
    );
    assert_eq!(child_shared.pause_reason().as_deref(), Some("parent_pause"));
    assert!(child_shared.subsession_descriptor().is_some());
    assert_eq!(child_shared.pending_ui_prompt_count(), 0);
    let rec = child_shared
        .state
        .lock()
        .await
        .approval_recorder
        .clone()
        .expect("approval_recorder preserved");
    let probe = PendingInteraction::tool_approval("p", "c", "bash", serde_json::json!({}), None);
    assert_eq!(
        rec.always_allow_unavailable_reason(&probe).as_deref(),
        Some("parent"),
        "existing parent approval_recorder must not be overwritten"
    );
}

#[tokio::test]
async fn compact_abort_clears_state_and_rejects_while_command_running() {
    struct GatedCompactBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl SessionBackend for GatedCompactBackend {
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
            self.started.notify_one();
            self.release.notified().await;
            Ok(true)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let session_id = store.create().unwrap().id;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (tx, _rx) = mpsc::channel(32);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_detach_policy(SessionDetachPolicy::KeepAlive)
        .with_idle_runtime_ttl(None);
    let factory_store = store.clone();
    let factory_started = started.clone();
    let factory_release = release.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        Ok(Box::new(GatedCompactBackend {
            session_id: request.session_id.unwrap(),
            store: factory_store.clone(),
            started: factory_started.clone(),
            release: factory_release.clone(),
        }))
    });
    let conn = Arc::new(ConnectionState::new(config, factory, tx));
    let runtime = load_or_get(&conn, &session_id).await.expect("load");
    conn.ensure_subscribed(&session_id).await;

    // compact rejects while a command is running.
    {
        let mut rt_state = runtime.shared.state.lock().await;
        rt_state.set_non_turn_op_for_test(
            crate::runtime::ExclusiveOpKind::Command,
            CancellationToken::new(),
        );
    }
    let req = Request::new(1, methods::SESSION_COMPACT)
        .with_params(serde_json::json!({ "session_id": session_id }));
    let err = compact(&conn, &req).await.unwrap_err();
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    {
        runtime
            .shared
            .state
            .lock()
            .await
            .clear_exclusive_op_for_test();
    }

    // aborting compact mid-flight clears the exclusive op slot.
    let conn_abort = conn.clone();
    let req_abort = req.clone();
    let task = tokio::spawn(async move { compact(&conn_abort, &req_abort).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("compact must enter backend");
    {
        let rt_state = runtime.shared.state.lock().await;
        assert!(rt_state.is_compacting());
        assert!(rt_state.active_cancel_token().is_some());
    }
    task.abort();
    let _ = task.await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let rt_state = runtime.shared.state.lock().await;
            if rt_state.is_idle() {
                break;
            }
            drop(rt_state);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ExclusiveOpGuard must clear compaction slot on abort");

    // Subsequent compact runs cleanly instead of wedging in "already in progress".
    release.notify_one();
    let res = compact(&conn, &req)
        .await
        .expect("compact succeeds after abort");
    assert_eq!(res["status"], "compacted");
}

#[tokio::test]
async fn resolve_interaction_durable_suspension_enforces_busy_and_lifecycle_guards() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let session_id = store.create().unwrap().id;
    let (conn, _rx) = make_connection(dir.path(), store.clone(), ownership.clone(), shutdowns);
    let runtime = load_or_get(&conn, &session_id).await.expect("load");
    conn.ensure_subscribed(&session_id).await;

    let call_args = serde_json::json!({ "path": "notes.md" });
    let digest = loom_core::canonical_arguments_digest(&call_args);
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: loom_core::Message::assistant(vec![loom_core::ContentBlock::tool_call(
                    "call-guard-1",
                    "write",
                    call_args,
                )]),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::SuspensionRecord {
                execution: loom_core::ExecutionRef::new(&session_id, "agent", "inv-guard-1")
                    .for_operation("op-guard-1"),
                request: loom_core::SuspensionRequest::ConfirmationRequired {
                    header: loom_core::SuspensionHeader {
                        interaction_id: "ix-guard-1".to_string(),
                        tool_call_id: "call-guard-1".to_string(),
                        operation_id: "op-guard-1".to_string(),
                        attempt: 1,
                        argument_digest: Some(digest.clone()),
                        ..loom_core::SuspensionHeader::default()
                    },
                    tool_name: "write".to_string(),
                    reason: "requires approval".to_string(),
                    suggestions: Vec::new(),
                    scope_options: Vec::new(),
                },
            },
        )
        .unwrap();

    let req = Request::new(1, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
        "session_id": session_id,
        "interaction_id": "ix-guard-1",
        "invocation_id": "inv-guard-1",
        "operation_id": "op-guard-1",
        "attempt": 1,
        "argument_digest": digest,
        "resolution": { "type": "approved" }
    }));

    // Busy: BranchOp.
    {
        runtime.shared.state.lock().await.set_non_turn_op_for_test(
            crate::runtime::ExclusiveOpKind::BranchOp,
            CancellationToken::new(),
        );
    }
    let err = resolve_interaction(&conn, &req).await.unwrap_err();
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    runtime
        .shared
        .state
        .lock()
        .await
        .clear_exclusive_op_for_test();

    // Busy: Command.
    {
        runtime.shared.state.lock().await.set_non_turn_op_for_test(
            crate::runtime::ExclusiveOpKind::Command,
            CancellationToken::new(),
        );
    }
    let err = resolve_interaction(&conn, &req).await.unwrap_err();
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    runtime
        .shared
        .state
        .lock()
        .await
        .clear_exclusive_op_for_test();

    // Non-interactive child (hold backend lock so sync_from_backend preserves
    // the test-injected descriptor/killed state on runtime.shared, exercising
    // both the guard and lock-free non-blocking check).
    let _backend_guard = runtime.backend.lock().await;
    runtime.shared.set_subsession_descriptor(Some(
        loom_protocol::subsession::SubsessionDescriptor {
            child_session_id: session_id.clone(),
            parent_session_id: "parent-1".to_string(),
            root_session_id: None,
            label: "worker".to_string(),
            description: String::new(),
            state: loom_protocol::subsession::SubsessionState::Idle,
            pause_reason: None,
            phase: loom_protocol::subsession::SubsessionPhase::Finished,
            started_at_ms: None,
            ended_at_ms: None,
            duration_ms: None,
            model: None,
            color: None,
            tool_use_id: None,
            pending_approvals: 0,
            interactive: false,
            depth: Some(1),
            usage: None,
            last_activity_at_ms: None,
            current_activity: None,
            error: None,
        },
    ));
    let err = resolve_interaction(&conn, &req).await.unwrap_err();
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    runtime.shared.set_subsession_descriptor(None);

    // Killed.
    runtime.shared.set_killed(true);
    let err = resolve_interaction(&conn, &req).await.unwrap_err();
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);

    // Deleting / unsubscribed / deleted.
    runtime.shared.set_killed(false);
    runtime.shared.mark_deleting();
    let err = resolve_interaction(&conn, &req).await.unwrap_err();
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    drop(_backend_guard);
}
