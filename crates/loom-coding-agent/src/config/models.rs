//! Model catalog assembly, resolution, provider construction, selection hooks,
//! and request header bridges.
//!
//! Catalog, resolution, and provider construction delegate to `loom-runtime`
//! with coding-agent defaults (`claude-sonnet-4-5` and `LOOM_*` env keys);
//! selection hook bridging and coding-specific catalog filters stay here.

use std::sync::Arc;

use loom_core::{LoomError, ModelProvider, ThinkingConfig};
use loom_providers::{ApiKeyStore, ModelCatalog, RequestHeaderHook};
use loom_resources::ResourceFilterSet;
use loom_runtime::{EnvKeys, ProviderBuildOptions};

pub(crate) use loom_runtime::fallback_model_info;
pub use loom_runtime::{RequestHeaderBridge, ResolvedModel, infer_provider_from_id};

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

struct FnApiKeyStore<'a>(&'a (dyn Fn(&str) -> Option<String> + Sync));

impl ApiKeyStore for FnApiKeyStore<'_> {
    fn get(&self, key: &str) -> Option<String> {
        (self.0)(key)
    }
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
    build_runtime_provider(config, resolved, keys, &|key| keys.get(key), header_hook)
}

/// Testable provider constructor with an injected environment lookup.
pub fn build_provider_with_env(
    config: &Config,
    resolved: &ResolvedModel,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    let keys = FnApiKeyStore(env);
    build_runtime_provider(config, resolved, &keys, env, None)
}

fn build_runtime_provider(
    config: &Config,
    resolved: &ResolvedModel,
    keys: &dyn ApiKeyStore,
    env: &dyn Fn(&str) -> Option<String>,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    let runtime = config.runtime_config();
    let options = ProviderBuildOptions::new(keys, env)
        .with_header_hook(header_hook)
        .with_base_url_env_key("LOOM_BASE_URL");
    loom_runtime::build_provider(&runtime, resolved, options)
}
