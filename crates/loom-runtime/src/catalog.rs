//! Model catalog assembly and model resolution.
//!
//! Catalog construction is purely config-driven: a base catalog (the provider
//! builtin catalog or a host-injected one) is seeded with configured provider
//! models, then model overrides and virtual models are applied through a
//! validated overlay. Resolution takes explicit environment key names and an
//! injected lookup so hosts decide which variables (if any) participate.

use loom_core::{ErrorKind, ErrorPhase, LoomError, ModelParams, ThinkingConfig};
use loom_providers::{
    Modality, ModelCapabilities, ModelCatalog, ModelCatalogOverlay, ModelInfo,
    ModelOverride as CatalogModelOverride, ProviderConfig, ProviderFactory,
    StructuredOutputSupport, VirtualModelDefinition, WireApi,
};

pub use crate::catalog_ext::{
    extension_catalog_models_from_contributions, parse_extension_catalog_model,
};
use crate::config::{
    FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS, ModelOverride, ProviderModelConfig,
    RuntimeConfig,
};

/// Environment variable names a host chooses for model/provider/base-url
/// overrides. The runtime looks them up only through the host-supplied closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvKeys {
    pub model: String,
    pub provider: String,
    pub base_url: String,
}

impl EnvKeys {
    pub fn new(
        model: impl Into<String>,
        provider: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            provider: provider.into(),
            base_url: base_url.into(),
        }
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

/// Environment lookup that never hits any process state.
pub fn no_env(_key: &str) -> Option<String> {
    None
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
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
    }
}

/// Conservative model info for ids absent from the catalog and config.
pub fn fallback_model_info(model: &str, provider: &str) -> ModelInfo {
    ModelInfo::new(
        model,
        provider,
        fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
    )
}

/// Builtin catalog plus configured provider models and `config.models`
/// entries (virtual models via `base_model`, and capability overrides) applied
/// through a validated overlay.
pub fn build_catalog(config: &RuntimeConfig) -> ModelCatalog {
    build_catalog_with_base(config, ModelCatalog::builtin())
}

/// Builds a catalog starting from a host-injected base instead of the builtin
/// catalog, then layers config provider models, overrides, and virtual models
/// on top exactly like [`build_catalog`].
pub fn build_catalog_with_base(config: &RuntimeConfig, base: ModelCatalog) -> ModelCatalog {
    try_build_catalog_with_base(config, base.clone())
        .unwrap_or_else(|_| seed_catalog_with_base(config, base, &[]))
}

fn seed_catalog_with_base(
    config: &RuntimeConfig,
    mut catalog: ModelCatalog,
    extension_models: &[ModelInfo],
) -> ModelCatalog {
    // Precedence: base/builtin < extension catalog_models < config providers < config models/overrides.
    for model in extension_models {
        catalog.insert(model.clone());
    }
    for (provider_name, settings) in &config.providers {
        let api = settings.effective_api(provider_name);
        for model in &settings.models {
            let capabilities = capabilities_from_provider_model(model);
            catalog.insert(
                ModelInfo::new(model.id.clone(), provider_name.clone(), capabilities)
                    .with_api(api.clone()),
            );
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
        structured_output: StructuredOutputSupport::Tool,
        pricing: model.pricing.clone(),
    }
}

/// Validated catalog build used by hosts that need errors for an invalid
/// `base_model` reference.
pub fn try_build_catalog(config: &RuntimeConfig) -> Result<ModelCatalog, LoomError> {
    try_build_catalog_with_base(config, ModelCatalog::builtin())
}

/// Validated catalog build over an injected base catalog.
pub fn try_build_catalog_with_base(
    config: &RuntimeConfig,
    base: ModelCatalog,
) -> Result<ModelCatalog, LoomError> {
    try_build_catalog_with_extensions(config, base, &[])
}

/// Validated catalog build layering `base < extension_models < config`.
pub fn try_build_catalog_with_extensions(
    config: &RuntimeConfig,
    base: ModelCatalog,
    extension_models: &[ModelInfo],
) -> Result<ModelCatalog, LoomError> {
    let mut catalog = seed_catalog_with_base(config, base, extension_models);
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
    config: &RuntimeConfig,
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
    config: &RuntimeConfig,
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

/// Validate configured provider kinds against `factory` before a session
/// starts: unknown wire APIs and `openai-compatible` providers without a
/// `base_url` fail closed.
pub fn validate_providers_with_factory(
    config: &RuntimeConfig,
    factory: &ProviderFactory,
) -> Result<(), LoomError> {
    for (name, settings) in &config.providers {
        let api_raw = settings
            .api
            .as_deref()
            .map(str::trim)
            .filter(|api| !api.is_empty());
        let kind = settings.kind.trim();
        let target = api_raw.unwrap_or(kind);
        if target.is_empty() {
            return Err(LoomError::config(format!(
                "unknown provider kind `` for provider `{name}`"
            )));
        }
        let base_url = settings
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        if (target == "openai-compatible" || kind == "openai-compatible") && base_url.is_none() {
            return Err(LoomError::config(format!(
                "provider `{name}` with kind `openai-compatible` requires `base_url`"
            )));
        }
        let api = WireApi::from_provider_kind(target);
        let adapter = factory.adapter(&api).ok_or_else(|| {
            LoomError::config(format!(
                "unknown provider kind `{target}` for provider `{name}`"
            ))
        })?;
        let compat_base = base_url
            .or_else(|| adapter.default_base_url())
            .unwrap_or("");
        let explicit_compat = settings.resolve_explicit_compat(name, compat_base)?;
        let mut cfg = ProviderConfig::new(name, api);
        if let Some(base_url) = base_url {
            cfg = cfg.with_base_url(base_url);
        }
        if let Some(prompt_cache) = settings.prompt_cache {
            cfg = cfg.with_prompt_cache(prompt_cache);
        }
        if let Some(compat) = &explicit_compat {
            cfg = cfg.with_openai_chat_compat(compat);
        }
        factory.validate(&cfg)?;
    }
    Ok(())
}

/// Validate configured provider kinds against [`ProviderFactory::builtin`]
/// before a session starts.
pub fn validate_providers(config: &RuntimeConfig) -> Result<(), LoomError> {
    validate_providers_with_factory(config, &ProviderFactory::builtin())
}

/// Whether `provider` resolves to the Anthropic Messages wire protocol under
/// `config` (checking `[providers.<name>]` `api`/`kind` before falling back to
/// the provider name).
pub(crate) fn is_anthropic_messages_provider(config: &RuntimeConfig, provider: &str) -> bool {
    config.providers.get(provider).map_or_else(
        || WireApi::from_provider_kind(provider),
        |settings| settings.effective_api(provider),
    ) == WireApi::AnthropicMessages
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
    if key.trim().is_empty() {
        return None;
    }
    env(key).filter(|value| !value.trim().is_empty())
}

fn default_model_or_error(
    config: &RuntimeConfig,
    default_model: &str,
) -> Result<String, LoomError> {
    config
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .or_else(|| {
            let trimmed = default_model.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .ok_or_else(|| LoomError::config("no model configured and no default model provided"))
}

fn resolve_for_model(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    model: String,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let provider = non_empty(env, &env_keys.provider)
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
                "cannot determine provider for model `{model}`; set `provider` in config or `{}`",
                env_keys.provider
            ))
        })?;

    let base_url = non_empty(env, &env_keys.base_url)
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
    // the catalog output budget instead of the adapter's small constant. Check
    // the effective wire API so custom `anthropic-messages` providers get the
    // same defaulting as the builtin provider name.
    if params.max_tokens.is_none() && is_anthropic_messages_provider(config, &provider) {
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

/// Resolve the configured model with explicit default/env names. `env` is the
/// host's environment lookup; the runtime never reads process state.
pub fn resolve_model(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    default_model: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let model = non_empty(env, &env_keys.model)
        .or_else(|| {
            config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
        })
        .map(Ok)
        .unwrap_or_else(|| default_model_or_error(config, default_model))?;
    resolve_for_model(config, catalog, env_keys, model, env)
}

/// Resolve the configured model while ignoring the model env override.
/// Provider and base-url env overrides still apply.
pub fn resolve_explicit_model(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    default_model: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let model = default_model_or_error(config, default_model)?;
    resolve_for_model(config, catalog, env_keys, model, env)
}

/// Resolve a caller-requested model (for example from a CLI flag). A requested
/// model must exist in the catalog and masks only the model env override; when
/// absent, [`resolve_model`] applies. The resolved model is stored back into
/// `config.model`.
pub fn resolve_requested_model(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    default_model: &str,
    requested_model: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let explicit_requested = requested_model.map(str::trim).filter(|m| !m.is_empty());
    if let Some(requested) = explicit_requested {
        if catalog.get(requested).is_none() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {requested}"),
            )
            .with_retryable(false)
            .with_phase(ErrorPhase::Setup));
        }
        config.model = Some(requested.to_string());
    }
    let resolved = if explicit_requested.is_some() {
        resolve_explicit_model(config, catalog, env_keys, default_model, env)?
    } else {
        resolve_model(config, catalog, env_keys, default_model, env)?
    };
    config.model = Some(resolved.model.clone());
    Ok(resolved)
}

/// Resolve the effective thinking configuration. A top-level `thinking` level
/// overrides `params.thinking`; invalid levels are a config error. When
/// thinking is enabled with a budget and `params.max_tokens` is `Some(n)`, the
/// budget is clamped to at most `n - 1` so the reply still has room (clamped
/// budgets stay at least 1).
pub fn resolved_thinking(config: &RuntimeConfig) -> Result<Option<ThinkingConfig>, LoomError> {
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

/// Resolve a definition model reference (`provider/model` or a bare model id)
/// against the catalog and parent provider. Exposed for hosts that map their
/// own per-agent/child model settings onto [`ResolvedModel`].
pub fn resolve_definition_model(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    parent_provider: &str,
    reference: &str,
) -> Result<ResolvedModel, LoomError> {
    resolve_definition_model_with_providers(config, catalog, parent_provider, reference, &[])
}

/// Like [`resolve_definition_model`], additionally accepting extra known
/// provider names (for example extension-supplied providers).
pub fn resolve_definition_model_with_providers(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    parent_provider: &str,
    reference: &str,
    extra_providers: &[&str],
) -> Result<ResolvedModel, LoomError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(LoomError::config("model reference must not be empty"));
    }
    let (provider, model) = match reference.split_once('/') {
        Some((provider, model)) => {
            let provider = provider.trim();
            let model = model.trim();
            if provider.is_empty() || model.is_empty() {
                return Err(LoomError::config(format!(
                    "invalid model reference `{reference}`; expected `provider/model` or a model id"
                )));
            }
            if !matches!(provider, "anthropic" | "openai" | "openai-responses")
                && !config.providers.contains_key(provider)
                && !extra_providers.contains(&provider)
            {
                return Err(LoomError::config(format!(
                    "unknown provider `{provider}` in model reference `{reference}`"
                )));
            }
            (provider.to_string(), model.to_string())
        }
        None => {
            let provider = parent_provider.trim();
            if provider.is_empty() {
                return Err(LoomError::config(format!(
                    "cannot resolve model `{reference}` without a parent provider"
                )));
            }
            (provider.to_string(), reference.to_string())
        }
    };
    let info: ModelInfo = catalog.get(&model).cloned().ok_or_else(|| {
        LoomError::config(format!("unknown model `{model}` for provider `{provider}`"))
    })?;
    if info.provider != provider {
        return Err(LoomError::config(format!(
            "model `{model}` belongs to provider `{}` not `{provider}`",
            info.provider
        )));
    }
    let mut params = config.params.clone();
    if params.max_tokens.is_none() && is_anthropic_messages_provider(config, &provider) {
        let max_output = info.effective_capabilities().max_output_tokens;
        if max_output > 0 {
            params.max_tokens = Some(u32::try_from(max_output).unwrap_or(u32::MAX));
        }
    }
    params.thinking = resolved_thinking(config)?;
    if let Some(thinking) = &mut params.thinking
        && thinking.enabled
        && let Some(budget) = thinking.budget_tokens
    {
        // Root setup clamps against configured `max_tokens`; a target model
        // with a smaller catalog output limit needs the same clamp so the
        // reply still has room on the target provider.
        let target_max_output = info.effective_capabilities().max_output_tokens;
        let catalog_limit =
            (target_max_output > 0).then(|| u32::try_from(target_max_output).unwrap_or(u32::MAX));
        let limit = match (params.max_tokens, catalog_limit) {
            (Some(max_tokens), Some(catalog)) => Some(max_tokens.min(catalog)),
            (Some(max_tokens), None) => Some(max_tokens),
            (None, Some(catalog)) => Some(catalog),
            (None, None) => None,
        };
        if let Some(limit) = limit {
            let allowed = limit.saturating_sub(1).max(1);
            thinking.budget_tokens = Some(budget.min(allowed).max(1));
        }
    }
    Ok(ResolvedModel {
        model,
        provider,
        base_url: config.base_url.clone().filter(|url| !url.trim().is_empty()),
        params,
        info,
    })
}
