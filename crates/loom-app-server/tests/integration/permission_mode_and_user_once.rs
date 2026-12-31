use std::sync::{Arc, Mutex};

use loom_app_server::ServerConfig;
use loom_app_server::backend::{
    ApprovalRecorder, BackendCapabilities, BackendRequest, RememberedApproval, SessionBackend,
};
use loom_app_server::broker::{ProtocolPermissionBroker, resolve_interaction_authoritative};
use loom_app_server::permission_control::{ApprovalScopePlan, PermissionModeSwitchHandle};
use loom_app_server::runtime::RuntimeShared;
use loom_core::{
    ApprovalMode, ApprovalReason, GrantScope, InteractionResolution, LoomError, PermissionBroker,
    PermissionDecision, PermissionMode, PermissionRequest, ToolAnnotations,
};
use loom_protocol::params::{
    InteractionResolveParams, PermissionModeDescriptor, PermissionModeRisk,
};
use loom_session::FileSessionStore;
use serde_json::json;

struct RecordingModeHandle {
    modes: Arc<Mutex<Vec<String>>>,
}

impl PermissionModeSwitchHandle for RecordingModeHandle {
    fn set_permission_mode(&self, mode: &str) -> Result<String, LoomError> {
        self.modes.lock().unwrap().push(mode.to_string());
        Ok(mode.to_string())
    }
}

struct RecordingApprovalRecorder {
    remember_calls: Arc<Mutex<usize>>,
    plan: ApprovalScopePlan,
}

impl ApprovalRecorder for RecordingApprovalRecorder {
    fn suggest_approval_scopes(&self, _request: &PermissionRequest) -> ApprovalScopePlan {
        self.plan.clone()
    }

    fn remember_tool_approval(
        &self,
        _interaction: &loom_core::PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        *self.remember_calls.lock().unwrap() += 1;
        panic!("remember_tool_approval must not be called for UserOnce approvals");
    }

    fn remember_tool_approval_with_scope(
        &self,
        _interaction: &loom_core::PendingInteraction,
        _scope: &GrantScope,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        *self.remember_calls.lock().unwrap() += 1;
        panic!("remember_tool_approval_with_scope must not be called for UserOnce approvals");
    }
}

#[test]
fn permission_mode_descriptor_aliases_cycle_eligible_and_resolve() {
    let raw = json!({ "id": "custom" });
    let decoded: PermissionModeDescriptor = serde_json::from_value(raw).unwrap();
    assert!(decoded.cycle_eligible);
    assert!(decoded.aliases.is_empty());

    let caps = BackendCapabilities::default().with_permission_mode_descriptors(vec![
        PermissionModeDescriptor {
            id: "accept-edits".to_string(),
            label: Some("Accept Edits".to_string()),
            risk: Some(PermissionModeRisk::Low),
            aliases: vec!["auto".to_string(), "edits".to_string()],
            cycle_eligible: true,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "bypass".to_string(),
            label: Some("Bypass All".to_string()),
            risk: Some(PermissionModeRisk::High),
            aliases: vec!["turbo".to_string()],
            cycle_eligible: false,
            ..Default::default()
        },
    ]);
    assert_eq!(
        caps.resolve_permission_mode("AUTO").map(|d| d.id.as_str()),
        Some("accept-edits")
    );
    assert_eq!(
        caps.resolve_permission_mode("turbo")
            .map(|d| d.cycle_eligible),
        Some(false)
    );
    assert!(caps.resolve_permission_mode("nonexistent").is_none());
}

#[tokio::test]
async fn broker_populates_scope_plan_and_executor_clamps_user_once() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let created = store.create().unwrap();
    let remember_calls = Arc::new(Mutex::new(0usize));
    let recorder: Arc<dyn ApprovalRecorder> = Arc::new(RecordingApprovalRecorder {
        remember_calls: Arc::clone(&remember_calls),
        plan: ApprovalScopePlan::with_scopes(
            vec![
                GrantScope::Once,
                GrantScope::Session {
                    key: "Command prefix: cargo test *".to_string(),
                },
            ],
            vec!["Command prefix: cargo test *".to_string()],
        ),
    });
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let shared = Arc::new(RuntimeShared::new(
        created.id.clone(),
        store.clone(),
        tx,
        64,
    ));
    shared.state.lock().await.approval_recorder = Some(recorder);

    let broker = ProtocolPermissionBroker::new(Arc::clone(&shared));
    let req = PermissionRequest::new(
        "call-1",
        "run_cmd",
        json!({ "command": "rm -rf /" }),
        PermissionMode::new(PermissionMode::GUARDED),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_shell_command_arg("command"))
    .with_reason(ApprovalReason::DangerousCommand {
        detail: "recursive removal of root".to_string(),
    })
    .with_approval_mode(ApprovalMode::UserOnce)
    .with_execution_scope("local", Some("Local host".to_string()));

    let shared_for_resolve = Arc::clone(&shared);
    let broker_task = tokio::spawn(async move { broker.request_approval(&req).await });

    // Wait until the pending interaction is persisted.
    let pending_item = loop {
        let session = store.load(&created.id).unwrap();
        let pending = loom_session::pending_ephemeral_interactions(&session).unwrap();
        if let Some(item) = pending.into_iter().next() {
            assert_eq!(item.approval_mode, ApprovalMode::UserOnce);
            assert_eq!(item.scope_options, vec![GrantScope::Once]);
            assert_eq!(item.execution_scope_label.as_deref(), Some("Local host"));
            assert!(item.always_allow_unavailable_reason.is_some());
            break item;
        }
        tokio::task::yield_now().await;
    };
    let pending_id = pending_item.id.clone();

    // Attempt to force Persistent grant on a UserOnce approval; executor must clamp to Once.
    let params = InteractionResolveParams {
        session_id: created.id.clone(),
        interaction_id: pending_id.clone(),
        resolution: InteractionResolution::approved_with_scope(GrantScope::Persistent {
            rule: "rm *".to_string(),
            destination: "project".to_string(),
        }),
        invocation_id: pending_item.invocation_id.unwrap(),
        operation_id: pending_item.operation_id.unwrap(),
        attempt: pending_item.attempt.unwrap(),
        argument_digest: pending_item.argument_digest.unwrap(),
    };
    resolve_interaction_authoritative(&shared_for_resolve, &params)
        .await
        .unwrap();
    let decision = broker_task.await.unwrap();
    assert_eq!(decision, PermissionDecision::Allow);
    assert_eq!(*remember_calls.lock().unwrap(), 0);

    // Persisted resolution must be clamped to GrantScope::Once.
    let session = store.load(&created.id).unwrap();
    let resolved = session.entries.iter().find_map(|e| match &e.kind {
        loom_session::EntryKind::InteractionResolved {
            interaction_id,
            resolution,
        } if interaction_id == &pending_id => Some(resolution.clone()),
        _ => None,
    });
    assert_eq!(
        resolved,
        Some(InteractionResolution::approved_with_scope(GrantScope::Once))
    );

    // Silence unused imports when compiling without extra tests.
    let _ = (
        std::marker::PhantomData::<BackendRequest>,
        std::marker::PhantomData::<ServerConfig>,
        std::marker::PhantomData::<dyn SessionBackend>,
    );
}

#[test]
fn permission_mode_switch_handle_records_canonical_mode() {
    let modes = Arc::new(Mutex::new(Vec::new()));
    let handle = RecordingModeHandle {
        modes: Arc::clone(&modes),
    };
    assert_eq!(handle.set_permission_mode("guarded").unwrap(), "guarded");
    assert_eq!(modes.lock().unwrap().as_slice(), &["guarded".to_string()]);
}

#[tokio::test]
async fn broker_never_bypasses_user_once_with_remembered_approval() {
    struct AlwaysMatch;
    impl RememberedApproval for AlwaysMatch {
        fn matches(&self, _request: &PermissionRequest) -> bool {
            true
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let created = store.create().unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let shared = Arc::new(RuntimeShared::new(
        created.id.clone(),
        store.clone(),
        tx,
        64,
    ));
    shared
        .state
        .lock()
        .await
        .remembered_approvals
        .push(Arc::new(AlwaysMatch));

    let broker = ProtocolPermissionBroker::new(Arc::clone(&shared));
    let req = PermissionRequest::new(
        "call-danger",
        "run_cmd",
        json!({ "command": "rm -rf /" }),
        PermissionMode::new(PermissionMode::GUARDED),
        false,
    )
    .with_approval_mode(ApprovalMode::UserOnce);

    let broker_task = tokio::spawn(async move { broker.request_approval(&req).await });
    let pending_item = loop {
        let session = store.load(&created.id).unwrap();
        let pending = loom_session::pending_ephemeral_interactions(&session).unwrap();
        if let Some(item) = pending.into_iter().next() {
            break item;
        }
        tokio::task::yield_now().await;
    };
    let params = InteractionResolveParams {
        session_id: created.id.clone(),
        interaction_id: pending_item.id,
        resolution: InteractionResolution::denied(Some("no".to_string())),
        invocation_id: pending_item.invocation_id.unwrap(),
        operation_id: pending_item.operation_id.unwrap(),
        attempt: pending_item.attempt.unwrap(),
        argument_digest: pending_item.argument_digest.unwrap(),
    };
    resolve_interaction_authoritative(&shared, &params)
        .await
        .unwrap();
    let decision = broker_task.await.unwrap();
    assert!(matches!(decision, PermissionDecision::UserRejected { .. }));
}

#[tokio::test]
async fn broker_session_scope_approval_honors_authoritative_invalidation() {
    struct NoopApproval;
    impl RememberedApproval for NoopApproval {
        fn matches(&self, _request: &PermissionRequest) -> bool {
            false
        }
    }
    struct ScopedRecorder {
        granted_scope: Arc<Mutex<Option<(String, String)>>>,
        fingerprint: Arc<Mutex<String>>,
    }
    impl ApprovalRecorder for ScopedRecorder {
        fn remember_tool_approval(
            &self,
            _interaction: &loom_core::PendingInteraction,
        ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
            Ok(Arc::new(NoopApproval))
        }
        fn remember_tool_approval_with_scope(
            &self,
            interaction: &loom_core::PendingInteraction,
            _scope: &GrantScope,
        ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
            *self.granted_scope.lock().unwrap() = Some((
                interaction.execution_scope.clone().unwrap_or_default(),
                self.fingerprint.lock().unwrap().clone(),
            ));
            Ok(Arc::new(NoopApproval))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let created = store.create().unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let shared = Arc::new(RuntimeShared::new(
        created.id.clone(),
        store.clone(),
        tx,
        64,
    ));
    let granted_scope = Arc::new(Mutex::new(None));
    let fingerprint = Arc::new(Mutex::new("fp-1".to_string()));
    shared.state.lock().await.approval_recorder = Some(Arc::new(ScopedRecorder {
        granted_scope: Arc::clone(&granted_scope),
        fingerprint: Arc::clone(&fingerprint),
    }));

    let broker = ProtocolPermissionBroker::new(Arc::clone(&shared));
    let req = PermissionRequest::new(
        "call-1",
        "run_cmd",
        json!({ "command": "cargo test -p a" }),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_execution_scope("local", None);

    let shared_resolve = Arc::clone(&shared);
    let t1 = tokio::spawn({
        let broker = ProtocolPermissionBroker::new(Arc::clone(&shared));
        let req = req.clone();
        async move { broker.request_approval(&req).await }
    });
    let pending_id = loop {
        let session = store.load(&created.id).unwrap();
        let pending = loom_session::pending_ephemeral_interactions(&session).unwrap();
        if let Some(item) = pending.into_iter().next() {
            break item;
        }
        tokio::task::yield_now().await;
    };
    resolve_interaction_authoritative(
        &shared_resolve,
        &InteractionResolveParams {
            session_id: created.id.clone(),
            interaction_id: pending_id.id,
            resolution: InteractionResolution::approved_with_scope(GrantScope::Session {
                key: "Command prefix: cargo test *".to_string(),
            }),
            invocation_id: pending_id.invocation_id.unwrap(),
            operation_id: pending_id.operation_id.unwrap(),
            attempt: pending_id.attempt.unwrap(),
            argument_digest: pending_id.argument_digest.unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(t1.await.unwrap(), PermissionDecision::Allow);
    assert_eq!(
        *granted_scope.lock().unwrap(),
        Some(("local".to_string(), "fp-1".to_string()))
    );

    // After fingerprint/mode change (or execution_scope change), broker must prompt again.
    *fingerprint.lock().unwrap() = "fp-2".to_string();
    let t2 = tokio::spawn({
        let req = req.clone();
        async move { broker.request_approval(&req).await }
    });
    let pending_id_2 = loop {
        let session = store.load(&created.id).unwrap();
        let pending = loom_session::pending_ephemeral_interactions(&session).unwrap();
        if let Some(item) = pending.into_iter().next() {
            break item;
        }
        tokio::task::yield_now().await;
    };
    resolve_interaction_authoritative(
        &shared_resolve,
        &InteractionResolveParams {
            session_id: created.id.clone(),
            interaction_id: pending_id_2.id,
            resolution: InteractionResolution::denied(Some("re-prompted".to_string())),
            invocation_id: pending_id_2.invocation_id.unwrap(),
            operation_id: pending_id_2.operation_id.unwrap(),
            attempt: pending_id_2.attempt.unwrap(),
            argument_digest: pending_id_2.argument_digest.unwrap(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        t2.await.unwrap(),
        PermissionDecision::UserRejected { .. }
    ));
}

#[tokio::test]
async fn concurrent_set_permission_mode_publishes_authoritative_mode_in_order() {
    use loom_app_server::{BackendFactory, SessionOwnershipRegistry, serve};
    use loom_core::AgentEndReason;
    use loom_protocol::SessionEvent;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct SlowFirstModeHandle {
        current: Arc<Mutex<String>>,
        first_entered: Arc<tokio::sync::Notify>,
        release_first: Arc<tokio::sync::Notify>,
        first: Arc<std::sync::atomic::AtomicBool>,
    }

    impl PermissionModeSwitchHandle for SlowFirstModeHandle {
        fn set_permission_mode(&self, mode: &str) -> Result<String, LoomError> {
            if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.first_entered.notify_one();
                // Block briefly so a concurrent second RPC races unless serialized.
                std::thread::sleep(std::time::Duration::from_millis(80));
                let _ = &self.release_first;
            }
            *self.current.lock().unwrap() = mode.to_string();
            Ok(mode.to_string())
        }
    }

    struct DummyBackend {
        id: String,
        store: Arc<dyn loom_session::SessionStore>,
        handle: Arc<dyn PermissionModeSwitchHandle>,
        current: Arc<Mutex<String>>,
    }

    #[async_trait::async_trait]
    impl SessionBackend for DummyBackend {
        fn session_id(&self) -> String {
            self.id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn loom_session::SessionStore> {
            Arc::clone(&self.store)
        }
        fn set_permission_broker(&mut self, _b: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn loom_app_server::SteerSink> {
            struct Noop;
            impl loom_app_server::SteerSink for Noop {
                fn steer(&self, _i: loom_core::AgentInput) -> bool {
                    false
                }
            }
            Box::new(Noop)
        }
        fn permission_mode_switch_handle(&self) -> Option<Arc<dyn PermissionModeSwitchHandle>> {
            Some(Arc::clone(&self.handle))
        }
        fn session_info(&self) -> loom_protocol::SessionInfo {
            let mut info = loom_protocol::SessionInfo::default();
            info.permission_mode = Some(self.current.lock().unwrap().clone());
            info
        }
        async fn run_turn(
            &mut self,
            _i: loom_core::AgentInput,
            _c: loom_core::CancellationToken,
            _on: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(
            &mut self,
            _cancel: loom_core::CancellationToken,
        ) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let current = Arc::new(Mutex::new("default".to_string()));
    let first_entered = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let handle: Arc<dyn PermissionModeSwitchHandle> = Arc::new(SlowFirstModeHandle {
        current: Arc::clone(&current),
        first_entered: Arc::clone(&first_entered),
        release_first: Arc::clone(&release_first),
        first: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let server_config = ServerConfig::new(Arc::new(loom_artifacts::FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(Arc::clone(&store))
    .with_ownership(ownership);
    let factory_store = Arc::clone(&store);
    let factory_handle = Arc::clone(&handle);
    let factory_current = Arc::clone(&current);
    let factory: BackendFactory = Arc::new(move |_req| {
        let session = factory_store.create()?;
        Ok(Box::new(DummyBackend {
            id: session.id,
            store: Arc::clone(&factory_store),
            handle: Arc::clone(&factory_handle),
            current: Arc::clone(&factory_current),
        }))
    });

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_read, s_write) = tokio::io::split(server_io);
    let _srv = tokio::spawn(async move { serve(s_read, s_write, server_config, factory).await });
    let (c_read, mut c_write) = tokio::io::split(client_io);
    let mut lines = BufReader::new(c_read).lines();

    async fn send(w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, msg: serde_json::Value) {
        let mut s = msg.to_string();
        s.push('\n');
        w.write_all(s.as_bytes()).await.unwrap();
    }
    send(
        &mut c_write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"client_info":{"name":"t","version":"1"}}}),
    )
    .await;
    let _ = lines.next_line().await.unwrap().unwrap();
    send(
        &mut c_write,
        json!({"jsonrpc":"2.0","id":2,"method":"session/create","params":{}}),
    )
    .await;
    let create_resp: serde_json::Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let session_id = create_resp["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    send(
        &mut c_write,
        json!({"jsonrpc":"2.0","id":3,"method":"session/subscribe","params":{"session_id": session_id}}),
    )
    .await;
    let _ = lines.next_line().await.unwrap().unwrap();

    // Send two concurrent mode switches back-to-back.
    send(
        &mut c_write,
        json!({"jsonrpc":"2.0","id":4,"method":"session/set_permission_mode","params":{"session_id": session_id, "mode": "guarded"}}),
    )
    .await;
    send(
        &mut c_write,
        json!({"jsonrpc":"2.0","id":5,"method":"session/set_permission_mode","params":{"session_id": session_id, "mode": "accept-edits"}}),
    )
    .await;

    let mut responses = 0usize;
    let mut last_state_mode: Option<String> = None;
    while responses < 2 {
        let line = lines.next_line().await.unwrap().unwrap();
        let val: serde_json::Value = serde_json::from_str(&line).unwrap();
        if val.get("id").is_some() {
            responses += 1;
        } else if val.get("method").and_then(|m| m.as_str()) == Some("session/event")
            && let Ok(params) =
                serde_json::from_value::<loom_protocol::SessionEventParams>(val["params"].clone())
            && let SessionEvent::StateChanged { info } = params.event
        {
            last_state_mode = info.permission_mode;
        }
    }
    let authoritative = current.lock().unwrap().clone();
    assert_eq!(last_state_mode.as_deref(), Some(authoritative.as_str()));
}
