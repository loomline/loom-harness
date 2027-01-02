//! Model catalog assembly and model resolution.
//!
//! Catalog construction is purely config-driven: a base catalog (the provider
//! builtin catalog or a host-injected one) is seeded with configured provider
//! models, then model overrides and virtual models are applied through a
//! validated overlay. Resolution takes explicit environment key names and an
//! injected lookup so hosts decide which variables (if any) participate.

use loom_core::{ErrorKind, ErrorPhase, LoomError, ModelParams, ThinkingConfig};
use loom_providers::{
    CatalogSource, Modality, ModelCapabilities, ModelCatalog, ModelInfo, PromptCachingMode,
    ProviderConfig, ProviderFactory, StructuredOutputSupport, WireApi,
};

pub use crate::catalog_ext::{
    extension_catalog_models_from_contributions, extension_catalog_models_from_metadata,
    parse_extension_catalog_model,
};
use crate::catalog_overlay::catalog_overlay_for_config;
use crate::config::{
    FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS, ProviderModelConfig, RuntimeConfig,
};

/// Environment variable names a host chooses for model/provider/base-url
/// overrides. The runtime looks them up only through the host-supplied closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvKeys {
    pub model: String,
    pub provider: String,
    pub base_url: String,
    /// Optional provider-scoped fallback env keys for base URL overrides,
    /// consulted only when `base_url` is unset or empty.
    pub provider_base_urls: Vec<(String, String)>,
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
            provider_base_urls: Vec::new(),
        }
    }

    /// Register a provider-specific fallback env key for base URL overrides.
    pub fn with_provider_base_url(
        mut self,
        provider: impl Into<String>,
        env_key: impl Into<String>,
    ) -> Self {
        self.provider_base_urls
            .push((provider.into(), env_key.into()));
        self
    }

    /// Return the effective base URL env key for `provider`, preferring
    /// `self.base_url` whenever it resolves to a non-empty value.
    pub fn base_url_key_for<'a>(
        &'a self,
        provider: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> &'a str {
        if non_empty(env, &self.base_url).is_some() {
            return &self.base_url;
        }
        for (p, key) in &self.provider_base_urls {
            if p == provider && non_empty(env, key).is_some() {
                return key;
            }
        }
        &self.base_url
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
pub(crate) fn fallback_capabilities(
    context_window: usize,
    max_output_tokens: usize,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        reasoning_levels: Vec::new(),
        prompt_caching: false,
        prompt_caching_mode: PromptCachingMode::None,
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
        let mut entry = model.clone();
        if entry.source == CatalogSource::Builtin {
            entry.source = CatalogSource::Extension;
        }
        catalog.insert(entry);
    }
    for (provider_name, settings) in &config.providers {
        let api = settings.effective_api(provider_name);
        for model in &settings.models {
            let capabilities = capabilities_from_provider_model(model);
            catalog.insert(
                ModelInfo::new(model.id.clone(), provider_name.clone(), capabilities)
                    .with_api(api.clone())
                    .with_aliases(model.aliases.iter().cloned())
                    .with_source(CatalogSource::Config),
            );
        }
    }
    catalog
}

fn capabilities_from_provider_model(model: &ProviderModelConfig) -> ModelCapabilities {
    let (prompt_caching, prompt_caching_mode) =
        match (model.prompt_caching_mode, model.prompt_caching) {
            (Some(mode), _) => (mode != PromptCachingMode::None, mode),
            (None, Some(true)) => (true, PromptCachingMode::Implicit),
            (None, Some(false)) | (None, None) => (false, PromptCachingMode::None),
        };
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
        reasoning: model
            .reasoning
            .unwrap_or(!model.reasoning_levels.is_empty()),
        reasoning_levels: model.reasoning_levels.clone(),
        prompt_caching,
        prompt_caching_mode,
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
        || !overlay.remove_keys.is_empty()
        || !overlay.virtual_models.is_empty()
        || !overlay.overrides.is_empty()
    {
        catalog.apply_overlay(&overlay)?;
    }
    Ok(catalog)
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
        if let Some(retention) = settings.cache_retention {
            cfg = cfg.with_cache_retention(retention);
        }
        if let Some(compat) = &explicit_compat {
            cfg = cfg.with_openai_chat_compat(compat);
        }
        if let Some(crate::config::ProviderAuthConfig::Oauth {
            token_url,
            client_id,
            ..
        }) = &settings.auth
        {
            if token_url.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "provider `{name}` oauth auth requires non-empty `token_url`"
                )));
            }
            if client_id.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "provider `{name}` oauth auth requires non-empty `client_id`"
                )));
            }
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

/// Effective wire protocol for `provider` under `config`, checking
/// `[providers.<name>]` before falling back to [`WireApi::from_provider_kind`].
pub(crate) fn effective_provider_api(config: &RuntimeConfig, provider: &str) -> WireApi {
    config.providers.get(provider).map_or_else(
        || WireApi::from_provider_kind(provider),
        |settings| settings.effective_api(provider),
    )
}

/// Whether `provider` resolves to the Anthropic Messages wire protocol under
/// `config` (checking `[providers.<name>]` `api`/`kind` before falling back to
/// the provider name).
pub(crate) fn is_anthropic_messages_provider(config: &RuntimeConfig, provider: &str) -> bool {
    effective_provider_api(config, provider) == WireApi::AnthropicMessages
}

fn is_known_provider(config: &RuntimeConfig, catalog: &ModelCatalog, provider: &str) -> bool {
    matches!(provider, "anthropic" | "openai" | "openai-responses")
        || config.providers.contains_key(provider)
        || catalog.iter().any(|info| info.provider == provider)
}

/// Lookup a model in `catalog` using the composite `(api, provider, model_id)`
/// key derived from `config`. Only falls back to 2-axis `(provider, model_id)`
/// lookup when `provider`'s wire API is not pinned by `config.providers` or a
/// builtin provider name (such as extension-contributed providers whose
/// `WireApi` is carried by their catalog entries).
pub fn lookup_model_for_provider<'a>(
    config: &RuntimeConfig,
    catalog: &'a ModelCatalog,
    provider: &str,
    model: &str,
) -> Option<&'a ModelInfo> {
    let api = effective_provider_api(config, provider);
    if let Some(info) = catalog.get_by_key(&api, Some(provider), model) {
        return Some(info);
    }
    let api_is_pinned = config.providers.contains_key(provider)
        || matches!(
            api,
            WireApi::AnthropicMessages | WireApi::OpenAiChat | WireApi::OpenAiResponses
        );
    if api_is_pinned {
        None
    } else {
        catalog.get_for_provider(provider, model)
    }
}

/// Look up catalog metadata for a bare model id or `provider/model` reference.
///
/// When `reference` carries a known `provider/` prefix (and is not itself a
/// literal catalog id), resolves strictly within that provider (returning
/// `None` for invalid pairs like `anthropic/gpt-4o`). For bare ids, prefers
/// `active_provider` when supplied and owning the model before falling back to
/// `catalog.get`.
pub fn resolve_catalog_model_info<'a>(
    config: &RuntimeConfig,
    catalog: &'a ModelCatalog,
    active_provider: Option<&str>,
    reference: &str,
) -> Option<&'a ModelInfo> {
    let (prefixed_provider, bare_model) = split_model_reference(config, catalog, reference);
    if let Some(provider) = prefixed_provider {
        return lookup_model_for_provider(config, catalog, &provider, &bare_model);
    }
    if let Some(provider) = active_provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        && let Some(info) = lookup_model_for_provider(config, catalog, provider, &bare_model)
    {
        return Some(info);
    }
    catalog.get(&bare_model)
}

fn resolve_info_for_provider(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    provider: &str,
    model: &str,
) -> Option<ModelInfo> {
    let api = effective_provider_api(config, provider);
    lookup_model_for_provider(config, catalog, provider, model)
        .cloned()
        .or_else(|| {
            catalog
                .get_by_key(&api, None, model)
                .or_else(|| catalog.get(model))
                .cloned()
                .map(|mut info| {
                    info.provider = provider.to_string();
                    info.api = Some(api);
                    info
                })
        })
}

/// Refresh `resolved.info` from `catalog` using the same composite lookup and
/// custom-gateway fallback chain as model resolution.
pub(crate) fn refresh_resolved_model_info_always(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    resolved: &mut ResolvedModel,
) {
    if let Some(info) =
        resolve_info_for_provider(config, catalog, &resolved.provider, &resolved.model)
    {
        resolved.info = info;
    }
}

#[cfg(feature = "extensions")]
pub(crate) fn refresh_resolved_model_info(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    resolved: &mut ResolvedModel,
) {
    refresh_resolved_model_info_always(config, catalog, resolved);
}

/// Split an optional `provider/model` reference when `reference` is not itself
/// a literal catalog id and the prefix names a known provider.
pub fn split_model_reference(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    reference: &str,
) -> (Option<String>, String) {
    let trimmed = reference.trim();
    if catalog.get(trimmed).is_none()
        && let Some((provider, model)) = trimmed.split_once('/')
    {
        let provider = provider.trim();
        let model = model.trim();
        if !provider.is_empty() && !model.is_empty() && is_known_provider(config, catalog, provider)
        {
            return (Some(provider.to_string()), model.to_string());
        }
    }
    (None, trimmed.to_string())
}

/// Look up catalog metadata for a bare model id or `provider/model` reference,
/// optionally pinned to an explicit `provider`.
///
/// When `explicit_provider` is `Some`, resolves strictly within that provider
/// (keeping literal slash-containing ids when owned by that provider,
/// normalizing redundant `provider/` prefixes, and rejecting contradictory
/// `other/` prefixes).
pub fn resolve_catalog_model_info_with_provider<'a>(
    config: &RuntimeConfig,
    catalog: &'a ModelCatalog,
    active_provider: Option<&str>,
    reference: &str,
    explicit_provider: Option<&str>,
) -> Option<&'a ModelInfo> {
    if let Some(raw_provider) = explicit_provider {
        let provider = raw_provider.trim();
        if provider.is_empty() {
            return None;
        }
        let trimmed = reference.trim();
        if let Some(info) = lookup_model_for_provider(config, catalog, provider, trimmed) {
            return Some(info);
        }
        let (prefixed_provider, bare_model) = split_model_reference(config, catalog, trimmed);
        if let Some(prefixed) = prefixed_provider {
            if prefixed != provider {
                return None;
            }
            return lookup_model_for_provider(config, catalog, provider, &bare_model);
        }
        return None;
    }
    resolve_catalog_model_info(config, catalog, active_provider, reference)
}

fn prepare_model_switch_config(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    active_provider: Option<&str>,
    requested: &str,
    explicit_provider: Option<&str>,
    require_catalog_entry: bool,
) -> Result<bool, LoomError> {
    if let Some(raw_provider) = explicit_provider {
        let provider = raw_provider.trim();
        if provider.is_empty() {
            return Err(LoomError::config("provider must not be empty"));
        }
        let trimmed = requested.trim();
        let (model_id, exists) = if lookup_model_for_provider(config, catalog, provider, trimmed)
            .is_some()
        {
            (trimmed.to_string(), true)
        } else {
            let (prefixed_provider, bare_model) = split_model_reference(config, catalog, trimmed);
            if let Some(prefixed) = prefixed_provider {
                if prefixed != provider {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "model `{requested}` specifies provider `{prefixed}`, which conflicts with explicit provider `{provider}`"
                        ),
                    ));
                }
                let found =
                    lookup_model_for_provider(config, catalog, provider, &bare_model).is_some();
                (bare_model, found)
            } else {
                (trimmed.to_string(), false)
            }
        };
        if require_catalog_entry && !exists {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {provider}/{model_id}"),
            ));
        }
        config.provider = Some(provider.to_string());
        config.model = Some(model_id);
        return Ok(false);
    }
    let (prefixed_provider, bare_model) = split_model_reference(config, catalog, requested);
    if let Some(provider) = prefixed_provider {
        if require_catalog_entry
            && lookup_model_for_provider(config, catalog, &provider, &bare_model).is_none()
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {requested}"),
            ));
        }
        config.provider = Some(provider);
        config.model = Some(requested.trim().to_string());
        return Ok(true);
    }
    let exists_in_catalog = catalog.get(&bare_model).is_some();
    if require_catalog_entry && !exists_in_catalog {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown model: {requested}"),
        ));
    }
    if exists_in_catalog {
        let preferred_provider = active_provider
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .or_else(|| {
                config
                    .provider
                    .as_deref()
                    .map(str::trim)
                    .filter(|provider| !provider.is_empty())
            });
        if let Some(provider) = preferred_provider
            && lookup_model_for_provider(config, catalog, provider, &bare_model).is_some()
        {
            config.provider = Some(provider.to_string());
        } else {
            config.provider = None;
        }
    }
    config.model = Some(bare_model);
    Ok(false)
}

pub(crate) struct SwitchModelRequest<'a> {
    pub(crate) config: &'a mut RuntimeConfig,
    pub(crate) catalog: &'a ModelCatalog,
    pub(crate) env_keys: &'a EnvKeys,
    pub(crate) active_provider: Option<&'a str>,
    pub(crate) requested: &'a str,
    pub(crate) explicit_provider: Option<&'a str>,
    pub(crate) require_catalog_entry: bool,
    pub(crate) env: &'a dyn Fn(&str) -> Option<String>,
}

/// Resolve an explicit runtime model switch (`switch_model` / `set_model`)
/// with an optional explicit `provider`.
/// Preserves `provider/model` prefixes and active-provider ownership for bare
/// sibling switches, while ignoring startup model/provider env vars so they
/// cannot hijack an explicit switch target (only `env_keys.base_url` applies).
pub(crate) fn resolve_switched_model_with_provider(
    req: SwitchModelRequest<'_>,
) -> Result<ResolvedModel, LoomError> {
    let SwitchModelRequest {
        config,
        catalog,
        env_keys,
        active_provider,
        requested,
        explicit_provider,
        require_catalog_entry,
        env,
    } = req;
    if requested.trim().is_empty() {
        return Err(LoomError::config("model must not be empty"));
    }
    let had_prefix = prepare_model_switch_config(
        config,
        catalog,
        active_provider,
        requested,
        explicit_provider,
        require_catalog_entry,
    )?;
    let mut switch_env_keys = EnvKeys::new("", "", env_keys.base_url.clone());
    switch_env_keys.provider_base_urls = env_keys.provider_base_urls.clone();
    let model = config
        .model
        .clone()
        .unwrap_or_else(|| requested.trim().to_string());
    let resolved =
        resolve_for_model_inner(config, catalog, &switch_env_keys, model, env, had_prefix)?;
    config.model = Some(resolved.model.clone());
    config.provider = Some(resolved.provider.clone());
    Ok(resolved)
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn resolve_switched_model(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    active_provider: Option<&str>,
    requested: &str,
    require_catalog_entry: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    resolve_switched_model_with_provider(SwitchModelRequest {
        config,
        catalog,
        env_keys,
        active_provider,
        requested,
        explicit_provider: None,
        require_catalog_entry,
        env,
    })
}

/// Map a recorded persisted `ModelChange` onto a resumed config so callers
/// that do not request an explicit model continue with the last active model.
/// Validates persisted `(provider, model)` pairs against the composite catalog
/// so stale or mismatched providers are not blindly restored.
pub fn apply_persisted_model(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    session: &loom_session::Session,
) -> bool {
    let Some((raw_model, persisted_provider)) = session.current_path().ok().and_then(|path| {
        path.iter().rev().find_map(|entry| match &entry.kind {
            loom_session::EntryKind::ModelChange { model, provider } => {
                Some((model.clone(), provider.clone()))
            }
            _ => None,
        })
    }) else {
        return false;
    };
    let trimmed_provider = persisted_provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    if let Some(provider) = trimmed_provider {
        let (prefixed_provider, bare_model) = split_model_reference(config, catalog, &raw_model);
        let model_id = if prefixed_provider.as_deref() == Some(provider) {
            bare_model
        } else {
            raw_model.trim().to_string()
        };
        if lookup_model_for_provider(config, catalog, provider, &model_id).is_some() {
            config.model = Some(model_id);
            config.provider = Some(provider.to_string());
            return true;
        }
        return false;
    }
    let (prefixed_provider, bare_model) = split_model_reference(config, catalog, &raw_model);
    match prefixed_provider {
        Some(provider) => {
            if lookup_model_for_provider(config, catalog, &provider, &bare_model).is_some() {
                config.model = Some(bare_model);
                config.provider = Some(provider);
                true
            } else {
                false
            }
        }
        None => {
            if catalog.get(&bare_model).is_some() {
                config.model = Some(bare_model);
                config.provider = None;
                true
            } else {
                false
            }
        }
    }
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

fn resolve_for_model_inner(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    model: String,
    env: &dyn Fn(&str) -> Option<String>,
    allow_prefix_provider_override: bool,
) -> Result<ResolvedModel, LoomError> {
    let explicit_provider = non_empty(env, &env_keys.provider).or_else(|| {
        config
            .provider
            .clone()
            .filter(|provider| !provider.trim().is_empty())
    });
    let (prefixed_provider, bare_model) = split_model_reference(config, catalog, &model);
    let (provider, model) = if allow_prefix_provider_override
        && let Some(prefixed) = prefixed_provider
    {
        (prefixed, bare_model)
    } else if let Some(explicit) = explicit_provider {
        // When an explicit provider is already configured (for example a
        // gateway like `openrouter` using slash-containing upstream ids such
        // as `openai/gpt-4o`), keep the literal model id unless the prefix
        // redundantly repeats that same provider for a catalog-known model.
        if prefixed_provider.as_deref() == Some(explicit.as_str())
            && lookup_model_for_provider(config, catalog, &explicit, &bare_model).is_some()
        {
            (explicit, bare_model)
        } else {
            (explicit, model.trim().to_string())
        }
    } else if let Some(prefixed) = prefixed_provider {
        (prefixed, bare_model)
    } else {
        let inferred = catalog
            .get(&model)
            .map(|info| info.provider.clone())
            .or_else(|| infer_provider_from_id(&model))
            .ok_or_else(|| {
                LoomError::config(format!(
                    "cannot determine provider for model `{model}`; set `provider` in config or `{}`",
                    env_keys.provider
                ))
            })?;
        (inferred, model)
    };

    let base_url_key = env_keys.base_url_key_for(&provider, env);
    let base_url = non_empty(env, base_url_key)
        .or_else(|| config.base_url.clone().filter(|url| !url.trim().is_empty()));

    let api = effective_provider_api(config, &provider);
    let info = resolve_info_for_provider(config, catalog, &provider, &model).unwrap_or_else(|| {
        ModelInfo::new(
            model.clone(),
            provider.clone(),
            fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
        )
        .with_api(api)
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
    resolve_for_model_inner(config, catalog, env_keys, model, env, false)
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
    resolve_for_model_inner(config, catalog, env_keys, model, env, false)
}

/// Resolve a caller-requested model (for example from a CLI flag). A requested
/// model must exist in the catalog and masks only the model env override; when
/// absent, [`resolve_model`] applies. The resolved model is stored back into
/// `config.model`, and `config.provider` is populated when resolved from a
/// `provider/model` prefix or when previously unset.
pub fn resolve_requested_model(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    env_keys: &EnvKeys,
    default_model: &str,
    requested_model: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let explicit_requested = requested_model.map(str::trim).filter(|m| !m.is_empty());
    let mut requested_had_prefix = false;
    if let Some(requested) = explicit_requested {
        let (prefixed_provider, bare_model) = split_model_reference(config, catalog, requested);
        let found = match prefixed_provider.as_deref() {
            Some(provider) => {
                requested_had_prefix = true;
                lookup_model_for_provider(config, catalog, provider, &bare_model).is_some()
            }
            None => catalog.get(&bare_model).is_some(),
        };
        if !found {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {requested}"),
            )
            .with_retryable(false)
            .with_phase(ErrorPhase::Setup));
        }
        config.model = Some(requested.to_string());
    }
    let resolved = if let Some(requested) = explicit_requested {
        resolve_for_model_inner(
            config,
            catalog,
            env_keys,
            requested.to_string(),
            env,
            requested_had_prefix,
        )?
    } else {
        resolve_model(config, catalog, env_keys, default_model, env)?
    };
    config.model = Some(resolved.model.clone());
    config.provider = Some(resolved.provider.clone());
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
    let info: ModelInfo = lookup_model_for_provider(config, catalog, &provider, &model)
        .cloned()
        .ok_or_else(|| {
            if let Some(other) = catalog.get(&model) {
                LoomError::config(format!(
                    "model `{model}` belongs to provider `{}` not `{provider}`",
                    other.provider
                ))
            } else {
                LoomError::config(format!("unknown model `{model}` for provider `{provider}`"))
            }
        })?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_keys_base_url_key_for_prefers_primary_then_matching_provider_fallback() {
        let keys = EnvKeys::new("APP_MODEL", "APP_PROVIDER", "APP_BASE_URL")
            .with_provider_base_url("anthropic", "ANTHROPIC_BASE_URL");

        let fallback_only = |k: &str| match k {
            "ANTHROPIC_BASE_URL" => Some("https://compat.example.test".to_string()),
            _ => None,
        };
        assert_eq!(
            keys.base_url_key_for("anthropic", &fallback_only),
            "ANTHROPIC_BASE_URL"
        );
        assert_eq!(
            keys.base_url_key_for("openai", &fallback_only),
            "APP_BASE_URL"
        );

        let both_set = |k: &str| match k {
            "APP_BASE_URL" => Some("https://primary.example.test".to_string()),
            "ANTHROPIC_BASE_URL" => Some("https://compat.example.test".to_string()),
            _ => None,
        };
        assert_eq!(
            keys.base_url_key_for("anthropic", &both_set),
            "APP_BASE_URL"
        );

        let primary_blank = |k: &str| match k {
            "APP_BASE_URL" => Some("   ".to_string()),
            "ANTHROPIC_BASE_URL" => Some("https://compat.example.test".to_string()),
            _ => None,
        };
        assert_eq!(
            keys.base_url_key_for("anthropic", &primary_blank),
            "ANTHROPIC_BASE_URL"
        );
    }
}
