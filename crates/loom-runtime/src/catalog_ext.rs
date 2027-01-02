//! Parsing of extension-contributed `ProviderContribution.catalog_models`
//! entries into [`ModelInfo`].

use loom_core::LoomError;
use loom_providers::{
    CatalogSource, Modality, ModelCapabilities, ModelInfo, PromptCachingMode,
    StructuredOutputSupport, WireApi,
};

use crate::config::{FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS};

/// Parse a single `ProviderContribution.catalog_models` JSON descriptor into a
/// [`ModelInfo`]. Accepts either a full serialized `ModelInfo` or a flat model
/// descriptor (`id`, optional `provider`, `api`, `aliases`, `source`,
/// `context_window`, `max_output_tokens`, modalities, `tool_call`, `reasoning`,
/// `reasoning_levels`, `prompt_caching`, `prompt_caching_mode`,
/// `structured_output`, `pricing`).
pub fn parse_extension_catalog_model(
    provider_name: &str,
    value: &serde_json::Value,
) -> Result<ModelInfo, LoomError> {
    if value.get("declared").is_some() || value.get("effective").is_some() {
        let mut info: ModelInfo = serde_json::from_value(value.clone()).map_err(|error| {
            LoomError::config(format!(
                "invalid extension catalog model for provider `{provider_name}`: {error}"
            ))
        })?;
        if info.provider.trim().is_empty() {
            info.provider = provider_name.to_string();
        }
        if value.get("source").is_none() {
            info.source = CatalogSource::Extension;
        }
        return Ok(info);
    }
    let obj = value.as_object().ok_or_else(|| {
        LoomError::config(format!(
            "extension catalog model for provider `{provider_name}` must be a JSON object"
        ))
    })?;
    let id = obj
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            LoomError::config(format!(
                "extension catalog model for provider `{provider_name}` is missing non-empty `id`"
            ))
        })?
        .to_string();
    let provider = obj
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .unwrap_or(provider_name)
        .to_string();
    let api = obj
        .get("api")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|api| !api.is_empty())
        .map(WireApi::parse);
    let aliases: Vec<String> = match obj.get("aliases") {
        Some(raw) => serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `aliases`: {error}"
            ))
        })?,
        None => Vec::new(),
    };
    let source: CatalogSource = match obj.get("source") {
        Some(raw) => serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `source`: {error}"
            ))
        })?,
        None => CatalogSource::Extension,
    };
    let context_window = obj
        .get("context_window")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(FALLBACK_CONTEXT_WINDOW);
    let max_output_tokens = obj
        .get("max_output_tokens")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or_else(|| FALLBACK_MAX_OUTPUT_TOKENS.min(context_window));
    let input_modalities = match obj.get("input_modalities") {
        Some(raw) => serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `input_modalities`: {error}"
            ))
        })?,
        None if obj
            .get("supports_images")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false) =>
        {
            vec![Modality::Text, Modality::Image]
        }
        None => vec![Modality::Text],
    };
    let output_modalities = match obj.get("output_modalities") {
        Some(raw) => serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `output_modalities`: {error}"
            ))
        })?,
        None => vec![Modality::Text],
    };
    let reasoning_levels: Vec<String> = match obj.get("reasoning_levels") {
        Some(raw) => serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `reasoning_levels`: {error}"
            ))
        })?,
        None => Vec::new(),
    };
    let explicit_caching_mode: Option<PromptCachingMode> = match obj.get("prompt_caching_mode") {
        Some(raw) => Some(serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `prompt_caching_mode`: {error}"
            ))
        })?),
        None => None,
    };
    let bool_caching = obj
        .get("prompt_caching")
        .and_then(serde_json::Value::as_bool);
    let (prompt_caching, prompt_caching_mode) = match (explicit_caching_mode, bool_caching) {
        (Some(mode), _) => (mode != PromptCachingMode::None, mode),
        (None, Some(true)) => (true, PromptCachingMode::Implicit),
        (None, Some(false)) | (None, None) => (false, PromptCachingMode::None),
    };
    let structured_output = match obj.get("structured_output") {
        Some(raw) => serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::config(format!(
                "extension catalog model `{id}` has invalid `structured_output`: {error}"
            ))
        })?,
        None => StructuredOutputSupport::Tool,
    };
    let pricing = match obj.get("pricing") {
        Some(raw) if !raw.is_null() => {
            Some(serde_json::from_value(raw.clone()).map_err(|error| {
                LoomError::config(format!(
                    "extension catalog model `{id}` has invalid `pricing`: {error}"
                ))
            })?)
        }
        _ => None,
    };
    let capabilities = ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities,
        output_modalities,
        tool_call: obj
            .get("tool_call")
            .or_else(|| obj.get("supports_tool_call"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        reasoning: obj
            .get("reasoning")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(!reasoning_levels.is_empty()),
        reasoning_levels,
        prompt_caching,
        prompt_caching_mode,
        structured_output,
        pricing,
    };
    let mut info = ModelInfo::new(id, provider, capabilities)
        .with_aliases(aliases)
        .with_source(source);
    if let Some(api) = api {
        info = info.with_api(api);
    }
    Ok(info)
}

/// Extract all valid `ProviderContribution.catalog_models` entries from an
/// extension contribution set.
pub fn extension_catalog_models_from_contributions(
    contributions: &loom_ext::abi::ExtensionContributionSet,
) -> Vec<ModelInfo> {
    extension_catalog_models_from_metadata(&contributions.metadata_view())
}

/// Extract all valid `catalog_models` entries from a non-executable
/// [`loom_ext::abi::ExtensionMetadataView`].
pub fn extension_catalog_models_from_metadata(
    metadata: &loom_ext::abi::ExtensionMetadataView,
) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    for provider in &metadata.providers {
        for raw in &provider.catalog_models {
            match parse_extension_catalog_model(&provider.name, raw) {
                Ok(info) => models.push(info),
                Err(error) => {
                    tracing::warn!(
                        provider = %provider.name,
                        error = %error,
                        "skipping invalid extension catalog_models entry"
                    );
                }
            }
        }
    }
    models
}
