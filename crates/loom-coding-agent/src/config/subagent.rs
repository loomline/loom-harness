use loom_core::LoomError;
use loom_providers::{ModelCatalog, ModelInfo, ProviderFactory, WireApi};
use loom_subagent::{SubagentDefinition, SubagentRegistry};

use super::{Config, ResolvedModel, build_catalog_with_base, resolved_thinking};

fn definition_config_error(name: &str, error: LoomError) -> LoomError {
    LoomError::config(format!(
        "invalid subagent definition `{name}`: {}",
        error.message
    ))
}

fn is_known_provider(config: &Config, provider: &str) -> bool {
    matches!(provider, "anthropic" | "openai" | "openai-responses")
        || config.providers.contains_key(provider)
}

/// Resolve a definition's `model` reference. An explicit `provider/model`
/// names a builtin or configured provider; a bare model id inherits the parent
/// provider. In both cases the model must exist in the catalog under that
/// provider so typos fail closed at config and session load.
pub fn resolve_subagent_model(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    reference: &str,
) -> Result<ResolvedModel, LoomError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(LoomError::config("subagent model must not be empty"));
    }
    let (provider, model) = match reference.split_once('/') {
        Some((provider, model)) => {
            let provider = provider.trim();
            let model = model.trim();
            if provider.is_empty() || model.is_empty() {
                return Err(LoomError::config(format!(
                    "invalid subagent model `{reference}`; expected `provider/model` or a model id"
                )));
            }
            if !is_known_provider(config, provider) {
                return Err(LoomError::config(format!(
                    "unknown provider `{provider}` for subagent model `{reference}`"
                )));
            }
            (provider.to_string(), model.to_string())
        }
        None => {
            let provider = parent_provider.trim();
            if provider.is_empty() {
                return Err(LoomError::config(format!(
                    "cannot resolve subagent model `{reference}` without a parent provider"
                )));
            }
            (provider.to_string(), reference.to_string())
        }
    };
    let info: ModelInfo = catalog.get(&model).cloned().ok_or_else(|| {
        LoomError::config(format!(
            "unknown model `{model}` for subagent provider `{provider}`"
        ))
    })?;
    if info.provider != provider {
        return Err(LoomError::config(format!(
            "model `{model}` belongs to provider `{}` not `{provider}`",
            info.provider
        )));
    }
    let mut params = config.params.clone();
    let api = config.providers.get(&provider).map_or_else(
        || WireApi::from_provider_kind(&provider),
        |settings| settings.effective_api(&provider),
    );
    if params.max_tokens.is_none() && api == WireApi::AnthropicMessages {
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

pub(crate) fn resolve_definition_model(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    definition: &SubagentDefinition,
) -> Result<Option<ResolvedModel>, LoomError> {
    definition
        .model
        .as_deref()
        .map(|reference| resolve_subagent_model(config, catalog, parent_provider, reference))
        .transpose()
}

pub fn validate_subagent_config(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
) -> Result<(), LoomError> {
    config.subagent.validate()?;
    for (name, definition_config) in &config.subagents {
        let definition = definition_config.to_definition(name);
        definition
            .validate()
            .map_err(|error| definition_config_error(name, error))?;
        resolve_definition_model(config, catalog, parent_provider, &definition)
            .map_err(|error| definition_config_error(name, error))?;
    }
    Ok(())
}

/// Config-file load validation. The parent provider is not final here (env and
/// CLI flags can override it later), so bare model ids only check catalog
/// existence; provider-ownership checks run when the session resolves its real
/// parent provider via [`validate_subagent_config`].
pub(crate) fn validate_loaded_config_with_factory(
    config: &Config,
    factory: &ProviderFactory,
) -> Result<(), LoomError> {
    let catalog = build_catalog_with_base(config, factory.builtin_catalog());
    config.subagent.validate()?;
    for (name, definition_config) in &config.subagents {
        let definition = definition_config.to_definition(name);
        definition
            .validate()
            .map_err(|error| definition_config_error(name, error))?;
        let Some(reference) = definition.model.as_deref() else {
            continue;
        };
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(definition_config_error(
                name,
                LoomError::config("subagent model must not be empty"),
            ));
        }
        if reference.contains('/') {
            resolve_subagent_model(config, &catalog, "", reference)
                .map_err(|error| definition_config_error(name, error))?;
        } else if catalog.get(reference).is_none() {
            return Err(definition_config_error(
                name,
                LoomError::config(format!(
                    "unknown model `{reference}` for subagent definition `{name}`"
                )),
            ));
        }
    }
    Ok(())
}

pub(crate) fn build_subagent_registry(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    extension_definitions: &[SubagentDefinition],
) -> Result<SubagentRegistry, LoomError> {
    validate_subagent_config(config, catalog, parent_provider)?;
    for definition in extension_definitions {
        definition
            .validate()
            .map_err(|error| definition_config_error(&definition.name, error))?;
        resolve_definition_model(config, catalog, parent_provider, definition)
            .map_err(|error| definition_config_error(&definition.name, error))?;
    }
    let default_timeout = config.subagent.resolved_timeout_ms();
    let disabled = config.disabled_builtins();
    let mut registry = SubagentRegistry::new();
    if !disabled.is_subagent("default") {
        let mut default = SubagentDefinition::default();
        default.timeout_ms = default.timeout_ms.or(default_timeout);
        registry
            .insert(default)
            .map_err(|error| definition_config_error("default", error))?;
    }
    // Extension definitions sit between built-ins and config so a same-named
    // config definition still wins while scripts can replace `default`.
    for definition in extension_definitions {
        let mut definition = definition.clone();
        definition.timeout_ms = definition.timeout_ms.or(default_timeout);
        registry
            .insert(definition)
            .map_err(|error| definition_config_error("extension", error))?;
    }
    for (name, definition_config) in &config.subagents {
        let mut definition = definition_config.to_definition(name);
        definition.timeout_ms = definition.timeout_ms.or(default_timeout);
        registry
            .insert(definition)
            .map_err(|error| definition_config_error(name, error))?;
    }
    Ok(registry)
}
