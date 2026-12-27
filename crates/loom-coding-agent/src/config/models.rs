//! Model catalog assembly, resolution, provider construction, selection hooks,
//! and request header bridges.
//!
//! Catalog, resolution, and provider construction delegate to `loom-runtime`
//! with coding-agent defaults (`claude-sonnet-4-5` and `LOOM_*` env keys);
//! selection hook bridging and coding-specific catalog filters stay here.

use std::sync::Arc;

use loom_core::{LoomError, ModelProvider, ThinkingConfig};
use loom_providers::ModelCatalog;
use loom_resources::ResourceFilterSet;
use loom_runtime::EnvKeys;

pub use loom_providers::ProviderFactory;
pub(crate) use loom_runtime::fallback_model_info;
pub use loom_runtime::{
    ProviderBuildRequest, RequestHeaderBridge, ResolvedModel, infer_provider_from_id,
};

use super::{Config, DEFAULT_MODEL};

/// Parses `[resources] filters` into a reusable filter set; invalid rules are
/// configuration errors so a typo never silently hides resources.
pub fn resource_filters(config: &Config) -> Result<ResourceFilterSet, LoomError> {
    ResourceFilterSet::parse(config.resources.filters.iter().map(String::as_str)).map_err(|error| {
        LoomError::config(format!("invalid `[resources] filters`: {}", error.message))
    })
}

/// Builtin catalog plus configured provider models and `config.models`
/// entries (virtual models via `base_model`, and capability overrides) applied
/// through a validated overlay.
pub fn build_catalog(config: &Config) -> ModelCatalog {
    loom_runtime::build_catalog(&config.runtime_config())
}

/// Builds a catalog starting from a host-injected base instead of the builtin
/// catalog, then layers config provider models, overrides, and virtual models
/// on top exactly like [`build_catalog`].
pub fn build_catalog_with_base(config: &Config, base: ModelCatalog) -> ModelCatalog {
    loom_runtime::build_catalog_with_base(&config.runtime_config(), base)
}

/// Validated catalog build used by hosts that need errors for an invalid
/// `base_model` reference.
pub fn try_build_catalog(config: &Config) -> Result<ModelCatalog, LoomError> {
    loom_runtime::try_build_catalog(&config.runtime_config())
}

/// Validated catalog build over an injected base catalog.
pub fn try_build_catalog_with_base(
    config: &Config,
    base: ModelCatalog,
) -> Result<ModelCatalog, LoomError> {
    loom_runtime::try_build_catalog_with_base(&config.runtime_config(), base)
}

/// Testable resolver with an injected env lookup.
pub fn resolve_model_with_env(
    config: &Config,
    catalog: &ModelCatalog,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let runtime = config.runtime_config();
    loom_runtime::resolve_model(
        &runtime,
        catalog,
        &EnvKeys::new("LOOM_MODEL", "LOOM_PROVIDER", "LOOM_BASE_URL"),
        DEFAULT_MODEL,
        env,
    )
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
    loom_runtime::resolved_thinking(&config.runtime_config())
}

fn resolve_base_url_env_key(provider: &str, request: &ProviderBuildRequest<'_>) -> &'static str {
    if provider == "anthropic"
        && request.env_value("LOOM_BASE_URL").is_none()
        && request.env_value("ANTHROPIC_BASE_URL").is_some()
    {
        "ANTHROPIC_BASE_URL"
    } else {
        "LOOM_BASE_URL"
    }
}

/// Build a provider from `config` and `resolved` using the supplied build
/// request. Defaults `base_url_env_key` to `LOOM_BASE_URL`, falling back to
/// `ANTHROPIC_BASE_URL` for the `anthropic` provider when `LOOM_BASE_URL` is
/// unset or empty.
pub fn build_provider(
    config: &Config,
    resolved: &ResolvedModel,
    request: ProviderBuildRequest<'_>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    let runtime = config.runtime_config();
    let request = if request.base_url_env_key().is_none() {
        let key = resolve_base_url_env_key(&resolved.provider, &request);
        request.with_base_url_env_key(key)
    } else {
        request
    };
    loom_runtime::build_provider(&runtime, resolved, request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_env_key_prefers_loom_and_falls_back_for_anthropic_only() {
        let env_anthropic_only = |key: &str| match key {
            "ANTHROPIC_BASE_URL" => Some("https://compat.example.test/coding".to_string()),
            _ => None,
        };
        let req = ProviderBuildRequest::from_env_fn(&env_anthropic_only);
        assert_eq!(
            resolve_base_url_env_key("anthropic", &req),
            "ANTHROPIC_BASE_URL"
        );
        assert_eq!(resolve_base_url_env_key("openai", &req), "LOOM_BASE_URL");

        let env_both = |key: &str| match key {
            "LOOM_BASE_URL" => Some("https://loom.example.test".to_string()),
            "ANTHROPIC_BASE_URL" => Some("https://compat.example.test/coding".to_string()),
            _ => None,
        };
        let req = ProviderBuildRequest::from_env_fn(&env_both);
        assert_eq!(resolve_base_url_env_key("anthropic", &req), "LOOM_BASE_URL");

        let env_empty_loom = |key: &str| match key {
            "LOOM_BASE_URL" => Some("   ".to_string()),
            "ANTHROPIC_BASE_URL" => Some("https://compat.example.test/coding".to_string()),
            _ => None,
        };
        let req = ProviderBuildRequest::from_env_fn(&env_empty_loom);
        assert_eq!(
            resolve_base_url_env_key("anthropic", &req),
            "ANTHROPIC_BASE_URL"
        );
    }
}
