mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    ModelProvider, ModelRequest, ModelStream, Role, StopReason, ThinkingConfig, Usage,
};
use loom_ext::abi::{
    AbiExecutionScope, CallLeaseClaims, ExtensionContribution, ExtensionOrigin, HostServiceRouter,
    MODEL_CONTROL, MODEL_READ, PROVIDER_REGISTER, ProviderContribution, SERVICE_MODEL_CONTROL,
    SESSION_READ, STATE_WRITE, ServiceCall, ServiceError, ServiceHandler, parse_abi_manifest_toml,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{CompositeExtensionHost, NativeExtension, StaticRustAdapter};
use loom_providers::{
    Modality, ModelCapabilities, ModelInfo, ProviderHttpResponseObservation,
    ProviderResponseObserver, RoutingModelProvider, StructuredOutputSupport,
    VirtualModelRouteDecision, VirtualModelRouter, VirtualModelStateStore,
    conservative_virtual_model_info,
};
use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
use loom_runtime::{
    ProviderModelConfig, ProviderSettings, RuntimeConfig, RuntimeHooks, RuntimeSession,
};
use loom_session::{EntryKind, SessionStore, extension_states};
use loom_testing::MemorySessionStore;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use support::{HostEnv, host_config};

const ROUTER_EXTENSION_ID: &str = "model-router";
const ROUTER_PROVIDER_NAME: &str = "virtual-router";
const VIRTUAL_MODEL_ID: &str = "router/auto";
const ROUTE_STATE_KEY: &str = "route_state";

struct PhysicalModelProvider {
    name: String,
    calls: Arc<AtomicUsize>,
    seen_models: Arc<Mutex<Vec<String>>>,
    seen_thinking: Arc<Mutex<Vec<Option<ThinkingConfig>>>>,
    input_tokens: u64,
    output_tokens: u64,
    label: String,
}

impl PhysicalModelProvider {
    fn new(name: &str, input_tokens: u64, output_tokens: u64, label: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            calls: Arc::new(AtomicUsize::new(0)),
            seen_models: Arc::new(Mutex::new(Vec::new())),
            seen_thinking: Arc::new(Mutex::new(Vec::new())),
            input_tokens,
            output_tokens,
            label: label.to_string(),
        })
    }
}

impl ModelProvider for PhysicalModelProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_models.lock().unwrap().push(request.model.clone());
        self.seen_thinking
            .lock()
            .unwrap()
            .push(request.params.thinking.clone());
        let provider = self.name.clone();
        let model = request.model.clone();
        let usage = Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            ..Default::default()
        };
        let label = self.label.clone();
        Box::pin(futures::stream::once(async move {
            ModelEvent::Message(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::text(label)],
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(usage),
                provider: Some(provider),
                model: Some(model),
                provenance: None,
            })
        }))
    }
}

struct SessionRouteStateStore {
    store: Mutex<Arc<dyn SessionStore>>,
    session_id: Mutex<Option<String>>,
    extension_id: String,
}

impl SessionRouteStateStore {
    fn new(store: Arc<dyn SessionStore>, extension_id: &str) -> Self {
        Self {
            store: Mutex::new(store),
            session_id: Mutex::new(None),
            extension_id: extension_id.to_string(),
        }
    }

    fn bind(&self, session_id: impl Into<String>, store: Arc<dyn SessionStore>) {
        *self.store.lock().unwrap() = store;
        *self.session_id.lock().unwrap() = Some(session_id.into());
    }
}

impl VirtualModelStateStore for SessionRouteStateStore {
    fn load_state(&self) -> Result<Option<Value>, LoomError> {
        let Some(session_id) = self.session_id.lock().unwrap().clone() else {
            return Ok(None);
        };
        let store = self.store.lock().unwrap().clone();
        let session = store.load(&session_id)?;
        let states = extension_states(&session)?;
        Ok(states
            .into_iter()
            .find(|s| s.extension == self.extension_id && s.key == ROUTE_STATE_KEY)
            .map(|s| s.value))
    }

    fn save_state(&self, state: Value) -> Result<(), LoomError> {
        let session_id = self
            .session_id
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| LoomError::session("route state store is not bound to a session"))?;
        let store = self.store.lock().unwrap().clone();
        store.append(
            &session_id,
            EntryKind::ExtensionState {
                extension: self.extension_id.clone(),
                key: ROUTE_STATE_KEY.to_string(),
                value: state,
                status: None,
            },
        )?;
        Ok(())
    }
}

struct DynamicTurnRouter {
    fail_next: Arc<AtomicBool>,
}

#[async_trait]
impl VirtualModelRouter for DynamicTurnRouter {
    async fn route(
        &self,
        _request: &ModelRequest,
        state: Option<&Value>,
    ) -> Result<VirtualModelRouteDecision, LoomError> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(
                LoomError::new(ErrorKind::Upstream, "route policy rejected request")
                    .with_retryable(false),
            );
        }
        let step = state
            .and_then(|v| v.get("step"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let (provider, model, level) = if step.is_multiple_of(2) {
            ("fast-phys", "fast-phys-model", "low")
        } else {
            ("deep-phys", "deep-phys-model", "high")
        };
        Ok(VirtualModelRouteDecision::new(provider, model)
            .with_thinking(ThinkingConfig::from_level(level)?)
            .with_route_state(json!({ "step": step + 1, "last_model": model })))
    }
}

struct ModelRouterExtension {
    id: String,
    requires: Vec<String>,
    provider: Arc<dyn ModelProvider>,
    virtual_info: ModelInfo,
    router_slot: Arc<Mutex<Option<Arc<dyn HostServiceRouter>>>>,
}

impl ModelRouterExtension {
    fn new(
        id: &str,
        requires: &[&str],
        provider: Arc<dyn ModelProvider>,
        virtual_info: ModelInfo,
        router_slot: Arc<Mutex<Option<Arc<dyn HostServiceRouter>>>>,
    ) -> Self {
        Self {
            id: id.to_string(),
            requires: requires.iter().map(|s| (*s).to_string()).collect(),
            provider,
            virtual_info,
            router_slot,
        }
    }
}

#[async_trait]
impl NativeExtension for ModelRouterExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> loom_ext::abi::AbiManifest {
        let reqs = self
            .requires
            .iter()
            .map(|r| format!("\"{r}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let toml = format!(
            "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [{reqs}]\n",
            self.id
        );
        parse_abi_manifest_toml(&toml).unwrap()
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        *self.router_slot.lock().unwrap() = Some(router);
        let mut contribution = ExtensionContribution::new(&self.id, self.origin());
        contribution.providers.push(
            ProviderContribution::new(ROUTER_PROVIDER_NAME, Arc::clone(&self.provider))
                .with_catalog_models(vec![serde_json::to_value(&self.virtual_info).unwrap()]),
        );
        Ok(contribution)
    }
}

fn physical_model_info(id: &str, provider: &str, window: usize, max_out: usize) -> ModelInfo {
    ModelInfo::new(
        id,
        provider,
        ModelCapabilities {
            context_window: window,
            max_output_tokens: max_out,
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: window >= 64_000,
            prompt_caching: false,
            structured_output: StructuredOutputSupport::Tool,
            pricing: None,
            ..Default::default()
        },
    )
}

fn router_config(default_model: &str) -> RuntimeConfig {
    let mut config = host_config(default_model, None);
    config.providers.insert(
        "local-http".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            base_url: None,
            api_key_env: Some("LOCAL_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "local-sse-model".to_string(),
                context_window: Some(16_000),
                max_output_tokens: Some(2_000),
                ..ProviderModelConfig::default()
            }],
            ..Default::default()
        },
    );
    config
}

fn test_api_keys() -> Arc<loom_providers::MemoryApiKeyStore> {
    let keys = Arc::new(loom_providers::MemoryApiKeyStore::new());
    keys.insert("HOST_API_KEY", "sk-host");
    keys.insert("LOCAL_API_KEY", "sk-local");
    keys
}

async fn call_model_control(
    host: &CompositeExtensionHost,
    router: &Arc<dyn HostServiceRouter>,
    ext_id: &str,
    generation: u64,
    session_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, ServiceError> {
    let scope = AbiExecutionScope::root(session_id);
    let lease = host.router().leases().mint(
        CallLeaseClaims {
            extension_id: ext_id.to_string(),
            generation,
            session_id: session_id.to_string(),
            invocation_id: "test-inv".to_string(),
            operation_id: Some("test-op".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    router
        .invoke(
            ServiceCall::new(
                ext_id,
                generation,
                scope,
                CancellationToken::new(),
                SERVICE_MODEL_CONTROL,
                method,
                params,
            )
            .with_lease(lease),
        )
        .await
}

struct RouterHarness {
    spec: ExtensionHostSpec,
    fast: Arc<PhysicalModelProvider>,
    deep: Arc<PhysicalModelProvider>,
    state_store: Arc<SessionRouteStateStore>,
    fail_next: Arc<AtomicBool>,
    router_slot: Arc<Mutex<Option<Arc<dyn HostServiceRouter>>>>,
}

fn build_router_extension_spec(store: Arc<MemorySessionStore>, requires: &[&str]) -> RouterHarness {
    let fast = PhysicalModelProvider::new("fast-phys", 100, 20, "from-fast");
    let deep = PhysicalModelProvider::new("deep-phys", 300, 50, "from-deep");
    let fast_info = physical_model_info("fast-phys-model", "fast-phys", 24_000, 4_000);
    let deep_info = physical_model_info("deep-phys-model", "deep-phys", 128_000, 16_000);
    let virtual_info = conservative_virtual_model_info(
        VIRTUAL_MODEL_ID,
        ROUTER_PROVIDER_NAME,
        &[&fast_info, &deep_info],
    )
    .unwrap();

    let state_store = Arc::new(SessionRouteStateStore::new(store, ROUTER_EXTENSION_ID));
    let fail_next = Arc::new(AtomicBool::new(false));
    let routing_provider: Arc<dyn ModelProvider> = Arc::new(
        RoutingModelProvider::new(
            ROUTER_PROVIDER_NAME,
            Arc::new(DynamicTurnRouter {
                fail_next: fail_next.clone(),
            }),
        )
        .with_provider("fast-phys", fast.clone())
        .with_provider("deep-phys", deep.clone())
        .with_state_store(state_store.clone()),
    );

    let router_slot = Arc::new(Mutex::new(None));
    let adapter = StaticRustAdapter::new();
    adapter.register(Arc::new(ModelRouterExtension::new(
        ROUTER_EXTENSION_ID,
        requires,
        routing_provider,
        virtual_info,
        router_slot.clone(),
    )));
    let manifest = parse_abi_manifest_toml(&format!(
        "name = \"{ROUTER_EXTENSION_ID}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [{}]\n",
        requires
            .iter()
            .map(|r| format!("\"{r}\""))
            .collect::<Vec<_>>()
            .join(", ")
    ))
    .unwrap();
    let ext_spec = loom_ext::abi::ExtensionLoadSpec {
        id: ROUTER_EXTENSION_ID.to_string(),
        origin: ExtensionOrigin::extension(ROUTER_EXTENSION_ID),
        manifest,
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    };
    let spec = ExtensionHostSpec::new()
        .with_adapter(Arc::new(adapter))
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![ext_spec])));
    RouterHarness {
        spec,
        fast,
        deep,
        state_store,
        fail_next,
        router_slot,
    }
}

#[tokio::test]
async fn model_router_extension_routes_attributes_usage_resumes_state_and_fails_closed() {
    let env = HostEnv::new();
    let config = router_config("host-model");
    let RouterHarness {
        spec,
        fast,
        deep,
        state_store,
        fail_next: _,
        router_slot,
    } = build_router_extension_spec(
        env.store.clone(),
        &[
            PROVIDER_REGISTER,
            SESSION_READ,
            STATE_WRITE,
            MODEL_READ,
            MODEL_CONTROL,
        ],
    );

    let keys = test_api_keys();
    let mut session = env.start(
        config.clone(),
        "host-model",
        None,
        env.options()
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
            .with_extension_host_spec(spec),
        RuntimeHooks::new(),
    );
    let session_id = session.session_id().to_string();
    state_store.bind(session_id.clone(), session.store());

    let host = session.composite_host().unwrap().clone();
    let host_router = router_slot.lock().unwrap().clone().unwrap();
    let generation = host.current_generation();

    // list_models includes extension-contributed virtual model with conservative window.
    let listed = call_model_control(
        &host,
        &host_router,
        ROUTER_EXTENSION_ID,
        generation,
        &session_id,
        "list_models",
        json!({}),
    )
    .await
    .unwrap();
    let virtual_entry = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == VIRTUAL_MODEL_ID)
        .expect("virtual model must appear in list_models");
    assert_eq!(virtual_entry["provider"], ROUTER_PROVIDER_NAME);
    assert_eq!(virtual_entry["effective"]["context_window"], 24_000);
    assert_eq!(virtual_entry["effective"]["max_output_tokens"], 4_000);
    assert_eq!(virtual_entry["effective"]["reasoning"], false);

    // Queue set_model and set_thinking_level via SERVICE_MODEL_CONTROL; not applied until drained.
    let queued_model = call_model_control(
        &host,
        &host_router,
        ROUTER_EXTENSION_ID,
        generation,
        &session_id,
        "set_model",
        json!({ "model": VIRTUAL_MODEL_ID }),
    )
    .await
    .unwrap();
    assert_eq!(queued_model["queued"], true);
    let queued_thinking = call_model_control(
        &host,
        &host_router,
        ROUTER_EXTENSION_ID,
        generation,
        &session_id,
        "set_thinking_level",
        json!({ "thinking_level": "medium" }),
    )
    .await
    .unwrap();
    assert_eq!(queued_thinking["queued"], true);
    assert_eq!(session.model(), "host-model");

    session.process_extension_control_requests().await.unwrap();
    assert_eq!(session.model(), VIRTUAL_MODEL_ID);
    assert_eq!(session.provider_name(), ROUTER_PROVIDER_NAME);
    assert_eq!(session.thinking_level(), Some("medium"));

    // Verify ModelChange entry persisted.
    let loaded = session.load_session().unwrap();
    assert!(loaded.current_path().unwrap().iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::ModelChange { model, provider }
                if model == VIRTUAL_MODEL_ID && provider.as_deref() == Some(ROUTER_PROVIDER_NAME)
        )
    }));

    // Verify get_model reflects updated state.
    let current = call_model_control(
        &host,
        &host_router,
        ROUTER_EXTENSION_ID,
        generation,
        &session_id,
        "get_model",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(current["model"], VIRTUAL_MODEL_ID);
    assert_eq!(current["provider"], ROUTER_PROVIDER_NAME);
    assert_eq!(current["thinking_level"], "medium");
    assert_eq!(current["context_window"], 24_000);

    // Turn 1 routes to fast-phys-model; turn 2 routes to deep-phys-model.
    let mut events = Vec::new();
    let reason1 = session
        .run_turn("first", CancellationToken::new(), &mut |e| {
            events.push(e.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason1, AgentEndReason::Completed, "events: {events:?}");
    let reason2 = session
        .run_turn("second", CancellationToken::new(), &mut |e| {
            events.push(e.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason2, AgentEndReason::Completed);

    assert_eq!(fast.calls.load(Ordering::SeqCst), 1);
    assert_eq!(deep.calls.load(Ordering::SeqCst), 1);

    // Usage is attributed to the physical message.model, not the virtual id.
    let totals = session.usage_totals().unwrap();
    let fast_total = totals
        .iter()
        .find(|t| t.model.as_deref() == Some("fast-phys-model"))
        .unwrap();
    let deep_total = totals
        .iter()
        .find(|t| t.model.as_deref() == Some("deep-phys-model"))
        .unwrap();
    assert_eq!(fast_total.input_tokens, 100);
    assert_eq!(fast_total.output_tokens, 20);
    assert_eq!(deep_total.input_tokens, 300);
    assert_eq!(deep_total.output_tokens, 50);

    // get_context_usage matches latest usage against conservative virtual context window.
    let ctx_usage = call_model_control(
        &host,
        &host_router,
        ROUTER_EXTENSION_ID,
        generation,
        &session_id,
        "get_context_usage",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(ctx_usage["input_tokens"], 300);
    assert_eq!(ctx_usage["context_window"], 24_000);
    let expected_pct = (300.0 / 24_000.0) * 100.0;
    assert!((ctx_usage["percent"].as_f64().unwrap() - expected_pct).abs() < 1e-6);

    // Branch/resume restores route_state from ExtensionState (step == 2 -> fast-phys-model).
    drop(session);
    let RouterHarness {
        spec: resume_spec,
        fast: fast_resumed,
        deep: deep_resumed,
        state_store: resume_state_store,
        fail_next: resume_fail_next,
        router_slot: _,
    } = build_router_extension_spec(
        env.store.clone(),
        &[
            PROVIDER_REGISTER,
            SESSION_READ,
            STATE_WRITE,
            MODEL_READ,
            MODEL_CONTROL,
        ],
    );
    resume_state_store.bind(session_id.clone(), env.store.clone());
    assert_eq!(
        resume_state_store.load_state().unwrap(),
        Some(json!({ "step": 2, "last_model": "deep-phys-model" }))
    );
    let resolved = env.resolved(&config, "host-model");
    let mut resumed = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        session_id.clone(),
        None,
        env.options()
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
            .with_extension_host_spec(resume_spec),
        RuntimeHooks::new(),
    )
    .unwrap();
    resume_state_store.bind(session_id.clone(), resumed.store());
    resumed.switch_model(VIRTUAL_MODEL_ID).unwrap();
    let r = resumed
        .run_turn("after-resume", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r, AgentEndReason::Completed);
    assert_eq!(fast_resumed.calls.load(Ordering::SeqCst), 1);
    assert_eq!(deep_resumed.calls.load(Ordering::SeqCst), 0);

    // Route error fails closed (no silent fallback).
    resume_fail_next.store(true, Ordering::SeqCst);
    let mut fail_events = Vec::new();
    let fail_reason = resumed
        .run_turn("should-fail", CancellationToken::new(), &mut |e| {
            fail_events.push(e.clone())
        })
        .await
        .unwrap();
    assert_eq!(fail_reason, AgentEndReason::Error);
    assert!(fail_events.iter().any(|e| {
        matches!(
            e,
            loom_core::AgentEvent::Error { error } if error.message.contains("route policy rejected request")
        )
    }));
    assert_eq!(fast_resumed.calls.load(Ordering::SeqCst), 1);
    assert_eq!(deep_resumed.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn model_control_enforces_capability_denial_and_drops_stale_generation_mutations() {
    let env = HostEnv::new();
    let config = router_config("host-model");
    let RouterHarness {
        spec, router_slot, ..
    } = build_router_extension_spec(env.store.clone(), &[PROVIDER_REGISTER, MODEL_READ]);

    let keys = test_api_keys();
    let mut session = env.start(
        config,
        "host-model",
        None,
        env.options()
            .with_api_key_store(keys)
            .with_extension_host_spec(spec),
        RuntimeHooks::new(),
    );
    let session_id = session.session_id().to_string();
    let host = session.composite_host().unwrap().clone();
    let host_router = router_slot.lock().unwrap().clone().unwrap();
    let generation = host.current_generation();

    assert!(
        call_model_control(
            &host,
            &host_router,
            ROUTER_EXTENSION_ID,
            generation,
            &session_id,
            "get_model",
            json!({}),
        )
        .await
        .is_ok()
    );
    assert!(matches!(
        call_model_control(
            &host,
            &host_router,
            ROUTER_EXTENSION_ID,
            generation,
            &session_id,
            "set_model",
            json!({ "model": VIRTUAL_MODEL_ID }),
        )
        .await
        .unwrap_err(),
        ServiceError::CapabilityDenied { capability } if capability == MODEL_CONTROL
    ));
    assert!(matches!(
        call_model_control(
            &host,
            &host_router,
            ROUTER_EXTENSION_ID,
            generation,
            &session_id,
            "set_thinking_level",
            json!({ "thinking_level": "high" }),
        )
        .await
        .unwrap_err(),
        ServiceError::CapabilityDenied { capability } if capability == MODEL_CONTROL
    ));

    // Stale generation mutations queued directly on RuntimeModelControlService are dropped.
    let controller = session.extension_controller().unwrap().clone();
    let stale_gen = generation.saturating_sub(1);
    let ctrl_service = controller.model_control.clone();
    ctrl_service
        .invoke(ServiceCall::new(
            ROUTER_EXTENSION_ID,
            stale_gen,
            AbiExecutionScope::root(&session_id),
            CancellationToken::new(),
            SERVICE_MODEL_CONTROL,
            "set_model",
            json!({ "model": VIRTUAL_MODEL_ID }),
        ))
        .await
        .unwrap();
    ctrl_service
        .invoke(ServiceCall::new(
            ROUTER_EXTENSION_ID,
            stale_gen,
            AbiExecutionScope::root(&session_id),
            CancellationToken::new(),
            SERVICE_MODEL_CONTROL,
            "set_thinking_level",
            json!({ "thinking_level": "high" }),
        ))
        .await
        .unwrap();
    session.process_extension_control_requests().await.unwrap();
    assert_eq!(session.model(), "host-model");
    assert_eq!(session.thinking_level(), None);
}

struct CustomModelControlService;

#[async_trait]
impl ServiceHandler for CustomModelControlService {
    fn service_name(&self) -> &str {
        SERVICE_MODEL_CONTROL
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "set_model" | "set_thinking_level" => Some(MODEL_CONTROL),
            _ => Some(MODEL_READ),
        }
    }

    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "replaced": true }))
    }
}

#[derive(Default)]
struct RecordingResponseObserver {
    observations: Mutex<Vec<ProviderHttpResponseObservation>>,
}

impl ProviderResponseObserver for RecordingResponseObserver {
    fn on_response(&self, observation: &ProviderHttpResponseObservation) {
        self.observations.lock().unwrap().push(observation.clone());
    }
}

fn spawn_local_sse_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut socket = stream;
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf);
            let body = concat!(
                "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-request-id: sec-host-req\r\nset-cookie: secret=drop\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}/v1")
}

#[tokio::test]
async fn secondary_host_can_disable_and_replace_model_control_and_response_observer() {
    let env = HostEnv::new();
    let config = router_config("host-model");

    let keys = test_api_keys();

    // Disable SERVICE_MODEL_CONTROL.
    let RouterHarness {
        spec: disabled_spec,
        router_slot: disabled_router_slot,
        ..
    } = build_router_extension_spec(env.store.clone(), &[PROVIDER_REGISTER, MODEL_READ]);
    let disabled_session = env.start(
        config.clone(),
        "host-model",
        None,
        env.options()
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
            .with_extension_host_spec(disabled_spec.without_model_control()),
        RuntimeHooks::new(),
    );
    let disabled_router = disabled_router_slot.lock().unwrap().clone().unwrap();
    assert!(!disabled_router.supports_service(SERVICE_MODEL_CONTROL));
    drop(disabled_session);

    // Replace SERVICE_MODEL_CONTROL.
    let RouterHarness {
        spec: replaced_spec,
        router_slot: replaced_router_slot,
        ..
    } = build_router_extension_spec(env.store.clone(), &[PROVIDER_REGISTER, MODEL_READ]);
    let replaced_session = env.start(
        config.clone(),
        "host-model",
        None,
        env.options()
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
            .with_extension_host_spec(
                replaced_spec.with_model_control_service(Arc::new(CustomModelControlService)),
            ),
        RuntimeHooks::new(),
    );
    let replaced_host = replaced_session.composite_host().unwrap().clone();
    let replaced_router = replaced_router_slot.lock().unwrap().clone().unwrap();
    let generation = replaced_host.current_generation();
    let out = call_model_control(
        &replaced_host,
        &replaced_router,
        ROUTER_EXTENSION_ID,
        generation,
        replaced_session.session_id(),
        "get_model",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(out["replaced"], true);
    drop(replaced_session);

    // Enable, replace, and disable ProviderResponseObserver over real local HTTP SSE.
    let base_url = spawn_local_sse_server();
    let mut http_config = config.clone();
    http_config.model = Some("local-sse-model".to_string());
    http_config.provider = Some("local-http".to_string());
    http_config
        .providers
        .get_mut("local-http")
        .unwrap()
        .base_url = Some(base_url);

    let observer = Arc::new(RecordingResponseObserver::default());
    let mut observed_session = env.start(
        http_config.clone(),
        "local-sse-model",
        None,
        env.options()
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
            .with_response_observer(observer.clone()),
        RuntimeHooks::new(),
    );
    let mut http_events = Vec::new();
    let r = observed_session
        .run_turn("ping", CancellationToken::new(), &mut |e| {
            http_events.push(e.clone())
        })
        .await
        .unwrap();
    assert_eq!(r, AgentEndReason::Completed, "events: {http_events:?}");
    let seen = observer.observations.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].status, 200);
    assert_eq!(
        seen[0].headers.get("x-request-id").map(String::as_str),
        Some("sec-host-req")
    );
    assert!(!seen[0].headers.contains_key("set-cookie"));
    drop(observed_session);

    let replacement = Arc::new(RecordingResponseObserver::default());
    let mut replaced_obs_session = env.start(
        http_config.clone(),
        "local-sse-model",
        None,
        env.options()
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
            .with_response_observer(observer.clone())
            .without_response_observer(),
        RuntimeHooks::new().with_response_observer(replacement.clone()),
    );
    let r = replaced_obs_session
        .run_turn("ping-replaced", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r, AgentEndReason::Completed);
    assert_eq!(observer.observations.lock().unwrap().len(), 1);
    assert_eq!(replacement.observations.lock().unwrap().len(), 1);
    drop(replaced_obs_session);

    // Explicitly disabled observer records nothing.
    let mut silent_session = env.start(
        http_config,
        "local-sse-model",
        None,
        env.options()
            .with_api_key_store(keys)
            .without_response_observer(),
        RuntimeHooks::new().without_response_observer(),
    );
    let r = silent_session
        .run_turn("ping-silent", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r, AgentEndReason::Completed);
    assert_eq!(replacement.observations.lock().unwrap().len(), 1);
}
