mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, prompt_params, upload};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_artifacts::BlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ArtifactRef, CancellationToken, LoomError, Message,
    PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Notify;

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

enum Behavior {
    ApprovalThenRelease {
        release: Arc<Notify>,
    },
    BlockForever {
        started: Arc<Notify>,
        aborted: Arc<AtomicBool>,
    },
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct GateState {
    behaviors: Mutex<VecDeque<Behavior>>,
    finished_turns: AtomicUsize,
}

struct GateBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    broker: Option<Arc<dyn PermissionBroker>>,
    state: Arc<GateState>,
}

#[async_trait]
impl SessionBackend for GateBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("gate-model".to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.broker = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let behavior = self
            .state
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .expect("behavior configured");
        match behavior {
            Behavior::ApprovalThenRelease { release } => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                let broker = self.broker.clone().expect("broker installed");
                let request = PermissionRequest::new(
                    "call-1".to_string(),
                    "write".to_string(),
                    json!({"path": "x"}),
                    PermissionMode::default(),
                    false,
                );
                let decision = broker.request_approval(&request).await;
                assert!(
                    matches!(decision, PermissionDecision::Deny { .. }),
                    "delete must cancel pending approval: {decision:?}"
                );
                release.notified().await;
                // Simulate the in-flight turn appending after resolution.
                self.store.append(
                    &self.session_id,
                    EntryKind::Message {
                        message: Message::assistant_text("late append"),
                    },
                )?;
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    });
                }
                self.state.finished_turns.fetch_add(1, Ordering::SeqCst);
                Ok(AgentEndReason::Completed)
            }
            Behavior::BlockForever { started, aborted } => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                let _guard = DropFlag(aborted);
                started.notify_one();
                std::future::pending::<Result<AgentEndReason, LoomError>>().await
            }
        }
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

struct GateEnv {
    _tmp: TempDir,
    store: Arc<dyn SessionStore>,
    state: Arc<GateState>,
    factory: BackendFactory,
    blobs: Arc<MemoryBlobStore>,
}

impl GateEnv {
    fn new(behaviors: Vec<Behavior>) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().join("sessions");
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let state = Arc::new(GateState {
            behaviors: Mutex::new(VecDeque::from(behaviors)),
            finished_turns: AtomicUsize::new(0),
        });
        let factory_state = state.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            let store = Arc::new(FileSessionStore::new(root.clone()));
            let session_id = match &request.session_id {
                Some(id) => {
                    store.load(id)?;
                    id.clone()
                }
                None => store.create()?.id,
            };
            Ok(Box::new(GateBackend {
                session_id,
                store,
                broker: None,
                state: factory_state.clone(),
            }))
        });
        Self {
            _tmp: tmp,
            store,
            state,
            factory,
            blobs: Arc::new(MemoryBlobStore::default()),
        }
    }

    fn spawn_with_config(
        &self,
        config: ServerConfig,
    ) -> (TestClient, tokio::task::JoinHandle<Result<(), LoomError>>) {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let factory = self.factory.clone();
        let handle =
            tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
        (TestClient::new(client_io), handle)
    }

    fn spawn(&self) -> (TestClient, tokio::task::JoinHandle<Result<(), LoomError>>) {
        self.spawn_with_config(ServerConfig::new(self.blobs.clone()))
    }
}

struct GatedBlobs {
    inner: Arc<MemoryBlobStore>,
    enabled: AtomicBool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl BlobStore for GatedBlobs {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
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
        if self.enabled.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.read(artifact, offset, limit).await
    }
}

#[tokio::test]
async fn delete_emits_interaction_resolved_and_awaits_turn_before_removing_store() {
    let release = Arc::new(Notify::new());
    let env = GateEnv::new(vec![Behavior::ApprovalThenRelease {
        release: release.clone(),
    }]);
    let (mut client, _handle) = env.spawn();
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "needs approval", "follow_up"),
        )
        .await;
    client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;

    let delete_id = client
        .request_id("session/delete", json!({"session_id": session_id}))
        .await;
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        client.events_until(|params| {
            matches!(params.event, SessionEvent::InteractionResolved { .. })
        }),
    )
    .await
    .expect("delete must emit interaction_resolved before suppressing events");
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::InteractionResolved { resolution, .. }
            if resolution == &loom_core::InteractionResolution::denied(Some("cancelled".into()))
    )));

    release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(3), client.wait_response(delete_id))
        .await
        .expect("delete must finish once the cancelled turn completes")
        .expect("delete response");
    assert_eq!(response["deleted"], true);
    assert_eq!(
        env.state.finished_turns.load(Ordering::SeqCst),
        1,
        "delete must await the active turn before deleting storage"
    );
    assert!(
        env.store.load(&session_id).is_err(),
        "session must be removed after the in-flight turn append"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        env.store.load(&session_id).is_err(),
        "late turn append must not recreate the deleted session"
    );
    assert!(env.store.list().expect("list").is_empty());
}

#[tokio::test]
async fn delete_bounds_blocking_turn_and_aborts_its_task() {
    let started = Arc::new(Notify::new());
    let aborted = Arc::new(AtomicBool::new(false));
    let env = GateEnv::new(vec![Behavior::BlockForever {
        started: started.clone(),
        aborted: aborted.clone(),
    }]);
    let (mut client, _handle) = env.spawn();
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "block", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        client.call("session/delete", json!({"session_id": session_id})),
    )
    .await
    .expect("delete must return within its bounded turn shutdown window");
    assert_eq!(response["deleted"], true);
    assert!(
        aborted.load(Ordering::SeqCst),
        "blocked turn task must be aborted before delete returns"
    );
    assert!(
        env.store.load(&session_id).is_err(),
        "session file must stay deleted after abort"
    );
    assert_eq!(env.state.finished_turns.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn delete_blocks_reload_until_storage_removal_finishes() {
    let release = Arc::new(Notify::new());
    let env = GateEnv::new(vec![Behavior::ApprovalThenRelease {
        release: release.clone(),
    }]);
    let (mut client, _handle) = env.spawn();
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "needs approval", "follow_up"),
        )
        .await;
    client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;

    let delete_id = client
        .request_id("session/delete", json!({"session_id": session_id}))
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        client.events_until(|params| {
            matches!(params.event, SessionEvent::InteractionResolved { .. })
        }),
    )
    .await
    .expect("delete resolved pending interaction");

    // Delete is still awaiting the in-flight turn; a reload must not create a
    // ghost runtime from the not-yet-deleted store.
    let load = client
        .call_err("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["code"], -32002, "{load}");

    release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(3), client.wait_response(delete_id))
        .await
        .expect("delete response")
        .expect("delete succeeds");
    assert_eq!(response["deleted"], true);
    let load = client
        .call_err("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["code"], -32002, "{load}");
    assert!(env.store.load(&session_id).is_err());
}

#[tokio::test]
async fn delete_rejects_prompt_that_was_reading_an_attachment() {
    let env = GateEnv::new(vec![]);
    let gated = Arc::new(GatedBlobs {
        inner: env.blobs.clone(),
        enabled: AtomicBool::new(false),
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let (mut client, _handle) = env.spawn_with_config(
        ServerConfig::new(gated.clone())
            .with_attachment_processor(Arc::new(loom_app_server::PassthroughAttachmentProcessor)),
    );
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let committed = upload(
        &mut client,
        &session_id,
        "upload-1",
        "a.txt",
        "text/plain",
        b"hi",
    )
    .await;
    let mut attachment = committed["ref"].as_object().expect("ref").clone();
    attachment.insert("type".to_string(), json!("attachment"));
    gated.enabled.store(true, Ordering::SeqCst);

    let prompt_id = client
        .request_id(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [attachment],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), gated.entered.notified())
        .await
        .expect("prompt read attachment blob");

    let deleted = client
        .call("session/delete", json!({"session_id": session_id}))
        .await;
    assert_eq!(deleted["deleted"], true);
    gated.release.notify_one();
    let prompt_result = client.wait_response(prompt_id).await;
    let error = prompt_result.expect_err("prompt on deleted session must fail");
    assert_eq!(error["code"], -32002, "{error}");
}

#[tokio::test]
async fn shutdown_aborts_in_flight_turn_tasks_before_serving_returns() {
    let started = Arc::new(Notify::new());
    let aborted = Arc::new(AtomicBool::new(false));
    let env = GateEnv::new(vec![Behavior::BlockForever {
        started: started.clone(),
        aborted: aborted.clone(),
    }]);
    let (mut client, handle) = env.spawn();
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "block", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");

    drop(client);
    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("serve must finish after bounded turn shutdown")
        .expect("serve task join");
    assert!(outcome.is_ok(), "serve failed: {outcome:?}");
    assert!(
        aborted.load(Ordering::SeqCst),
        "in-flight turn task must be aborted before serve returns"
    );
}
