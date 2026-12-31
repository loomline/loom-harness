//! Server-level session ownership integration tests:
//! 1. Single live owner across 2 concurrent connections + fan-out + unsubscribe
//! 2. Pure cold `session/read` (no live owner, no writer lease)
//! 3. `client_request_id` idempotency and `expected_revision` optimistic conflict
//! 4. Authoritative `interaction/resolve` routing & correlation verification
//! 5. Extension-independent wake listener delivery
//! 6. Enriched `Snapshot` metadata & `model/list` capabilities/pricing

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, ServerConfig, SessionBackend,
    SessionOwnershipRegistry, SteerSink, WakeInput, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PendingInteraction,
    PermissionBroker,
};
use loom_protocol::error_codes;
use loom_protocol::results::{ModelCapabilitiesSummary, ModelPricingSummary, ModelSummary};
use loom_protocol::{SessionEvent, SessionEventParams};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;

use crate::common::client::TestClient;
use crate::common::store::MemoryBlobStore;

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct OwnershipBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    turn_count: Arc<AtomicUsize>,
    active_work: (usize, usize),
    wake_notifier: Option<Arc<dyn Fn() + Send + Sync>>,
    wake_inputs: Arc<std::sync::Mutex<Vec<WakeInput>>>,
    models: Vec<ModelSummary>,
    woke_ran: Arc<AtomicBool>,
}

#[async_trait]
impl SessionBackend for OwnershipBackend {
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
    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.wake_notifier = Some(notifier);
    }
    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        std::mem::take(&mut *self.wake_inputs.lock().unwrap())
    }
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }
    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }
    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }
    fn active_work(&self) -> (usize, usize) {
        self.active_work
    }
    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.turn_count.fetch_add(1, Ordering::SeqCst);
        let _ = self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        );
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        on_event(&AgentEvent::TurnEnd { turn: 0 });
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }
    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.woke_ran.store(true, Ordering::SeqCst);
        self.run_turn(input, cancel, on_event).await
    }
    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for OwnershipBackend {
    fn models(&self) -> Vec<ModelSummary> {
        self.models.clone()
    }
}

type WakeSlot = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

struct TestHarness {
    _tmp: TempDir,
    store: Arc<FileSessionStore>,
    blobs: Arc<MemoryBlobStore>,
    ownership: Arc<SessionOwnershipRegistry>,
    factory_calls: Arc<AtomicUsize>,
    turn_count: Arc<AtomicUsize>,
    woke_ran: Arc<AtomicBool>,
    wake_inputs: Arc<std::sync::Mutex<Vec<WakeInput>>>,
    wake_trigger: WakeSlot,
}

async fn wait_agent_end(client: &mut TestClient) -> SessionEventParams {
    loop {
        let params = client.next_event().await;
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            return params;
        }
    }
}

impl TestHarness {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(FileSessionStore::new(tmp.path().join("sessions")));
        Self {
            _tmp: tmp,
            store,
            blobs: Arc::new(MemoryBlobStore::default()),
            ownership: Arc::new(SessionOwnershipRegistry::new()),
            factory_calls: Arc::new(AtomicUsize::new(0)),
            turn_count: Arc::new(AtomicUsize::new(0)),
            woke_ran: Arc::new(AtomicBool::new(false)),
            wake_inputs: Arc::new(std::sync::Mutex::new(Vec::new())),
            wake_trigger: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn server_config(&self, extensions: bool) -> ServerConfig {
        let caps = BackendCapabilities {
            extensions,
            ..Default::default()
        };
        ServerConfig::new(self.blobs.clone())
            .with_store(self.store.clone())
            .with_ownership(self.ownership.clone())
            .with_capabilities(caps)
    }

    fn factory(&self, active_work: (usize, usize)) -> BackendFactory {
        let store = self.store.clone();
        let factory_calls = self.factory_calls.clone();
        let turn_count = self.turn_count.clone();
        let woke_ran = self.woke_ran.clone();
        let wake_inputs = self.wake_inputs.clone();
        let wake_trigger = self.wake_trigger.clone();
        let models = vec![ModelSummary {
            id: "test-model".to_string(),
            provider: "test-provider".to_string(),
            api: Some("openai-chat".to_string()),
            context_window: 128_000,
            max_output_tokens: 4_096,
            capabilities: Some(ModelCapabilitiesSummary {
                input_modalities: vec!["text".to_string(), "image".to_string()],
                output_modalities: vec!["text".to_string()],
                tool_call: true,
                reasoning: true,
                reasoning_levels: vec!["low".to_string(), "medium".to_string(), "high".to_string()],
                prompt_caching: true,
                structured_output: Some("native".to_string()),
            }),
            pricing: Some(ModelPricingSummary {
                input_per_million: Some(3.0),
                output_per_million: Some(15.0),
                cache_read_per_million: Some(0.3),
                cache_write_per_million: Some(3.75),
            }),
            base_url_override: None,
            context_window_overridden: None,
        }];
        Arc::new(move |request: BackendRequest| {
            factory_calls.fetch_add(1, Ordering::SeqCst);
            let session_id = match request.session_id {
                Some(id) => {
                    store.load(&id)?;
                    id
                }
                None => store.create()?.id,
            };
            let trigger_slot = wake_trigger.clone();
            Ok(Box::new(NotifierCaptureBackend {
                inner: OwnershipBackend {
                    session_id,
                    store: store.clone(),
                    turn_count: turn_count.clone(),
                    active_work,
                    wake_notifier: None,
                    wake_inputs: wake_inputs.clone(),
                    models: models.clone(),
                    woke_ran: woke_ran.clone(),
                },
                trigger_slot,
            }))
        })
    }

    async fn connect(
        &self,
        extensions: bool,
        active_work: (usize, usize),
    ) -> (TestClient, tokio::task::JoinHandle<()>) {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let config = self.server_config(extensions);
        let factory = self.factory(active_work);
        let handle = tokio::spawn(async move {
            let _ = serve(sr, sw, config, factory).await;
        });
        let mut client = TestClient::new(client_io);
        client.initialize().await;
        (client, handle)
    }
}

struct NotifierCaptureBackend {
    inner: OwnershipBackend,
    trigger_slot: WakeSlot,
}

#[async_trait]
impl SessionBackend for NotifierCaptureBackend {
    fn session_id(&self) -> String {
        self.inner.session_id()
    }
    fn model(&self) -> Option<String> {
        self.inner.model()
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.inner.store()
    }
    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.inner.set_permission_broker(broker);
    }
    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        *self.trigger_slot.lock().unwrap() = Some(notifier.clone());
        self.inner.set_wake_notifier(notifier);
    }
    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.inner.take_wake_inputs()
    }
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        self.inner.steering_handle()
    }
    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }
    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }
    fn active_work(&self) -> (usize, usize) {
        self.inner.active_work()
    }
    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.inner.run_turn(input, cancel, on_event).await
    }
    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.inner.run_wake_turn(input, cancel, on_event).await
    }
    async fn compact(&mut self, cancel: CancellationToken) -> Result<bool, LoomError> {
        self.inner.compact(cancel).await
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for NotifierCaptureBackend {
    fn models(&self) -> Vec<ModelSummary> {
        self.inner.models.clone()
    }
}

#[tokio::test]
async fn single_owner_fanout_and_unsubscribe_keeps_owner_alive() {
    let harness = TestHarness::new();
    let (mut c1, h1) = harness.connect(true, (0, 0)).await;
    let (mut c2, h2) = harness.connect(true, (0, 0)).await;

    let session_id = c1.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(harness.factory_calls.load(Ordering::SeqCst), 1);

    // Second client attaches to the same live owner (no duplicate backend).
    let sub = c2
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(sub["snapshot"]["session_id"], session_id);
    assert_eq!(harness.factory_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.ownership.subscriber_count(&session_id), 2);

    // Prompt triggers events delivered to BOTH clients with execution correlation.
    c1.call(
        "session/prompt",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "hello"}],
            "streaming_behavior": "follow_up"
        }),
    )
    .await;
    let end1 = wait_agent_end(&mut c1).await;
    let end2 = wait_agent_end(&mut c2).await;
    assert!(end1.execution.is_some());
    assert!(end1.frame.is_some());
    assert_eq!(end1.execution, end2.execution);

    // Unsubscribing client 1 detaches only client 1; owner stays alive for client 2.
    let unsub = c1
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(unsub["unsubscribed"], true);
    assert_eq!(harness.ownership.subscriber_count(&session_id), 1);
    assert!(harness.ownership.get(&session_id).await.is_some());

    drop(c1);
    let _ = h1.await;
    // Client 2 can still run turns on the surviving owner.
    c2.call(
        "session/prompt",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "still alive"}],
            "streaming_behavior": "follow_up"
        }),
    )
    .await;
    let _ = wait_agent_end(&mut c2).await;
    drop(c2);
    let _ = h2.await;
    assert!(harness.ownership.get(&session_id).await.is_none());
}

#[tokio::test]
async fn session_read_is_pure_cold_read_with_no_owner_or_lease() {
    let harness = TestHarness::new();
    let session_id = harness.store.create().unwrap().id;
    harness
        .store
        .append(
            &session_id,
            EntryKind::Message {
                message: loom_core::Message::user("persisted"),
            },
        )
        .unwrap();
    let (mut client, handle) = harness.connect(true, (0, 0)).await;
    let result = client
        .call("session/read", json!({"session_id": session_id}))
        .await;
    assert_eq!(result["snapshot"]["session_id"], session_id);
    assert_eq!(result["snapshot"]["branch_id"], "main");
    assert!(result["snapshot"]["commit_seq"].as_u64().unwrap() >= 1);
    assert_eq!(harness.factory_calls.load(Ordering::SeqCst), 0);
    assert!(harness.ownership.get(&session_id).await.is_none());
    assert!(harness.store.current_writer_epoch(&session_id).unwrap() == 0);
    drop(client);
    let _ = handle.await;
}

#[tokio::test]
async fn idempotency_and_expected_revision_conflict() {
    let harness = TestHarness::new();
    let (mut client, handle) = harness.connect(true, (0, 0)).await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let first = client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "once"}],
                "streaming_behavior": "follow_up",
                "client_request_id": "req-1"
            }),
        )
        .await;
    let second = client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "once"}],
                "streaming_behavior": "follow_up",
                "client_request_id": "req-1"
            }),
        )
        .await;
    assert_eq!(first["turn_id"], second["turn_id"]);
    let _ = wait_agent_end(&mut client).await;
    assert_eq!(harness.turn_count.load(Ordering::SeqCst), 1);

    let err = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "stale"}],
                "streaming_behavior": "follow_up",
                "expected_revision": 999
            }),
        )
        .await;
    assert_eq!(err["code"], error_codes::CONFLICT);
    assert_eq!(err["data"]["details"]["code"], "stale_revision");
    drop(client);
    let _ = handle.await;
}

#[tokio::test]
async fn authoritative_interaction_resolve_rejects_wrong_session_and_digest() {
    let harness = TestHarness::new();
    let (mut client, handle) = harness.connect(true, (0, 0)).await;
    let s1 = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let s2 = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    harness
        .store
        .append(
            &s2,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    "int-42",
                    "call-42",
                    "write",
                    json!({"path": "a.txt"}),
                    None,
                )
                .with_session_id(&s2)
                .with_execution_correlation(Some("inv-42".into()), Some("op-42".into()), Some(1))
                .with_argument_digest("sha256:abc"),
            },
        )
        .unwrap();
    let wrong = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": s1,
                "interaction_id": "int-42",
                "invocation_id": "inv-42",
                "operation_id": "op-42",
                "attempt": 1,
                "argument_digest": "sha256:abc",
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(wrong["status"], "unknown");
    let bad = client
        .call_err(
            "interaction/resolve",
            json!({
                "session_id": s2,
                "interaction_id": "int-42",
                "invocation_id": "inv-42",
                "operation_id": "op-42",
                "attempt": 1,
                "argument_digest": "sha256:wrong",
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(bad["code"], error_codes::INVALID_PARAMS);
    let ok = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": s2,
                "interaction_id": "int-42",
                "invocation_id": "inv-42",
                "operation_id": "op-42",
                "attempt": 1,
                "argument_digest": "sha256:abc",
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(ok["status"], "resolved");
    drop(client);
    let _ = handle.await;
}

#[tokio::test]
async fn wake_listener_runs_when_extensions_disabled() {
    let harness = TestHarness::new();
    let (mut client, handle) = harness.connect(false, (0, 0)).await;
    let _session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    harness
        .wake_inputs
        .lock()
        .unwrap()
        .push(WakeInput::new(AgentInput::text("background task finished")));
    let trigger = harness
        .wake_trigger
        .lock()
        .unwrap()
        .clone()
        .expect("wake notifier installed even with extensions disabled");
    trigger();
    let _ = wait_agent_end(&mut client).await;
    assert!(harness.woke_ran.load(Ordering::SeqCst));
    drop(client);
    let _ = handle.await;
}

#[tokio::test]
async fn snapshot_metadata_and_model_list_capabilities_and_pricing() {
    let harness = TestHarness::new();
    let (mut client, handle) = harness.connect(true, (2, 1)).await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snap = &load["snapshot"];
    assert_eq!(snap["branch_id"], "main");
    assert!(snap["commit_seq"].is_u64());
    assert!(snap["writer_epoch"].is_u64());
    assert_eq!(snap["active_work"]["background_tasks"], 2);
    assert_eq!(snap["active_work"]["subagents"], 1);

    let models = client
        .call("model/list", json!({"session_id": session_id}))
        .await;
    let model = &models["models"][0];
    assert_eq!(model["api"], "openai-chat");
    assert_eq!(model["capabilities"]["prompt_caching"], true);
    assert_eq!(model["capabilities"]["structured_output"], "native");
    assert_eq!(model["pricing"]["input_per_million"], 3.0);
    drop(client);
    let _ = handle.await;
}
