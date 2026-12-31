use crate::common;
use std::sync::Arc;

use crate::common::TestEnv;
use loom_app_server::broker::{MAX_PERSISTED_APPROVAL_ARG_BYTES, ProtocolPermissionBroker};
use loom_app_server::ownership::SessionOwnershipRegistry;
use loom_app_server::runtime::RuntimeShared;
use loom_core::{
    ContentBlock, ExecutionRef, InteractionKind, InteractionResolution, Message,
    PendingInteraction, PermissionBroker, PermissionMode, PermissionRequest, SuspensionRequest,
    canonical_arguments_digest,
};
use loom_session::{EntryKind, SessionStore};
use serde_json::json;

#[tokio::test]
async fn broker_redacts_secrets_and_bounds_oversized_args_preserving_canonical_digest() {
    let env = TestEnv::new(vec![]);
    let store: Arc<dyn SessionStore> = Arc::new(env.store());
    let session = store.create().expect("create session");
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            session.id.clone(),
            store.clone(),
            ownership,
            128,
            None,
            None,
            None,
        )
        .expect("runtime shared"),
    );
    let broker = ProtocolPermissionBroker::new(shared.clone());

    let secret = "sk-proj-1234567890abcdefghijklmnopqrstuvwxyz";
    let huge = "x".repeat(MAX_PERSISTED_APPROVAL_ARG_BYTES + 2048);
    let raw_args = json!({
        "api_key": secret,
        "command": format!("curl -H 'Authorization: Bearer {secret}' https://example.com --data {huge}"),
    });
    let expected_digest = canonical_arguments_digest(&raw_args);
    let request = PermissionRequest::new(
        "call-secret-1",
        "shell",
        raw_args,
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    );

    let handle = tokio::spawn({
        let broker = ProtocolPermissionBroker::new(shared.clone());
        let request = request.clone();
        async move { broker.request_approval(&request).await }
    });

    // Wait until the pending interaction entry is appended.
    let pending = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let loaded = store.load(&session.id).unwrap();
            let found = loom_session::pending_ephemeral_interactions(&loaded).unwrap();
            if let Some(first) = found.into_iter().next() {
                break first;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pending interaction persisted");

    assert_eq!(
        pending.argument_digest.as_deref(),
        Some(expected_digest.as_str())
    );
    let InteractionKind::ToolApproval { arguments, .. } = &pending.kind else {
        panic!("expected ToolApproval");
    };
    let serialized = serde_json::to_string(arguments).unwrap();
    assert!(
        !serialized.contains(secret),
        "secret must never be persisted in PendingInteraction: {serialized}"
    );
    assert!(
        serialized.len() <= MAX_PERSISTED_APPROVAL_ARG_BYTES,
        "persisted arguments must be bounded: len={} > {MAX_PERSISTED_APPROVAL_ARG_BYTES}",
        serialized.len()
    );
    assert_eq!(arguments["_truncated"], json!(true));

    // Also verify a secret-bearing non-oversized payload is redacted while keeping digest.
    let small_secret_args = json!({
        "api_key": secret,
        "note": format!("use {secret}"),
    });
    let small_digest = canonical_arguments_digest(&small_secret_args);
    let small_req = PermissionRequest::new(
        "call-secret-2",
        "http",
        small_secret_args,
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    );
    let small_handle = tokio::spawn(async move { broker.request_approval(&small_req).await });
    let small_pending = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let loaded = store.load(&session.id).unwrap();
            let found = loom_session::pending_ephemeral_interactions(&loaded).unwrap();
            if let Some(item) = found.into_iter().find(|i| i.id != pending.id) {
                break item;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second pending interaction persisted");
    assert_eq!(
        small_pending.argument_digest.as_deref(),
        Some(small_digest.as_str())
    );
    let small_ser = serde_json::to_string(&small_pending.kind).unwrap();
    assert!(!small_ser.contains(secret), "secret leaked: {small_ser}");

    drop(handle);
    drop(small_handle);
}

#[tokio::test]
async fn reload_preserves_durable_suspension_records_while_denying_orphan_ephemeral_entries() {
    let env = TestEnv::new(vec![]);
    let store = env.store();
    let session = store.create().expect("create session");
    let call_args = json!({ "path": "notes.md" });
    let digest = canonical_arguments_digest(&call_args);

    store
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::assistant(vec![ContentBlock::tool_call(
                    "call-dur-1",
                    "write",
                    call_args,
                )]),
            },
        )
        .unwrap();
    store
        .append(
            &session.id,
            EntryKind::SuspensionRecord {
                execution: ExecutionRef::new(&session.id, "agent", "inv-dur-1")
                    .for_operation("op-dur-1"),
                request: SuspensionRequest::ConfirmationRequired {
                    header: loom_core::SuspensionHeader {
                        interaction_id: "ix-dur-1".to_string(),
                        tool_call_id: "call-dur-1".to_string(),
                        operation_id: "op-dur-1".to_string(),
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
    // Orphan ephemeral entry (no durable SuspensionRecord backing) must still be denied on load.
    store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    "ix-orphan-1",
                    "call-orphan",
                    "bash",
                    json!({ "command": "ls" }),
                    None,
                ),
            },
        )
        .unwrap();

    // Use a minimal backend supporting durable suspension resume to verify
    // `session/load` preserves the durable record while denying only the orphan
    // ephemeral entry, and `interaction/resolve` resumes cleanly.
    struct NoopSteer;
    impl loom_app_server::SteerSink for NoopSteer {
        fn steer(&self, _input: loom_core::AgentInput) -> bool {
            false
        }
    }
    struct ResumingBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        resumed: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl loom_app_server::SessionBackend for ResumingBackend {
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
        fn steering_handle(&self) -> Box<dyn loom_app_server::SteerSink> {
            Box::new(NoopSteer)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: loom_core::CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, loom_core::LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(
            &mut self,
            _cancel: loom_core::CancellationToken,
        ) -> Result<bool, loom_core::LoomError> {
            Ok(false)
        }
        async fn resume_suspension(
            &mut self,
            interaction_id: &str,
            resolution: InteractionResolution,
            _cancel: loom_core::CancellationToken,
            on_prepared: Option<tokio::sync::oneshot::Sender<Result<(), loom_core::LoomError>>>,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, loom_core::LoomError> {
            self.store.append(
                &self.session_id,
                EntryKind::SuspensionResolved {
                    execution: ExecutionRef::new(&self.session_id, "agent", "inv-dur-1")
                        .for_operation("op-dur-1"),
                    interaction_id: interaction_id.to_string(),
                    resolution,
                    grant_ref: None,
                },
            )?;
            self.resumed
                .lock()
                .unwrap()
                .push(interaction_id.to_string());
            if let Some(tx) = on_prepared {
                let _ = tx.send(Ok(()));
            }
            Ok(loom_core::AgentEndReason::Completed)
        }
    }

    let resumed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let store_arc: Arc<dyn SessionStore> = Arc::new(store.clone());
    let config = loom_app_server::ServerConfig::new(Arc::new(common::MemoryBlobStore::default()))
        .with_store(store_arc.clone());
    let resumed_for_factory = resumed.clone();
    let store_for_factory = store_arc.clone();
    let factory: loom_app_server::BackendFactory = Arc::new(move |req| {
        let session_id = req.session_id.unwrap_or_else(|| "missing".to_string());
        Ok(Box::new(ResumingBackend {
            session_id,
            store: store_for_factory.clone(),
            resumed: resumed_for_factory.clone(),
        }))
    });
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_r, server_w) = tokio::io::split(server_io);
    let _server_task = tokio::spawn(async move {
        let _ = loom_app_server::serve(
            tokio::io::BufReader::new(server_r),
            server_w,
            config,
            factory,
        )
        .await;
    });
    let mut client = common::TestClient::new(client_io);
    let _ = env;
    client.initialize().await;

    let loaded = client
        .call("session/load", json!({ "session_id": session.id }))
        .await;
    let pending = loaded["snapshot"]["pending_interactions"]
        .as_array()
        .expect("pending_interactions array");
    assert_eq!(
        pending.len(),
        1,
        "only durable suspension should remain: {pending:?}"
    );
    assert_eq!(pending[0]["id"], json!("ix-dur-1"));
    assert_eq!(pending[0]["argument_digest"], json!(digest));

    // Confirm orphan ephemeral entry was auto-denied while durable record stays unresolved.
    let reloaded = store.load(&session.id).unwrap();
    let orphan_resolved = reloaded.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::InteractionResolved { interaction_id, resolution }
                if interaction_id == "ix-orphan-1"
                    && matches!(resolution, InteractionResolution::Denied { .. })
        )
    });
    assert!(
        orphan_resolved,
        "orphan ephemeral interaction must be auto-denied"
    );
    assert_eq!(
        loom_session::pending_suspensions(&reloaded).unwrap().len(),
        1
    );

    // Resolving the durable suspension resumes cleanly.
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session.id,
                "interaction_id": "ix-dur-1",
                "invocation_id": "inv-dur-1",
                "operation_id": "op-dur-1",
                "attempt": 1,
                "argument_digest": digest,
                "resolution": { "type": "approved" }
            }),
        )
        .await;
    assert_eq!(resolved["status"], json!("resolved"));
    assert_eq!(*resumed.lock().unwrap(), vec!["ix-dur-1"]);
}
