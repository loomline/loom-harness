//! Dynamic virtual model routing decorator over [`ModelProvider`].
//!
//! Routes each request to a physical `(provider, model)` target chosen at
//! runtime by a [`VirtualModelRouter`]. Route resolution, unknown targets, and
//! state persistence errors fail closed (single error event, no silent
//! fallback). Each request delegates exactly one attempt to the resolved
//! target provider so core `RetryMiddleware` remains the sole retry owner.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ErrorKind, ErrorPhase, LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream,
    ThinkingConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::{
    ModelCapabilities, ModelInfo, StructuredOutputSupport, validate_model_capabilities,
};

/// Resolved target produced by a [`VirtualModelRouter`] for one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualModelRouteDecision {
    pub physical_provider: String,
    pub physical_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_state: Option<Value>,
}

impl VirtualModelRouteDecision {
    pub fn new(physical_provider: impl Into<String>, physical_model: impl Into<String>) -> Self {
        Self {
            physical_provider: physical_provider.into(),
            physical_model: physical_model.into(),
            thinking: None,
            route_state: None,
        }
    }

    pub fn with_thinking(mut self, thinking: ThinkingConfig) -> Self {
        self.thinking = Some(thinking);
        self
    }

    pub fn with_route_state(mut self, route_state: Value) -> Self {
        self.route_state = Some(route_state);
        self
    }
}

/// Strategy selecting the physical provider, model, optional thinking config,
/// and updated route state for each request.
#[async_trait]
pub trait VirtualModelRouter: Send + Sync {
    async fn route(
        &self,
        request: &ModelRequest,
        state: Option<&Value>,
    ) -> Result<VirtualModelRouteDecision, LoomError>;
}

/// Persistence seam for branch-local router state so `loom-providers` stays
/// decoupled from `loom-session`.
pub trait VirtualModelStateStore: Send + Sync {
    fn load_state(&self) -> Result<Option<Value>, LoomError>;
    fn save_state(&self, state: Value) -> Result<(), LoomError>;
}

/// [`ModelProvider`] decorator dispatching each request through a
/// [`VirtualModelRouter`] with single-attempt delegation and fail-closed
/// error handling.
pub struct RoutingModelProvider {
    name: String,
    router: Arc<dyn VirtualModelRouter>,
    providers: BTreeMap<String, Arc<dyn ModelProvider>>,
    state_store: Option<Arc<dyn VirtualModelStateStore>>,
}

impl RoutingModelProvider {
    pub fn new(name: impl Into<String>, router: Arc<dyn VirtualModelRouter>) -> Self {
        Self {
            name: name.into(),
            router,
            providers: BTreeMap::new(),
            state_store: None,
        }
    }

    pub fn with_provider(
        mut self,
        name: impl Into<String>,
        provider: Arc<dyn ModelProvider>,
    ) -> Self {
        self.providers.insert(name.into(), provider);
        self
    }

    pub fn with_providers(
        mut self,
        providers: impl IntoIterator<Item = (String, Arc<dyn ModelProvider>)>,
    ) -> Self {
        self.providers.extend(providers);
        self
    }

    pub fn with_state_store(mut self, store: Arc<dyn VirtualModelStateStore>) -> Self {
        self.state_store = Some(store);
        self
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.keys().map(String::as_str).collect()
    }
}

fn non_retryable_setup_error(kind: ErrorKind, message: impl Into<String>) -> LoomError {
    LoomError::new(kind, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}

impl ModelProvider for RoutingModelProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, mut request: ModelRequest) -> ModelStream {
        let router = Arc::clone(&self.router);
        let providers = self.providers.clone();
        let state_store = self.state_store.clone();
        Box::pin(async_stream::stream! {
            let current_state = match &state_store {
                Some(store) => match store.load_state() {
                    Ok(state) => state,
                    Err(error) => {
                        yield ModelEvent::Error(error);
                        return;
                    }
                },
                None => None,
            };

            let decision = match router.route(&request, current_state.as_ref()).await {
                Ok(decision) => decision,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };

            let physical_provider = decision.physical_provider.trim().to_string();
            let physical_model = decision.physical_model.trim().to_string();
            if physical_provider.is_empty() {
                yield ModelEvent::Error(non_retryable_setup_error(
                    ErrorKind::Config,
                    "virtual model router returned an empty physical_provider",
                ));
                return;
            }
            if physical_model.is_empty() {
                yield ModelEvent::Error(non_retryable_setup_error(
                    ErrorKind::Config,
                    "virtual model router returned an empty physical_model",
                ));
                return;
            }
            let Some(target) = providers.get(&physical_provider).cloned() else {
                yield ModelEvent::Error(non_retryable_setup_error(
                    ErrorKind::Config,
                    format!(
                        "virtual model router selected unknown provider `{physical_provider}`"
                    ),
                ));
                return;
            };

            if let (Some(store), Some(next_state)) = (&state_store, decision.route_state)
                && let Err(error) = store.save_state(next_state)
            {
                yield ModelEvent::Error(error);
                return;
            }

            request.model = physical_model.clone();
            if let Some(thinking) = decision.thinking {
                request.params.thinking = Some(thinking);
            }

            // Exactly one attempt: core RetryMiddleware owns retries.
            let mut inner = target.stream(request);
            while let Some(mut event) = inner.next().await {
                if let ModelEvent::Message(ref mut message) = event {
                    if message
                        .provider
                        .as_deref()
                        .is_none_or(|p| p.trim().is_empty())
                    {
                        message.provider = Some(physical_provider.clone());
                    }
                    if message.model.as_deref().is_none_or(|m| m.trim().is_empty()) {
                        message.model = Some(physical_model.clone());
                    }
                }
                yield event;
            }
        })
    }
}

fn structured_output_rank(support: StructuredOutputSupport) -> u8 {
    match support {
        StructuredOutputSupport::None => 0,
        StructuredOutputSupport::Tool => 1,
        StructuredOutputSupport::Native => 2,
    }
}

/// Compute a conservative [`ModelInfo`] for a virtual model backed by `targets`
/// so compaction and capability checks stay safe across heterogeneous targets.
///
/// Uses the minimum effective `context_window` and `max_output_tokens`,
/// intersects input/output modalities, ANDs boolean capabilities, and takes
/// the weakest `structured_output` support.
pub fn conservative_virtual_model_info(
    id: impl Into<String>,
    provider: impl Into<String>,
    targets: &[&ModelInfo],
) -> Result<ModelInfo, LoomError> {
    let id = id.into();
    let provider = provider.into();
    if id.trim().is_empty() {
        return Err(non_retryable_setup_error(
            ErrorKind::Config,
            "virtual model id must not be empty",
        ));
    }
    if provider.trim().is_empty() {
        return Err(non_retryable_setup_error(
            ErrorKind::Config,
            format!("virtual model `{id}` provider must not be empty"),
        ));
    }
    let Some((first, rest)) = targets.split_first() else {
        return Err(non_retryable_setup_error(
            ErrorKind::Config,
            format!("virtual model `{id}` requires at least one target model"),
        ));
    };
    for target in targets {
        validate_model_capabilities(&target.effective).map_err(|error| {
            non_retryable_setup_error(
                error.kind,
                format!(
                    "virtual model `{id}` target `{}` has invalid effective capabilities: {}",
                    target.id, error.message
                ),
            )
        })?;
    }

    let context_window = targets
        .iter()
        .map(|target| target.effective.context_window)
        .min()
        .expect("targets is non-empty");
    let max_output_tokens = targets
        .iter()
        .map(|target| target.effective.max_output_tokens)
        .min()
        .expect("targets is non-empty")
        .min(context_window);
    let input_modalities = first
        .effective
        .input_modalities
        .iter()
        .copied()
        .filter(|modality| {
            rest.iter()
                .all(|target| target.effective.input_modalities.contains(modality))
        })
        .collect();
    let output_modalities = first
        .effective
        .output_modalities
        .iter()
        .copied()
        .filter(|modality| {
            rest.iter()
                .all(|target| target.effective.output_modalities.contains(modality))
        })
        .collect();
    let structured_output = targets
        .iter()
        .map(|target| target.effective.structured_output)
        .min_by_key(|support| structured_output_rank(*support))
        .expect("targets is non-empty");
    let reasoning = targets.iter().all(|target| target.effective.reasoning);
    let reasoning_levels = if reasoning {
        first
            .effective
            .reasoning_levels
            .iter()
            .filter(|level| {
                targets
                    .iter()
                    .all(|target| target.effective.reasoning_levels.contains(level))
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let prompt_caching = targets.iter().all(|target| target.effective.prompt_caching);
    let prompt_caching_mode = if prompt_caching {
        let first_mode = first.effective.effective_prompt_caching_mode();
        if targets
            .iter()
            .all(|target| target.effective.effective_prompt_caching_mode() == first_mode)
        {
            first_mode
        } else {
            crate::catalog::PromptCachingMode::Implicit
        }
    } else {
        crate::catalog::PromptCachingMode::None
    };
    let capabilities = ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities,
        output_modalities,
        tool_call: targets.iter().all(|target| target.effective.tool_call),
        reasoning,
        reasoning_levels,
        prompt_caching,
        prompt_caching_mode,
        structured_output,
        pricing: None,
    };
    validate_model_capabilities(&capabilities)?;
    Ok(ModelInfo::new(id, provider, capabilities))
}
