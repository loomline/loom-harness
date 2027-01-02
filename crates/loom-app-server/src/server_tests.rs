use super::*;
use loom_protocol::{DEFAULT_MAX_FRAME_BYTES, read_frame};
use serde_json::json;
use tokio::io::BufReader;

#[tokio::test]
async fn oversized_outbound_frames_degrade_within_limit_and_read_cleanly() {
    let huge = "x".repeat(DEFAULT_MAX_FRAME_BYTES + 1024);

    let oversized_response = Outbound::Response(Response::success(
        RequestId::Number(7),
        json!({ "payload": huge }),
    ));
    let response_line = fit_outbound_frame(&oversized_response, DEFAULT_MAX_FRAME_BYTES)
        .expect("error fallback response fits");
    assert!(response_line.len() <= DEFAULT_MAX_FRAME_BYTES);
    let wire = format!("{response_line}\n");
    let mut reader = BufReader::new(wire.as_bytes());
    let frame = read_frame(&mut reader, DEFAULT_MAX_FRAME_BYTES)
        .await
        .expect("read_frame succeeds")
        .expect("frame present");
    let parsed: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(parsed["id"], 7);
    assert!(parsed.get("error").is_some());

    let oversized_event = Outbound::Notification(
        Notification::new(methods::SESSION_EVENT).with_params(json!({
            "session_id": "s-1",
            "log_epoch": 3,
            "seq": 42,
            "event_id": "ev-42",
            "timestamp": 1234,
            "event": {
                "type": "custom",
                "data": { "blob": "y".repeat(DEFAULT_MAX_FRAME_BYTES + 1024) }
            }
        })),
    );
    let event_line = fit_outbound_frame(&oversized_event, DEFAULT_MAX_FRAME_BYTES)
        .expect("error fallback event fits");
    assert!(event_line.len() <= DEFAULT_MAX_FRAME_BYTES);
    let wire = format!("{event_line}\n");
    let mut reader = BufReader::new(wire.as_bytes());
    let frame = read_frame(&mut reader, DEFAULT_MAX_FRAME_BYTES)
        .await
        .expect("read_frame succeeds")
        .expect("frame present");
    let parsed: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(parsed["params"]["session_id"], "s-1");
    assert_eq!(parsed["params"]["log_epoch"], 3);
    assert_eq!(parsed["params"]["seq"], 42);
    assert_eq!(parsed["params"]["event_id"], "ev-42");
    assert_eq!(parsed["params"]["event"]["type"], "error");
}

#[test]
fn oversized_non_session_notification_is_dropped_when_above_limit() {
    let oversized = Outbound::Notification(
        Notification::new("custom/huge").with_params(json!({ "blob": "z".repeat(256) })),
    );
    assert!(fit_outbound_frame(&oversized, 64).is_none());
}

#[tokio::test]
async fn fit_outbound_frame_strips_metadata_and_truncates_event_id_to_preserve_durable_seq() {
    let limit = 512usize;
    let oversized = Outbound::Notification(
        Notification::new(methods::SESSION_EVENT).with_params(json!({
            "session_id": "s-1",
            "log_epoch": 7,
            "seq": 99,
            "event_id": "e".repeat(2048),
            "timestamp": 1234,
            "execution": { "session_id": "s-1", "agent_id": "a", "invocation_id": "i".repeat(2048) },
            "frame": { "kind": "step", "index": 1, "extra": "f".repeat(2048) },
            "event": { "type": "custom", "data": { "blob": "x".repeat(2048) } }
        })),
    );
    let line = fit_outbound_frame(&oversized, limit)
        .expect("durable seq error fallback must not be dropped");
    assert!(
        line.len() <= limit,
        "fallback frame {} exceeded limit {limit}: {line}",
        line.len()
    );
    let parsed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["params"]["session_id"], "s-1");
    assert_eq!(parsed["params"]["log_epoch"], 7);
    assert_eq!(parsed["params"]["seq"], 99);
    assert!(parsed["params"].get("execution").is_none());
    assert!(parsed["params"].get("frame").is_none());
    assert_eq!(parsed["params"]["event"]["type"], "error");
}

#[tokio::test]
async fn configured_max_frame_bytes_below_default_limits_outbound_frames() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let blob_store = Arc::new(loom_artifacts::FileBlobStore::for_dir(
        dir.path().join("blobs"),
    ));
    let limit = 4096usize;
    let mut config =
        ServerConfig::new(blob_store).with_method("custom/huge_reply", |_state, _req| async {
            Ok(MethodOutcome::Result(json!({
                "payload": "x".repeat(16 * 1024)
            })))
        });
    config.max_frame_bytes = limit;
    let factory: crate::backend::BackendFactory =
        Arc::new(|_req| Err(LoomError::new(ErrorKind::Internal, "unused")));

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let server = tokio::spawn(serve(sr, sw, config, factory));
    let (read, mut write) = tokio::io::split(client_io);
    let mut reader = BufReader::new(read);

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": methods::INITIALIZE,
        "params": { "client_info": { "name": "test", "version": "0.1.0" } }
    });
    write
        .write_all(format!("{init}\n").as_bytes())
        .await
        .unwrap();
    write.flush().await.unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.len() <= limit);

    let huge_call = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "custom/huge_reply",
        "params": {}
    });
    write
        .write_all(format!("{huge_call}\n").as_bytes())
        .await
        .unwrap();
    write.flush().await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(
        line.len() <= limit,
        "outbound frame {} exceeded configured max_frame_bytes {limit}",
        line.len()
    );
    let parsed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["id"], 2);
    assert!(
        parsed.get("error").is_some(),
        "expected degraded error: {parsed}"
    );

    drop(write);
    drop(reader);
    let _ = server.await;
}

#[tokio::test]
async fn shutdown_under_immediate_policy_preserves_runtime_for_concurrent_subscriber() {
    struct NoopSteer;
    impl crate::backend::SteerSink for NoopSteer {
        fn steer(&self, _input: loom_core::AgentInput) -> bool {
            false
        }
    }
    struct DummyBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
    }
    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for DummyBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {
        }
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NoopSteer)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(loom_session::FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let (tx_a, _rx_a) = mpsc::channel(8);
    let (tx_b, _rx_b) = mpsc::channel(8);
    let config = ServerConfig::new(Arc::new(loom_artifacts::FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(store.clone())
    .with_ownership(ownership.clone())
    .with_detach_policy(SessionDetachPolicy::Immediate);
    let factory: BackendFactory = Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let conn_a = Arc::new(ConnectionState::new(config, factory, tx_a.clone()));
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            tx_a,
            8,
        )),
        backend: tokio::sync::Mutex::new(Box::new(DummyBackend {
            session_id: session_id.clone(),
            store,
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    ownership.insert(session_id.clone(), runtime.clone()).await;
    conn_a.ensure_subscribed(&session_id).await;

    // Hold `owners` so shutdown blocks right before `remove_subscriber`
    // (before the fix, `remove_subscriber` ran outside `owners` and saw 0).
    let owners_guard = ownership.lock_owners().await;
    let conn_a_shutdown = conn_a.clone();
    let shutdown_task = tokio::spawn(async move { shutdown(&conn_a_shutdown).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !conn_a.subscriptions.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown must drain conn_a subscriptions");

    let _sub_b = ownership.add_subscriber_with_ui(
        &session_id,
        tx_b,
        CancellationToken::new(),
        loom_protocol::ui_descriptors::ClientUiCapabilities::none(),
    );
    drop(owners_guard);
    shutdown_task.await.unwrap();

    assert!(
        ownership.get(&session_id).await.is_some(),
        "runtime must remain registered for concurrent subscriber"
    );
    assert!(!runtime.is_detached());
    assert!(!runtime.shared.is_unsubscribed());
    assert_eq!(ownership.subscriber_count(&session_id), 1);
}

#[tokio::test]
async fn idle_reclaim_of_parent_hosted_child_wrapper_preserves_child_shared_and_approvals() {
    use loom_core::PermissionBroker;
    use loom_session::FileSessionStore;

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let child_id = store.create().unwrap().id;
    let journal_dir = dir.path().join("journals");
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let (parent_tx, mut parent_rx) = mpsc::channel(16);
    ownership.add_subscriber("parent-1", parent_tx, CancellationToken::new());

    let child_shared = Arc::new(
        crate::runtime::RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store.clone(),
            ownership.clone(),
            16,
            None,
            Some(&journal_dir),
            None,
        )
        .expect("child shared with journal"),
    );
    child_shared.set_parent_session_id(Some("parent-1".to_string()));
    ownership
        .register_child_shared(child_id.clone(), child_shared.clone())
        .await;

    // Start a pending approval on the parent-hosted child broker.
    let broker = crate::broker::ProtocolPermissionBroker::new(child_shared.clone());
    let approval_task = tokio::spawn(async move {
        broker
            .request_approval(&loom_core::PermissionRequest::new(
                "call-1",
                "write",
                json!({ "path": "x" }),
                loom_core::PermissionMode::new("ask"),
                false,
            ))
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while child_shared.pending_ui_prompt_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pending approval registered");

    // Non-subscribing load_or_get (via model/list) wraps the live child_shared with a short idle TTL.
    let shutdowns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shutdowns_ref = shutdowns.clone();
    struct NoopSteer;
    impl crate::backend::SteerSink for NoopSteer {
        fn steer(&self, _input: loom_core::AgentInput) -> bool {
            false
        }
    }
    struct CountingDummyBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        shutdowns: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for CountingDummyBackend {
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
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NoopSteer)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
        async fn shutdown(&mut self) {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
        }
    }
    let factory_store = store.clone();
    let factory: BackendFactory = Arc::new(move |req| {
        Ok(Box::new(CountingDummyBackend {
            session_id: req.session_id.unwrap(),
            store: factory_store.clone(),
            shutdowns: shutdowns_ref.clone(),
        }))
    });
    let (conn_tx, _conn_rx) = mpsc::channel(8);
    let config = ServerConfig::new(Arc::new(loom_artifacts::FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(store)
    .with_ownership(ownership.clone())
    .with_journal_dir(&journal_dir)
    .with_idle_runtime_ttl(Some(Duration::from_millis(40)));
    let conn = Arc::new(ConnectionState::new(config, factory, conn_tx));
    handlers::dispatch(
        conn.clone(),
        Request::new(1, methods::MODEL_LIST).with_params(json!({ "session_id": child_id })),
    )
    .await;
    let wrapper = ownership
        .get(&child_id)
        .await
        .expect("model/list cold-loaded wrapper runtime");
    assert_eq!(ownership.subscriber_count(&child_id), 0);
    assert!(Arc::ptr_eq(&wrapper.shared, &child_shared));
    assert_eq!(
        wrapper.ownership,
        crate::runtime::RuntimeOwnership::ParentHostedChild
    );

    // Wait for the idle reclaim timer to remove and tear down the wrapper.
    tokio::time::timeout(Duration::from_secs(2), async {
        while ownership.get(&child_id).await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle reclaim removed wrapper runtime");
    tokio::time::timeout(Duration::from_secs(2), async {
        while shutdowns.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("wrapper backend shut down");

    assert!(!child_shared.is_deleted());
    assert!(!child_shared.is_unsubscribed());
    assert_eq!(
        child_shared.pending_ui_prompt_count(),
        1,
        "idle reclaim of wrapper must not cancel pending child approval"
    );
    assert!(!approval_task.is_finished());

    // Events still flow from child_shared to the parent subscriber.
    child_shared
        .emit(loom_protocol::SessionEvent::SubsessionUpdated {
            descriptor: loom_protocol::subsession::SubsessionDescriptor {
                child_session_id: child_id.clone(),
                parent_session_id: "parent-1".to_string(),
                root_session_id: None,
                label: "child".to_string(),
                description: String::new(),
                state: loom_protocol::subsession::SubsessionState::Running,
                pause_reason: None,
                phase: loom_protocol::subsession::SubsessionPhase::Running,
                started_at_ms: None,
                ended_at_ms: None,
                duration_ms: None,
                model: None,
                color: None,
                tool_use_id: None,
                pending_approvals: 1,
                interactive: true,
                depth: None,
                usage: None,
                last_activity_at_ms: None,
                current_activity: None,
                error: None,
            },
        })
        .await;
    let mut saw_subsession_update = false;
    while let Ok(msg) = parent_rx.try_recv() {
        if let Outbound::Notification(n) = msg
            && n.params
                .as_ref()
                .and_then(|p| p.pointer("/event/type"))
                .and_then(Value::as_str)
                == Some("subsession_updated")
        {
            saw_subsession_update = true;
        }
    }
    assert!(saw_subsession_update, "child_shared must keep emitting");
    let _ = crate::broker::resolve_all_pending(&child_shared, "cancelled").await;
    let _ = approval_task.await;
}

#[tokio::test]
async fn immediate_disconnect_of_parent_hosted_child_tab_preserves_child_shared_and_approvals() {
    use loom_core::PermissionBroker;
    use loom_session::FileSessionStore;

    struct NoopSteer;
    impl crate::backend::SteerSink for NoopSteer {
        fn steer(&self, _input: loom_core::AgentInput) -> bool {
            false
        }
    }
    struct DummyBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
    }
    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for DummyBackend {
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
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NoopSteer)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let child_id = store.create().unwrap().id;
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let (parent_tx, mut parent_rx) = mpsc::channel(16);
    ownership.add_subscriber("parent-1", parent_tx, CancellationToken::new());

    let child_shared = Arc::new(
        crate::runtime::RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store.clone(),
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .expect("child shared"),
    );
    child_shared.set_parent_session_id(Some("parent-1".to_string()));
    ownership
        .register_child_shared(child_id.clone(), child_shared.clone())
        .await;

    let broker = crate::broker::ProtocolPermissionBroker::new(child_shared.clone());
    let approval_task = tokio::spawn(async move {
        broker
            .request_approval(&loom_core::PermissionRequest::new(
                "call-2",
                "write",
                json!({ "path": "y" }),
                loom_core::PermissionMode::new("ask"),
                false,
            ))
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while child_shared.pending_ui_prompt_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pending approval registered");

    let (tab_tx, _tab_rx) = mpsc::channel(8);
    let config = ServerConfig::new(Arc::new(loom_artifacts::FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(store.clone())
    .with_ownership(ownership.clone())
    .with_detach_policy(SessionDetachPolicy::Immediate);
    let factory: BackendFactory = Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let tab_conn = Arc::new(ConnectionState::new(config, factory, tab_tx));
    let wrapper = Arc::new(SessionRuntime {
        shared: child_shared.clone(),
        backend: tokio::sync::Mutex::new(Box::new(DummyBackend {
            session_id: child_id.clone(),
            store,
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::ParentHostedChild,
        detached: AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    ownership.insert(child_id.clone(), wrapper.clone()).await;
    tab_conn.ensure_subscribed(&child_id).await;

    shutdown(&tab_conn).await;

    assert!(wrapper.is_detached());
    assert!(ownership.get(&child_id).await.is_none());
    assert!(!child_shared.is_deleted());
    assert!(!child_shared.is_unsubscribed());
    assert_eq!(
        child_shared.pending_ui_prompt_count(),
        1,
        "Immediate disconnect of child tab must not cancel pending child approval"
    );
    assert!(!approval_task.is_finished());

    child_shared
        .emit(loom_protocol::SessionEvent::SubsessionUpdated {
            descriptor: loom_protocol::subsession::SubsessionDescriptor {
                child_session_id: child_id.clone(),
                parent_session_id: "parent-1".to_string(),
                root_session_id: None,
                label: "child".to_string(),
                description: String::new(),
                state: loom_protocol::subsession::SubsessionState::Running,
                pause_reason: None,
                phase: loom_protocol::subsession::SubsessionPhase::Running,
                started_at_ms: None,
                ended_at_ms: None,
                duration_ms: None,
                model: None,
                color: None,
                tool_use_id: None,
                pending_approvals: 1,
                interactive: true,
                depth: None,
                usage: None,
                last_activity_at_ms: None,
                current_activity: None,
                error: None,
            },
        })
        .await;
    let mut saw_subsession_update = false;
    while let Ok(msg) = parent_rx.try_recv() {
        if let Outbound::Notification(n) = msg
            && n.params
                .as_ref()
                .and_then(|p| p.pointer("/event/type"))
                .and_then(Value::as_str)
                == Some("subsession_updated")
        {
            saw_subsession_update = true;
        }
    }
    assert!(saw_subsession_update, "child_shared must keep emitting");
    let _ = crate::broker::resolve_all_pending(&child_shared, "cancelled").await;
    let _ = approval_task.await;
}
