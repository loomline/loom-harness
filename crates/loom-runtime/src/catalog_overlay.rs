//! Config-to-overlay translation for `[models.<id>]` overrides and virtual
//! model definitions.
//!
//! Preserves composite `(api, provider, model_id)` catalog identities across
//! bare, `provider = "..."`, and `"provider/model"` config syntax, including
//! mixed-syntax chained virtual `base_model` references.

use loom_core::LoomError;
use loom_providers::{
    Modality, ModelCapabilities, ModelCatalog, ModelCatalogOverlay, ModelInfo,
    ModelOverride as CatalogModelOverride, VirtualModelDefinition, WireApi,
};

use crate::catalog::{
    fallback_capabilities, infer_provider_from_id, lookup_model_for_provider, split_model_reference,
};
use crate::config::{
    FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS, ModelOverride, RuntimeConfig,
};

pub(crate) fn catalog_overlay_for_config(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
) -> Result<ModelCatalogOverlay, LoomError> {
    let mut overlay = ModelCatalogOverlay::default();
    let mut defined: Vec<(String, usize)> = Vec::new();
    for (raw_key, item) in &config.models {
        if item.base_model.is_some() {
            define_virtual_model(
                raw_key,
                config,
                catalog,
                &mut overlay.virtual_models,
                &mut defined,
                &mut Vec::new(),
            )?;
            continue;
        }
        let (explicit_provider, target_id) =
            parse_config_model_target(raw_key, item, config, catalog);
        if let Some(provider) = explicit_provider {
            if let Some(existing) =
                lookup_model_for_provider(config, catalog, &provider, &target_id)
            {
                overlay.overrides.push(existing_override(
                    &target_id,
                    Some(existing.effective_api()),
                    Some(existing.provider.clone()),
                    item,
                    existing,
                )?);
            } else {
                define_virtual_model(
                    raw_key,
                    config,
                    catalog,
                    &mut overlay.virtual_models,
                    &mut defined,
                    &mut Vec::new(),
                )?;
            }
        } else {
            let matches: Vec<&ModelInfo> = catalog
                .iter()
                .filter(|model| model.id == target_id)
                .collect();
            if matches.is_empty() {
                define_virtual_model(
                    raw_key,
                    config,
                    catalog,
                    &mut overlay.virtual_models,
                    &mut defined,
                    &mut Vec::new(),
                )?;
            } else {
                for existing in matches {
                    overlay.overrides.push(existing_override(
                        &target_id,
                        Some(existing.effective_api()),
                        Some(existing.provider.clone()),
                        item,
                        existing,
                    )?);
                }
            }
        }
    }
    Ok(overlay)
}

fn parse_config_model_target(
    raw_key: &str,
    item: &ModelOverride,
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
) -> (Option<String>, String) {
    let item_provider = item
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(str::to_string);
    if item_provider.is_none() {
        return split_model_reference(config, catalog, raw_key);
    }
    if catalog.get(raw_key.trim()).is_none()
        && let Some((prefix, rest)) = raw_key.trim().split_once('/')
    {
        let prefix = prefix.trim();
        let rest = rest.trim();
        if !rest.is_empty() && item_provider.as_deref() == Some(prefix) {
            return (item_provider, rest.to_string());
        }
    }
    (item_provider, raw_key.trim().to_string())
}

fn find_config_virtual_key(
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    explicit_provider: Option<&str>,
    base: &str,
) -> Option<String> {
    if config.models.contains_key(base) {
        return Some(base.to_string());
    }
    let (prefixed_provider, bare_base) = split_model_reference(config, catalog, base);
    let wanted_provider = prefixed_provider.as_deref().or(explicit_provider);
    for (key, cfg_item) in &config.models {
        let (cfg_provider, cfg_id) = parse_config_model_target(key, cfg_item, config, catalog);
        if cfg_id != bare_base {
            continue;
        }
        let provider_matches = match (wanted_provider, cfg_provider.as_deref()) {
            (Some(wanted), Some(found)) => wanted == found,
            (None, _) => true,
            (Some(_), None) => false,
        };
        if provider_matches {
            return Some(key.clone());
        }
    }
    None
}

fn define_virtual_model(
    id: &str,
    config: &RuntimeConfig,
    catalog: &ModelCatalog,
    virtuals: &mut Vec<VirtualModelDefinition>,
    defined: &mut Vec<(String, usize)>,
    visiting: &mut Vec<String>,
) -> Result<(), LoomError> {
    if defined.iter().any(|(existing, _)| existing == id) {
        return Ok(());
    }
    if visiting.iter().any(|active| active == id) {
        return Err(LoomError::config(format!("model `{id}` base_model cycle")));
    }
    let Some(item) = config.models.get(id) else {
        return Err(LoomError::config(format!("model `{id}` is not configured")));
    };
    let (explicit_provider, target_id) = parse_config_model_target(id, item, config, catalog);
    visiting.push(id.to_string());
    let base_info = match &item.base_model {
        Some(base_model) => {
            let base = base_model.trim();
            if base.is_empty() {
                return Err(LoomError::config(format!(
                    "model `{id}` base_model must not be empty"
                )));
            }
            if let Some(info) =
                resolve_config_base_model(config, catalog, explicit_provider.as_deref(), base)
            {
                Some(info.clone())
            } else if let Some(base_key) =
                find_config_virtual_key(config, catalog, explicit_provider.as_deref(), base)
            {
                define_virtual_model(&base_key, config, catalog, virtuals, defined, visiting)?;
                defined
                    .iter()
                    .find(|(key, _)| key == &base_key)
                    .map(|(_, index)| &virtuals[*index])
                    .map(|virtual_model| {
                        let mut info = ModelInfo::new(
                            virtual_model.id.clone(),
                            virtual_model.provider.clone(),
                            virtual_model.capabilities.clone(),
                        );
                        if let Some(api) = &virtual_model.api {
                            info = info.with_api(api.clone());
                        }
                        info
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
    let provider = explicit_provider
        .or_else(|| base_info.as_ref().map(|base| base.provider.clone()))
        .or_else(|| infer_provider_from_id(&target_id))
        .unwrap_or_else(|| "unknown".to_string());
    let api = config
        .providers
        .get(&provider)
        .map(|settings| settings.effective_api(&provider))
        .or_else(|| {
            base_info
                .as_ref()
                .filter(|base| base.provider == provider)
                .and_then(|base| base.api.clone())
        })
        .or_else(|| {
            matches!(
                provider.as_str(),
                "anthropic" | "openai" | "openai-responses"
            )
            .then(|| WireApi::from_provider_kind(&provider))
        });
    let index = virtuals.len();
    virtuals.push(VirtualModelDefinition {
        id: target_id,
        provider,
        api,
        base_model: item.base_model.clone(),
        capabilities,
    });
    defined.push((id.to_string(), index));
    Ok(())
}

fn resolve_config_base_model<'a>(
    config: &RuntimeConfig,
    catalog: &'a ModelCatalog,
    explicit_provider: Option<&str>,
    base: &str,
) -> Option<&'a ModelInfo> {
    if let Some(provider) = explicit_provider
        && let Some(info) = lookup_model_for_provider(config, catalog, provider, base)
    {
        return Some(info);
    }
    let (prefixed_provider, bare_base) = split_model_reference(config, catalog, base);
    if let Some(provider) = prefixed_provider {
        return lookup_model_for_provider(config, catalog, &provider, &bare_base);
    }
    catalog.get(base)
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
        if !prompt_caching {
            capabilities.prompt_caching_mode = loom_providers::PromptCachingMode::None;
        } else if capabilities.prompt_caching_mode == loom_providers::PromptCachingMode::None {
            capabilities.prompt_caching_mode = loom_providers::PromptCachingMode::Implicit;
        }
    }
    if let Some(pricing) = &item.pricing {
        capabilities.pricing = Some(pricing.clone());
    }
}

fn existing_override(
    id: &str,
    api: Option<WireApi>,
    provider: Option<String>,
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
        api,
        provider: provider.or_else(|| item.provider.clone()),
        declared: (declared != existing.declared).then_some(declared),
        effective: (effective != existing.effective).then_some(effective),
    })
}
