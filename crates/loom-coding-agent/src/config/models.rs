//! Model catalog assembly, resolution, provider construction, selection hooks,
//! and request header bridges.

use std::sync::Arc;

use loom_core::{LoomError, ModelParams, ModelProvider, ThinkingConfig};
use loom_providers::{
    AnthropicProvider, ApiKeyStore, Modality, ModelCapabilities, ModelCatalog, ModelCatalogOverlay,
    ModelInfo, ModelOverride as CatalogModelOverride, OpenAiProvider, OpenAiResponsesProvider,
    ProviderRequestContext, RequestHeaderHook, VirtualModelDefinition,
};
use loom_resources::ResourceFilterSet;

use super::{
    CompactionSettings, Config, DEFAULT_MODEL, FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS,
    ModelOverride, ProviderModelConfig,
};

impl ModelOverride {
    pub(super) fn merged_with(&self, overlay: &ModelOverride) -> ModelOverride {
        ModelOverride {
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            base_model: overlay
                .base_model
                .clone()
                .or_else(|| self.base_model.clone()),
            context_window: overlay.context_window.or(self.context_window),
            max_output_tokens: overlay.max_output_tokens.or(self.max_output_tokens),
            supports_images: overlay.supports_images.or(self.supports_images),
            supports_tool_call: overlay.supports_tool_call.or(self.supports_tool_call),
            reasoning: overlay.reasoning.or(self.reasoning),
            prompt_caching: overlay.prompt_caching.or(self.prompt_caching),
            input_modalities: overlay
                .input_modalities
                .clone()
                .or_else(|| self.input_modalities.clone()),
            output_modalities: overlay
                .output_modalities
                .clone()
                .or_else(|| self.output_modalities.clone()),
            pricing: overlay.pricing.clone().or_else(|| self.pricing.clone()),
            capabilities: overlay
                .capabilities
                .clone()
                .or_else(|| self.capabilities.clone()),
        }
    }
}

/// Parses `[resources] filters` into a reusable filter set; invalid rules are
/// configuration errors so a typo never silently hides resources.
pub fn resource_filters(config: &Config) -> Result<ResourceFilterSet, LoomError> {
    ResourceFilterSet::parse(config.resources.filters.iter().map(String::as_str)).map_err(|error| {
        LoomError::config(format!("invalid `[resources] filters`: {}", error.message))
    })
}

impl CompactionSettings {
    pub(super) fn merged_with(&self, overlay: &CompactionSettings) -> CompactionSettings {
        CompactionSettings {
            reserve_ratio: overlay.reserve_ratio.or(self.reserve_ratio),
            keep_turns: overlay.keep_turns.or(self.keep_turns),
            keep_recent_tokens: overlay.keep_recent_tokens.or(self.keep_recent_tokens),
        }
    }
}

pub(super) fn merge_params(base: &ModelParams, overlay: &ModelParams) -> ModelParams {
    let thinking = match (&base.thinking, &overlay.thinking) {
        (Some(base), Some(overlay)) => Some(ThinkingConfig {
            enabled: overlay.enabled,
            budget_tokens: overlay.budget_tokens.or(base.budget_tokens),
        }),
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (None, None) => None,
    };
    let extra = match (&base.extra, &overlay.extra) {
        (Some(base), Some(overlay)) => {
            let mut merged = base.clone();
            for (key, value) in overlay {
                merged.insert(key.clone(), value.clone());
            }
            Some(merged)
        }
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (None, None) => None,
    };
    ModelParams {
        max_tokens: overlay.max_tokens.or(base.max_tokens),
        temperature: overlay.temperature.or(base.temperature),
        thinking,
        response_schema: overlay
            .response_schema
            .clone()
            .or_else(|| base.response_schema.clone()),
        top_p: overlay.top_p.or(base.top_p),
        stop: overlay.stop.clone().or_else(|| base.stop.clone()),
        tool_choice: overlay
            .tool_choice
            .clone()
            .or_else(|| base.tool_choice.clone()),
        extra,
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub model: String,
    pub provider: String,
    pub base_url: Option<String>,
    pub params: ModelParams,
    pub info: ModelInfo,
}

/// Conservative capabilities for models absent from the catalog and config.
fn fallback_capabilities(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        pricing: None,
    }
}

/// Conservative model info for ids absent from the catalog and config.
pub(crate) fn fallback_model_info(model: &str, provider: &str) -> ModelInfo {
    ModelInfo::new(
        model,
        provider,
        fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
    )
}

/// Builtin catalog plus configured provider models and `config.models`
/// entries (virtual models via `base_model`, and capability overrides) applied
/// through a validated [`ModelCatalogOverlay`].
pub fn build_catalog(config: &Config) -> ModelCatalog {
    build_catalog_with_base(config, ModelCatalog::builtin())
}

/// Builds a catalog starting from a host-injected base instead of the builtin
/// catalog, then layers config provider models, overrides, and virtual models
/// on top exactly like [`build_catalog`].
pub fn build_catalog_with_base(config: &Config, base: ModelCatalog) -> ModelCatalog {
    try_build_catalog_with_base(config, base.clone())
        .unwrap_or_else(|_| seed_catalog_with_base(config, base))
}

fn seed_catalog_with_base(config: &Config, mut catalog: ModelCatalog) -> ModelCatalog {
    for (provider_name, settings) in &config.providers {
        for model in &settings.models {
            let capabilities = capabilities_from_provider_model(model);
            catalog.insert(ModelInfo::new(
                model.id.clone(),
                provider_name.clone(),
                capabilities,
            ));
        }
    }
    catalog
}

fn capabilities_from_provider_model(model: &ProviderModelConfig) -> ModelCapabilities {
    ModelCapabilities {
        context_window: model.context_window.unwrap_or(FALLBACK_CONTEXT_WINDOW),
        max_output_tokens: model
            .max_output_tokens
            .unwrap_or(FALLBACK_MAX_OUTPUT_TOKENS),
        input_modalities: if model.supports_images.unwrap_or(false) {
            vec![Modality::Text, Modality::Image]
        } else {
            vec![Modality::Text]
        },
        output_modalities: vec![Modality::Text],
        tool_call: model.supports_tool_call.unwrap_or(true),
        reasoning: model.reasoning.unwrap_or(false),
        prompt_caching: model.prompt_caching.unwrap_or(false),
        pricing: model.pricing.clone(),
    }
}

/// Validated catalog build used by config loading and hosts that need errors
/// for an invalid `base_model` reference.
pub fn try_build_catalog(config: &Config) -> Result<ModelCatalog, LoomError> {
    try_build_catalog_with_base(config, ModelCatalog::builtin())
}

/// Validated catalog build over an injected base catalog.
pub fn try_build_catalog_with_base(
    config: &Config,
    base: ModelCatalog,
) -> Result<ModelCatalog, LoomError> {
    let mut catalog = seed_catalog_with_base(config, base);
    let overlay = catalog_overlay_for_config(config, &catalog)?;
    if !overlay.removals.is_empty()
        || !overlay.virtual_models.is_empty()
        || !overlay.overrides.is_empty()
    {
        catalog.apply_overlay(&overlay)?;
    }
    Ok(catalog)
}

fn catalog_overlay_for_config(
    config: &Config,
    catalog: &ModelCatalog,
) -> Result<ModelCatalogOverlay, LoomError> {
    let mut overlay = ModelCatalogOverlay::default();
    let mut virtual_ids: Vec<String> = Vec::new();
    for (id, item) in &config.models {
        let virtual_model = item.base_model.is_some() || catalog.get(id).is_none();
        if virtual_model {
            define_virtual_model(
                id,
                config,
                catalog,
                &mut overlay.virtual_models,
                &mut virtual_ids,
                &mut Vec::new(),
            )?;
        } else {
            let existing = catalog.get(id).expect("checked above");
            overlay
                .overrides
                .push(existing_override(id, item, existing)?);
        }
    }
    Ok(overlay)
}

fn define_virtual_model(
    id: &str,
    config: &Config,
    catalog: &ModelCatalog,
    virtuals: &mut Vec<VirtualModelDefinition>,
    defined: &mut Vec<String>,
    visiting: &mut Vec<String>,
) -> Result<(), LoomError> {
    if defined.iter().any(|existing| existing == id) {
        return Ok(());
    }
    if visiting.iter().any(|active| active == id) {
        return Err(LoomError::config(format!("model `{id}` base_model cycle")));
    }
    let Some(item) = config.models.get(id) else {
        return Err(LoomError::config(format!("model `{id}` is not configured")));
    };
    visiting.push(id.to_string());
    let base_info = match &item.base_model {
        Some(base_model) => {
            let base = base_model.trim();
            if base.is_empty() {
                return Err(LoomError::config(format!(
                    "model `{id}` base_model must not be empty"
                )));
            }
            if let Some(info) = catalog.get(base) {
                Some(info.clone())
            } else if config.models.contains_key(base) {
                define_virtual_model(base, config, catalog, virtuals, defined, visiting)?;
                virtuals
                    .iter()
                    .find(|virtual_model| virtual_model.id == base)
                    .map(|virtual_model| {
                        ModelInfo::new(
                            base.to_string(),
                            virtual_model.provider.clone(),
                            virtual_model.capabilities.clone(),
                        )
                    })
            } else {
                return Err(LoomError::config(format!(
                    "model `{id}` base_model `{base}` is not in the model catalog"
                )));
            }
        }
        None => None,
    };
    visiting.pop();
    let mut capabilities = match (&item.capabilities, &base_info) {
        (Some(caps), _) => caps.clone(),
        (None, Some(base)) => base.declared.clone(),
        (None, None) => fallback_capabilities(
            item.context_window.unwrap_or(FALLBACK_CONTEXT_WINDOW),
            item.max_output_tokens.unwrap_or_else(|| {
                FALLBACK_MAX_OUTPUT_TOKENS
                    .min(item.context_window.unwrap_or(FALLBACK_CONTEXT_WINDOW))
            }),
        ),
    };
    if item.capabilities.is_none() {
        if let Some(context_window) = item.context_window {
            capabilities.context_window = context_window;
            if item.max_output_tokens.is_none()
                && capabilities.max_output_tokens > capabilities.context_window
            {
                // Catalog capabilities require max_output_tokens <=
                // context_window; an unspecified max follows a lowered context.
                capabilities.max_output_tokens = capabilities.context_window;
            }
        }
        if let Some(max_output_tokens) = item.max_output_tokens {
            capabilities.max_output_tokens = max_output_tokens;
        }
    }
    apply_capability_overrides(&mut capabilities, item);
    let provider = item
        .provider
        .clone()
        .or_else(|| base_info.as_ref().map(|base| base.provider.clone()))
        .or_else(|| infer_provider_from_id(id))
        .unwrap_or_else(|| "unknown".to_string());
    virtuals.push(VirtualModelDefinition {
        id: id.to_string(),
        provider,
        base_model: item.base_model.clone(),
        capabilities,
    });
    defined.push(id.to_string());
    Ok(())
}

fn apply_capability_overrides(capabilities: &mut ModelCapabilities, item: &ModelOverride) {
    if let Some(supports_images) = item.supports_images {
        capabilities
            .input_modalities
            .retain(|modality| *modality != Modality::Image);
        if supports_images {
            if !capabilities.input_modalities.contains(&Modality::Text) {
                capabilities.input_modalities.insert(0, Modality::Text);
            }
            capabilities.input_modalities.push(Modality::Image);
        }
    }
    if let Some(modalities) = &item.input_modalities {
        capabilities.input_modalities = modalities.clone();
    }
    if let Some(modalities) = &item.output_modalities {
        capabilities.output_modalities = modalities.clone();
    }
    if let Some(tool_call) = item.supports_tool_call {
        capabilities.tool_call = tool_call;
    }
    if let Some(reasoning) = item.reasoning {
        capabilities.reasoning = reasoning;
    }
    if let Some(prompt_caching) = item.prompt_caching {
        capabilities.prompt_caching = prompt_caching;
    }
    if let Some(pricing) = &item.pricing {
        capabilities.pricing = Some(pricing.clone());
    }
}

fn existing_override(
    id: &str,
    item: &ModelOverride,
    existing: &ModelInfo,
) -> Result<CatalogModelOverride, LoomError> {
    let mut declared = existing.declared.clone();
    let mut effective = existing.effective.clone();
    if let Some(context_window) = item.context_window {
        effective.context_window = context_window.min(existing.declared.context_window);
        if item.max_output_tokens.is_none()
            && effective.max_output_tokens > effective.context_window
        {
            // Catalog capabilities require max_output_tokens <= context_window;
            // an unspecified max follows a lowered context.
            effective.max_output_tokens = effective.context_window;
        }
    }
    if let Some(max_output_tokens) = item.max_output_tokens {
        effective.max_output_tokens = max_output_tokens.min(existing.declared.max_output_tokens);
    }
    if let Some(caps) = &item.capabilities {
        declared = caps.clone();
        effective = caps.clone();
    }
    apply_capability_overrides(&mut declared, item);
    apply_capability_overrides(&mut effective, item);
    // Legacy context/max clamps stay effective-only over the declared values.
    if let Some(context_window) = item.context_window {
        effective.context_window = context_window.min(declared.context_window);
    }
    if let Some(max_output_tokens) = item.max_output_tokens {
        effective.max_output_tokens = max_output_tokens.min(declared.max_output_tokens);
    }
    Ok(CatalogModelOverride {
        id: id.to_string(),
        provider: item.provider.clone(),
        declared: (declared != existing.declared).then_some(declared),
        effective: (effective != existing.effective).then_some(effective),
    })
}

/// Adapter turning a core hook registry into provider selection hooks.
/// Each core hook is wrapped separately so provider validation runs after
/// every replacement before later hooks observe it.
pub(crate) fn selection_hooks_from_registry(
    registry: &loom_core::HookRegistry,
    thinking: bool,
) -> Vec<Arc<dyn loom_providers::ModelSelectionHook>> {
    registry
        .hooks()
        .iter()
        .filter(|hook| hook.has_model_selection_hook(thinking))
        .cloned()
        .map(|hook| {
            Arc::new(HookSelectionAdapter { hook, thinking })
                as Arc<dyn loom_providers::ModelSelectionHook>
        })
        .collect()
}

struct HookSelectionAdapter {
    hook: Arc<dyn loom_core::Hook>,
    thinking: bool,
}

#[async_trait::async_trait]
impl loom_providers::ModelSelectionHook for HookSelectionAdapter {
    async fn select(
        &self,
        selection: &mut loom_providers::ModelSelection,
    ) -> Result<loom_providers::ModelSelectionDecision, LoomError> {
        let mut context = loom_core::ModelSelectionContext {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            params: selection.params.clone(),
            trigger: selection.trigger.clone(),
        };
        let action = if self.thinking {
            self.hook.thinking_select(&mut context).await?
        } else {
            self.hook.model_select(&mut context).await?
        };
        match action {
            loom_core::ModelSelectionAction::Continue => {
                let provider = (context.provider != selection.provider).then_some(context.provider);
                let params = (context.params != selection.params).then_some(context.params);
                if provider.is_none() && params.is_none() && context.model == selection.model {
                    return Ok(loom_providers::ModelSelectionDecision::Continue);
                }
                Ok(loom_providers::ModelSelectionDecision::Replace {
                    provider,
                    model: context.model,
                    params,
                })
            }
            loom_core::ModelSelectionAction::Replace {
                provider,
                model,
                params,
            } => Ok(loom_providers::ModelSelectionDecision::Replace {
                provider,
                model: model.unwrap_or(context.model),
                params,
            }),
            loom_core::ModelSelectionAction::Reject(reason) => {
                Ok(loom_providers::ModelSelectionDecision::Reject(reason))
            }
        }
    }
}

async fn run_selection_hooks(
    registry: &loom_core::HookRegistry,
    catalog: &ModelCatalog,
    resolved: &ResolvedModel,
    trigger: Option<String>,
) -> Result<loom_providers::ModelSelection, LoomError> {
    let mut selection = loom_providers::ModelSelection {
        provider: resolved.provider.clone(),
        model: resolved.model.clone(),
        params: resolved.params.clone(),
        trigger,
    };
    let model_hooks = selection_hooks_from_registry(registry, false);
    if !model_hooks.is_empty() {
        loom_providers::run_model_selection_hooks(catalog, &model_hooks, &mut selection).await?;
    }
    let thinking_hooks = selection_hooks_from_registry(registry, true);
    if !thinking_hooks.is_empty() {
        loom_providers::run_model_selection_hooks(catalog, &thinking_hooks, &mut selection).await?;
    }
    Ok(selection)
}

/// Applies a selected model/provider/params to session state. Returns whether
/// anything changed; callers rebuild the provider/agent only on change.
pub(crate) fn apply_selection(
    config: &mut Config,
    catalog: &ModelCatalog,
    resolved: &mut ResolvedModel,
    selection: loom_providers::ModelSelection,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<bool, LoomError> {
    let changed = selection.provider != resolved.provider
        || selection.model != resolved.model
        || selection.params != resolved.params;
    if !changed {
        return Ok(false);
    }
    loom_providers::validate_model_selection(catalog, &selection)?;
    let info = catalog.get(&selection.model).cloned().ok_or_else(|| {
        LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            format!(
                "selected model `{}` is not in the model catalog",
                selection.model
            ),
        )
        .with_retryable(false)
        .with_phase(loom_core::ErrorPhase::Setup)
    })?;
    let target_changed =
        selection.provider != resolved.provider || selection.model != resolved.model;
    let base_url = if target_changed {
        env("LOOM_BASE_URL")
            .filter(|value| !value.trim().is_empty())
            .or_else(|| config.base_url.clone().filter(|url| !url.trim().is_empty()))
    } else {
        resolved.base_url.clone()
    };
    let provider_kind = config
        .providers
        .get(&selection.provider)
        .map(|settings| settings.kind.trim())
        .filter(|kind| !kind.is_empty())
        .unwrap_or(selection.provider.as_str());
    let mut params = selection.params;
    if params.max_tokens.is_none() && provider_kind == "anthropic" {
        let max_output = info.effective_capabilities().max_output_tokens;
        if max_output > 0 {
            params.max_tokens = Some(u32::try_from(max_output).unwrap_or(u32::MAX));
        }
    }
    config.model = Some(selection.model.clone());
    config.provider = Some(selection.provider.clone());
    resolved.model = selection.model;
    resolved.provider = selection.provider;
    resolved.base_url = base_url;
    resolved.params = params;
    resolved.info = info;
    Ok(true)
}

/// Runs model and thinking selection hooks when the session setup path is
/// synchronous.
pub(crate) fn apply_selection_hooks_sync(
    registry: &loom_core::HookRegistry,
    catalog: &ModelCatalog,
    config: &mut Config,
    resolved: &mut ResolvedModel,
    trigger: Option<String>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<bool, LoomError> {
    let selection =
        futures::executor::block_on(run_selection_hooks(registry, catalog, resolved, trigger))?;
    apply_selection(config, catalog, resolved, selection, env)
}

/// Async variant used at per-turn selection so hooks run on the caller task.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_selection_hooks_async(
    registry: &loom_core::HookRegistry,
    catalog: &ModelCatalog,
    config: &mut Config,
    resolved: &mut ResolvedModel,
    trigger: Option<String>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<bool, LoomError> {
    let selection = run_selection_hooks(registry, catalog, resolved, trigger).await?;
    apply_selection(config, catalog, resolved, selection, env)
}

/// Applies a resolved provider header hook bridge to HTTP providers built from
/// session config. The hook's shared registry is refreshed whenever session
/// hooks are rebuilt, so extension reloads take effect on the next request.
pub struct RequestHeaderBridge {
    registry: Arc<std::sync::Mutex<loom_core::HookRegistry>>,
}

impl RequestHeaderBridge {
    pub fn new(registry: Arc<std::sync::Mutex<loom_core::HookRegistry>>) -> Self {
        Self { registry }
    }
}

impl RequestHeaderHook for RequestHeaderBridge {
    fn headers(
        &self,
        context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        futures::executor::block_on(
            registry.provider_headers(&loom_core::ProviderHeaderContext {
                provider: context.provider.clone(),
                model: context.model.clone(),
            }),
        )
        .map_err(|error| {
            // Header hooks run during request setup; extension failures
            // must never be retried or treated as upstream errors.
            error
                .with_retryable(false)
                .with_phase(loom_core::ErrorPhase::Setup)
        })
    }
}

pub(super) fn validate_providers(config: &Config) -> Result<(), LoomError> {
    for (name, settings) in &config.providers {
        match settings.kind.trim() {
            "anthropic" | "openai" | "openai-responses" => {}
            "openai-compatible" => {
                if settings
                    .base_url
                    .as_deref()
                    .is_none_or(|url| url.trim().is_empty())
                {
                    return Err(LoomError::config(format!(
                        "provider `{name}` with kind `openai-compatible` requires `base_url`"
                    )));
                }
            }
            other => {
                return Err(LoomError::config(format!(
                    "unknown provider kind `{other}` for provider `{name}`"
                )));
            }
        }
    }
    Ok(())
}

/// Prefix heuristic only.
pub fn infer_provider_from_id(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("claude") {
        return Some("anthropic".to_string());
    }
    if ["gpt", "o1", "o3", "o4", "chatgpt"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Some("openai".to_string());
    }
    None
}

fn non_empty(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|value| !value.trim().is_empty())
}

/// Testable resolver with an injected env lookup.
pub fn resolve_model_with_env(
    config: &Config,
    catalog: &ModelCatalog,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let model = non_empty(env, "LOOM_MODEL")
        .or_else(|| {
            config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
        })
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    let provider = non_empty(env, "LOOM_PROVIDER")
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|provider| !provider.trim().is_empty())
        })
        .or_else(|| catalog.get(&model).map(|info| info.provider.clone()))
        .or_else(|| infer_provider_from_id(&model))
        .ok_or_else(|| {
            LoomError::config(format!(
                "cannot determine provider for model `{model}`; set `provider` in config or LOOM_PROVIDER"
            ))
        })?;

    let base_url = non_empty(env, "LOOM_BASE_URL")
        .or_else(|| config.base_url.clone().filter(|url| !url.trim().is_empty()));

    let info = catalog.get(&model).cloned().unwrap_or_else(|| {
        ModelInfo::new(
            model.clone(),
            provider.clone(),
            fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
        )
    });

    let mut params = config.params.clone();
    // Anthropic requires an explicit max_tokens; without configuration use
    // the catalog output budget instead of the adapter's small constant. Use
    // the configured provider kind so custom anthropic-kind providers get the
    // same defaulting as the builtin provider name.
    let provider_kind = config
        .providers
        .get(&provider)
        .map(|settings| settings.kind.trim())
        .filter(|kind| !kind.is_empty())
        .unwrap_or(provider.as_str());
    if params.max_tokens.is_none() && provider_kind == "anthropic" {
        let max_output = info.effective_capabilities().max_output_tokens;
        if max_output > 0 {
            params.max_tokens = Some(u32::try_from(max_output).unwrap_or(u32::MAX));
        }
    }
    Ok(ResolvedModel {
        model,
        provider,
        base_url,
        params,
        info,
    })
}

pub fn resolve_model(config: &Config, catalog: &ModelCatalog) -> Result<ResolvedModel, LoomError> {
    resolve_model_with_env(config, catalog, &|key| std::env::var(key).ok())
}

/// Resolve the effective thinking configuration. A top-level `thinking` level
/// overrides `params.thinking`; invalid levels are a config error. When
/// thinking is enabled with a budget and `params.max_tokens` is `Some(n)`, the
/// budget is clamped to at most `n - 1` so the reply still has room (clamped
/// budgets stay at least 1).
pub fn resolved_thinking(config: &Config) -> Result<Option<ThinkingConfig>, LoomError> {
    let thinking = match &config.thinking {
        Some(level) => Some(ThinkingConfig::from_level(level)?),
        None => config.params.thinking.clone(),
    };
    Ok(thinking.map(|mut thinking| {
        if thinking.enabled
            && let Some(budget) = thinking.budget_tokens
            && let Some(max_tokens) = config.params.max_tokens
        {
            let limit = max_tokens.saturating_sub(1).max(1);
            thinking.budget_tokens = Some(budget.min(limit).max(1));
        }
        thinking
    }))
}

fn key_value(keys: &dyn Fn(&str) -> Option<String>, key: &str) -> Result<String, LoomError> {
    keys(key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| LoomError::config(format!("{key} is not set or is empty")))
}

/// Build a real provider from the resolved model using default config (no
/// `[providers.<name>]` entries).
pub fn build_provider(resolved: &ResolvedModel) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_env(&Config::default(), resolved, &|key| std::env::var(key).ok())
}

/// Build a provider using config-defined provider settings (base URL, API key
/// env var, prompt caching) when one matches the resolved provider.
pub fn build_provider_with_config(
    config: &Config,
    resolved: &ResolvedModel,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_env(config, resolved, &|key| std::env::var(key).ok())
}

/// Build a provider whose API keys resolve through an injected key store
/// while environment variables still supply `LOOM_BASE_URL` overrides.
pub fn build_provider_with_api_key_store(
    config: &Config,
    resolved: &ResolvedModel,
    keys: &dyn ApiKeyStore,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_api_key_store_and_header_hook(config, resolved, keys, None)
}

/// Provider builder with an injected key store and request header hook so
/// session construction can attach extension-provided headers.
pub fn build_provider_with_api_key_store_and_header_hook(
    config: &Config,
    resolved: &ResolvedModel,
    keys: &dyn ApiKeyStore,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_lookups(
        config,
        resolved,
        &|key| keys.get(key),
        &|key| keys.get(key),
        header_hook,
    )
}

/// Testable provider constructor with an injected environment lookup.
pub fn build_provider_with_env(
    config: &Config,
    resolved: &ResolvedModel,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_lookups(config, resolved, env, env, None)
}

fn build_provider_with_lookups(
    config: &Config,
    resolved: &ResolvedModel,
    env: &dyn Fn(&str) -> Option<String>,
    keys: &dyn Fn(&str) -> Option<String>,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    if let Some(settings) = config.providers.get(&resolved.provider) {
        let effective_prompt_cache = settings
            .prompt_cache
            .or(config.prompt_cache)
            .unwrap_or(resolved.info.effective_capabilities().prompt_caching);
        let base_url = non_empty(env, "LOOM_BASE_URL")
            .or_else(|| settings.base_url.clone())
            .or_else(|| resolved.base_url.clone());
        let kind = settings.kind.trim();
        match kind {
            "anthropic" => {
                let key_env = settings
                    .api_key_env
                    .as_deref()
                    .unwrap_or("ANTHROPIC_API_KEY");
                let key = key_value(keys, key_env)?;
                let mut provider =
                    AnthropicProvider::from_api_key(key).with_prompt_cache(effective_prompt_cache);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            "openai" | "openai-compatible" => {
                if kind == "openai-compatible" && base_url.is_none() {
                    return Err(LoomError::config(format!(
                        "provider `{}` with kind `openai-compatible` requires `base_url`",
                        resolved.provider
                    )));
                }
                let key_env = settings.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
                let key = key_value(keys, key_env)?;
                let mut provider = OpenAiProvider::from_api_key(key);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            "openai-responses" => {
                let key_env = settings.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
                let key = key_value(keys, key_env)?;
                let mut provider = OpenAiResponsesProvider::from_api_key(key);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            other => Err(LoomError::config(format!(
                "unknown provider kind `{other}` for provider `{}`",
                resolved.provider
            ))),
        }
    } else {
        let effective_prompt_cache = config
            .prompt_cache
            .unwrap_or(resolved.info.effective_capabilities().prompt_caching);
        match resolved.provider.as_str() {
            "anthropic" => {
                let key = key_value(keys, "ANTHROPIC_API_KEY")?;
                let mut provider =
                    AnthropicProvider::from_api_key(key).with_prompt_cache(effective_prompt_cache);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            "openai" => {
                let key = key_value(keys, "OPENAI_API_KEY")?;
                let mut provider = OpenAiProvider::from_api_key(key);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            "openai-responses" => {
                let key = key_value(keys, "OPENAI_API_KEY")?;
                let mut provider = OpenAiResponsesProvider::from_api_key(key);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            provider => Err(LoomError::config(format!("unknown provider: {provider}"))),
        }
    }
}
