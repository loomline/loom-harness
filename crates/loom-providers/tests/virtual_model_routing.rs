use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream, Role, StopReason, ThinkingConfig, Usage,
};
use loom_providers::{
    Modality, ModelCapabilities, ModelInfo, RoutingModelProvider, StructuredOutputSupport,
    VirtualModelRouteDecision, VirtualModelRouter, VirtualModelStateStore,
    conservative_virtual_model_info,
};
use serde_json::{Value, json};

struct RecordingProvider {
    name: String,
    calls: Arc<AtomicUsize>,
    seen_models: Arc<Mutex<Vec<String>>>,
    seen_thinking: Arc<Mutex<Vec<Option<ThinkingConfig>>>>,
    response: ModelEvent,
}

impl RecordingProvider {
    fn new(name: &str, response: ModelEvent) -> Self {
        Self {
            name: name.to_string(),
            calls: Arc::new(AtomicUsize::new(0)),
            seen_models: Arc::new(Mutex::new(Vec::new())),
            seen_thinking: Arc::new(Mutex::new(Vec::new())),
            response,
        }
    }
}

impl ModelProvider for RecordingProvider {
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
        let event = self.response.clone();
        Box::pin(futures::stream::once(async move { event }))
    }
}

#[derive(Default)]
struct MemoryStateStore {
    state: Mutex<Option<Value>>,
    fail_load: bool,
    fail_save: bool,
}

impl VirtualModelStateStore for MemoryStateStore {
    fn load_state(&self) -> Result<Option<Value>, LoomError> {
        if self.fail_load {
            return Err(LoomError::session("state load failure"));
        }
        Ok(self.state.lock().unwrap().clone())
    }

    fn save_state(&self, state: Value) -> Result<(), LoomError> {
        if self.fail_save {
            return Err(LoomError::session("state save failure"));
        }
        *self.state.lock().unwrap() = Some(state);
        Ok(())
    }
}

struct AlternatingRouter;

#[async_trait]
impl VirtualModelRouter for AlternatingRouter {
    async fn route(
        &self,
        _request: &ModelRequest,
        state: Option<&Value>,
    ) -> Result<VirtualModelRouteDecision, LoomError> {
        let turn = state
            .and_then(|v| v.get("turn"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if turn.is_multiple_of(2) {
            Ok(VirtualModelRouteDecision::new("fast", "fast-model")
                .with_thinking(ThinkingConfig::from_level("low")?)
                .with_route_state(json!({ "turn": turn + 1, "last": "fast-model" })))
        } else {
            Ok(VirtualModelRouteDecision::new("deep", "deep-model")
                .with_thinking(ThinkingConfig::from_level("high")?)
                .with_route_state(json!({ "turn": turn + 1, "last": "deep-model" })))
        }
    }
}

struct FailingRouter;

#[async_trait]
impl VirtualModelRouter for FailingRouter {
    async fn route(
        &self,
        _request: &ModelRequest,
        _state: Option<&Value>,
    ) -> Result<VirtualModelRouteDecision, LoomError> {
        Err(LoomError::new(ErrorKind::Upstream, "router unavailable").with_retryable(false))
    }
}

struct UnknownProviderRouter;

#[async_trait]
impl VirtualModelRouter for UnknownProviderRouter {
    async fn route(
        &self,
        _request: &ModelRequest,
        _state: Option<&Value>,
    ) -> Result<VirtualModelRouteDecision, LoomError> {
        Ok(VirtualModelRouteDecision::new("missing", "some-model"))
    }
}

fn assistant_msg(provider: Option<&str>, model: Option<&str>, text: &str) -> ModelEvent {
    ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::text(text)],
        stop_reason: Some(StopReason::EndTurn),
        usage: Some(Usage {
            input_tokens: 10,
            output_tokens: 4,
            ..Default::default()
        }),
        provider: provider.map(str::to_string),
        model: model.map(str::to_string),
        provenance: None,
    })
}

fn test_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.to_string(),
        messages: vec![Message::user("hi")],
        ..Default::default()
    }
}

#[tokio::test]
async fn routing_provider_dispatches_per_turn_persists_state_and_preserves_provenance() {
    let fast = Arc::new(RecordingProvider::new(
        "fast",
        assistant_msg(Some("fast"), Some("fast-model-2026"), "quick"),
    ));
    let deep = Arc::new(RecordingProvider::new(
        "deep",
        assistant_msg(None, None, "thoughtful"),
    ));
    let state_store = Arc::new(MemoryStateStore::default());

    let router = RoutingModelProvider::new("virtual-router", Arc::new(AlternatingRouter))
        .with_provider("fast", fast.clone())
        .with_provider("deep", deep.clone())
        .with_state_store(state_store.clone());

    let first: Vec<_> = router.stream(test_request("virtual/auto")).collect().await;
    match first.as_slice() {
        [ModelEvent::Message(msg)] => {
            assert_eq!(msg.provider.as_deref(), Some("fast"));
            assert_eq!(msg.model.as_deref(), Some("fast-model-2026"));
        }
        other => panic!("expected message, got {other:?}"),
    }

    let second: Vec<_> = router.stream(test_request("virtual/auto")).collect().await;
    match second.as_slice() {
        [ModelEvent::Message(msg)] => {
            assert_eq!(msg.provider.as_deref(), Some("deep"));
            assert_eq!(msg.model.as_deref(), Some("deep-model"));
        }
        other => panic!("expected message, got {other:?}"),
    }

    assert_eq!(fast.calls.load(Ordering::SeqCst), 1);
    assert_eq!(deep.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *fast.seen_models.lock().unwrap(),
        vec!["fast-model".to_string()]
    );
    assert_eq!(
        *deep.seen_models.lock().unwrap(),
        vec!["deep-model".to_string()]
    );
    assert_eq!(
        *fast.seen_thinking.lock().unwrap(),
        vec![Some(ThinkingConfig::from_level("low").unwrap())]
    );
    assert_eq!(
        *deep.seen_thinking.lock().unwrap(),
        vec![Some(ThinkingConfig::from_level("high").unwrap())]
    );
    assert_eq!(
        state_store.load_state().unwrap(),
        Some(json!({ "turn": 2, "last": "deep-model" }))
    );
}

#[tokio::test]
async fn routing_provider_fails_closed_on_router_error_unknown_provider_and_state_error() {
    let target = Arc::new(RecordingProvider::new(
        "target",
        assistant_msg(Some("target"), Some("t1"), "ok"),
    ));

    let failed_route = RoutingModelProvider::new("virtual-router", Arc::new(FailingRouter))
        .with_provider("target", target.clone());
    let events: Vec<_> = failed_route
        .stream(test_request("virtual/auto"))
        .collect()
        .await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(err)] if err.message.contains("router unavailable")
    ));
    assert_eq!(target.calls.load(Ordering::SeqCst), 0);

    let unknown = RoutingModelProvider::new("virtual-router", Arc::new(UnknownProviderRouter))
        .with_provider("target", target.clone());
    let events: Vec<_> = unknown.stream(test_request("virtual/auto")).collect().await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(err)] if err.kind == ErrorKind::Config && !err.retryable && err.message.contains("missing")
    ));
    assert_eq!(target.calls.load(Ordering::SeqCst), 0);

    let bad_load = Arc::new(MemoryStateStore {
        fail_load: true,
        ..Default::default()
    });
    let load_fail = RoutingModelProvider::new("virtual-router", Arc::new(AlternatingRouter))
        .with_provider("fast", target.clone())
        .with_state_store(bad_load);
    let events: Vec<_> = load_fail
        .stream(test_request("virtual/auto"))
        .collect()
        .await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(err)] if err.message.contains("state load failure")
    ));
    assert_eq!(target.calls.load(Ordering::SeqCst), 0);

    let bad_save = Arc::new(MemoryStateStore {
        fail_save: true,
        ..Default::default()
    });
    let save_fail = RoutingModelProvider::new("virtual-router", Arc::new(AlternatingRouter))
        .with_provider("fast", target.clone())
        .with_state_store(bad_save);
    let events: Vec<_> = save_fail
        .stream(test_request("virtual/auto"))
        .collect()
        .await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(err)] if err.message.contains("state save failure")
    ));
    assert_eq!(target.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn routing_provider_delegates_single_attempt_without_internal_retry() {
    let flaky = Arc::new(RecordingProvider::new(
        "fast",
        ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429").with_retryable(true)),
    ));
    let router = RoutingModelProvider::new("virtual-router", Arc::new(AlternatingRouter))
        .with_provider("fast", flaky.clone());

    let events: Vec<_> = router.stream(test_request("virtual/auto")).collect().await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(err)] if err.kind == ErrorKind::RateLimit && err.retryable
    ));
    assert_eq!(flaky.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn conservative_virtual_model_info_computes_safe_minimums_and_capability_intersection() {
    let large = ModelInfo::new(
        "large",
        "p1",
        ModelCapabilities {
            context_window: 200_000,
            max_output_tokens: 16_384,
            input_modalities: vec![Modality::Text, Modality::Image, Modality::Audio],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: true,
            prompt_caching: true,
            structured_output: StructuredOutputSupport::Native,
            pricing: None,
            ..Default::default()
        },
    );
    let small = ModelInfo::new(
        "small",
        "p2",
        ModelCapabilities {
            context_window: 64_000,
            max_output_tokens: 4_096,
            input_modalities: vec![Modality::Text, Modality::Image],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: StructuredOutputSupport::Tool,
            pricing: None,
            ..Default::default()
        },
    );

    let virtual_info =
        conservative_virtual_model_info("auto", "router", &[&large, &small]).unwrap();
    assert_eq!(virtual_info.id, "auto");
    assert_eq!(virtual_info.provider, "router");
    assert_eq!(virtual_info.effective.context_window, 64_000);
    assert_eq!(virtual_info.effective.max_output_tokens, 4_096);
    assert_eq!(
        virtual_info.effective.input_modalities,
        vec![Modality::Text, Modality::Image]
    );
    assert_eq!(
        virtual_info.effective.output_modalities,
        vec![Modality::Text]
    );
    assert!(virtual_info.effective.tool_call);
    assert!(!virtual_info.effective.reasoning);
    assert!(!virtual_info.effective.prompt_caching);
    assert_eq!(
        virtual_info.effective.structured_output,
        StructuredOutputSupport::Tool
    );
    assert!(virtual_info.effective.pricing.is_none());

    assert!(conservative_virtual_model_info("auto", "router", &[]).is_err());
    assert!(conservative_virtual_model_info("", "router", &[&small]).is_err());
    assert!(conservative_virtual_model_info("auto", "", &[&small]).is_err());
}
