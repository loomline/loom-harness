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
    async fn compact(&mut self) -> Result<bool, LoomError> {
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
                    background_tasks: StdMutex::new(Vec::new()),
                }),
            )
            .await;
    }
    // Wrong session_id must NOT scan and resolve target_id.
    let wrong = Request::new(1, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
        "session_id": other_id,
        "interaction_id": "int-1",
        "resolution": {"type": "approved"}
    }));
    let res = resolve_interaction(&state, &wrong).await.unwrap();
    assert_eq!(res["status"], serde_json::json!("unknown"));
    // Matching session_id with wrong digest fails closed.
    let bad_digest = Request::new(2, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
        "session_id": target_id,
        "interaction_id": "int-1",
        "argument_digest": "sha256:wrong",
        "resolution": {"type": "approved"}
    }));
    assert!(resolve_interaction(&state, &bad_digest).await.is_err());
    // Correct session_id + digest resolves cleanly.
    let ok = Request::new(3, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
        "session_id": target_id,
        "interaction_id": "int-1",
        "argument_digest": "sha256:expected",
        "resolution": {"type": "approved"}
    }));
    let value = resolve_interaction(&state, &ok).await.unwrap();
    assert_eq!(value["status"], serde_json::json!("resolved"));
}
