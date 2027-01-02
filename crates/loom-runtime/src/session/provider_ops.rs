//! Runtime session operations for provider auth/refresh, token counting, and
//! remote catalog refresh.

use std::sync::Arc;

use loom_core::{LoomError, ModelRequest};
use loom_providers::{
    AuthProvider, CatalogRefreshOutcome, CatalogSource, CredentialRefreshMiddleware, ModelCatalog,
    TokenEstimate,
};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
use crate::middleware::{MiddlewareLayer, MiddlewareSlot};
use crate::provider::{ProviderBuildRequest, ProviderWithAuth};
use crate::services::SessionServices;

use super::RuntimeHooks;
use super::RuntimeSession;

/// Select an extension-provided provider matching the resolved provider name,
/// else build one from config with injected auth, OAuth store, headers,
/// timeouts, and header hooks. Returns the paired [`AuthProvider`] handle when
/// available so `CredentialRefreshMiddleware` shares the same refresh state.
pub(crate) fn select_provider_with_auth(
    services: &SessionServices,
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    #[cfg(feature = "extensions")] composite_host: Option<
        &Arc<loom_ext_host::CompositeExtensionHost>,
    >,
    hooks: &RuntimeHooks,
) -> Result<ProviderWithAuth, LoomError> {
    #[cfg(feature = "extensions")]
    let scoped = composite_host.and_then(|host| {
        host.metadata().has_provider(&resolved.provider).then(|| {
            host.scoped_contributions_guarded(loom_ext::abi::AbiExecutionScope::root(
                "provider_select",
            ))
        })
    });
    select_provider_with_contributions_and_auth(
        services,
        config,
        resolved,
        #[cfg(feature = "extensions")]
        scoped
            .as_ref()
            .map(loom_ext_host::ScopedContributions::contributions),
        hooks,
    )
}

pub(crate) fn select_provider_with_contributions_and_auth(
    services: &SessionServices,
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    #[cfg(feature = "extensions")] contributions: Option<&loom_ext::abi::ExtensionContributionSet>,
    hooks: &RuntimeHooks,
) -> Result<ProviderWithAuth, LoomError> {
    #[cfg(feature = "extensions")]
    if let Some(contributions) = contributions
        && let Some(entry) = contributions
            .providers()
            .find(|provider| provider.name == resolved.provider)
    {
        return Ok((Arc::clone(&entry.provider), services.provider_auth()));
    }
    if let Some(policy) = &hooks.lifecycle.provider_policy {
        policy(resolved)?;
    }
    let keys = services.api_key_store();
    let header_hook = services.header_hook();
    let mut response_observers = Vec::new();
    if let Some(observer) = services.response_observer() {
        response_observers.push(observer);
    }
    let base_url_key = hooks
        .lifecycle
        .env_keys
        .as_ref()
        .map(|env_keys| env_keys.base_url_key_for(&resolved.provider, &|k| keys.get(k)));
    let request = ProviderBuildRequest::from_keys(keys.as_ref())
        .with_header_hook(Some(header_hook))
        .with_base_url_env_key_opt(base_url_key)
        .with_factory(services.provider_factory())
        .with_oauth_store_opt(services.provider_oauth_store())
        .with_response_observers(response_observers);
    let (provider, built_auth) = crate::provider::build_or_unconfigured_provider_with_auth(
        config,
        resolved,
        request,
        services.allow_unconfigured_provider(),
        services.unconfigured_provider_message(),
    )?;
    Ok((provider, built_auth.or_else(|| services.provider_auth())))
}

/// Push `credential_refresh` immediately inside `retry` (same C1 `Retry` slot)
/// when an [`AuthProvider`] is attached and not disabled.
pub(crate) fn maybe_push_credential_refresh_layer(
    layers: &mut Vec<MiddlewareLayer>,
    config: &RuntimeConfig,
    provider_auth: Option<&Arc<dyn AuthProvider>>,
) {
    if let Some(auth) = provider_auth
        && !config.is_middleware_disabled(loom_providers::CREDENTIAL_REFRESH_MIDDLEWARE_NAME)
    {
        layers.push(MiddlewareLayer::new(
            MiddlewareSlot::Retry,
            loom_providers::CREDENTIAL_REFRESH_MIDDLEWARE_NAME,
            Arc::new(CredentialRefreshMiddleware::new(Arc::clone(auth))),
        ));
    }
}

impl RuntimeSession {
    /// Count input tokens for `request` against the active resolved model
    /// using the injected [`crate::TokenCounter`] (defaults to the offline
    /// [`crate::HeuristicTokenCounter`]).
    pub async fn count_tokens(&self, request: &ModelRequest) -> Result<TokenEstimate, LoomError> {
        self.services
            .token_counter()
            .count_tokens(&self.resolved.info, request)
            .await
    }

    /// Explicitly fetch and merge a remote catalog document from `url`.
    ///
    /// Runs only when called by the host (zero background network calls).
    /// Incoming entries are tagged with [`CatalogSource::Remote`], existing
    /// extension `catalog_models` overlays and config overrides are preserved
    /// on top, and `self.resolved.info` is refreshed atomically. On HTTP,
    /// JSON, or validation error, the live catalog, resolved model info, and
    /// cache validators remain unchanged.
    pub async fn refresh_model_catalog(
        &mut self,
        url: &str,
    ) -> Result<CatalogRefreshOutcome, LoomError> {
        let mut remote_stage = ModelCatalog::new();
        let mut next_cache_state = self.catalog_cache_state.clone();
        let outcome = remote_stage
            .refresh_from_url_default(url, &mut next_cache_state)
            .await?;
        let mut next_base = self.services.base_model_catalog().clone();
        if matches!(outcome, CatalogRefreshOutcome::Updated(_)) {
            for model in remote_stage.models() {
                let mut remote_model = model.clone();
                remote_model.source = CatalogSource::Remote;
                next_base.try_upsert(remote_model)?;
            }
            self.remote_catalog_models = next_base
                .iter()
                .filter(|m| m.source == CatalogSource::Remote)
                .cloned()
                .collect();
        } else {
            for model in &self.remote_catalog_models {
                next_base.upsert(model.clone());
            }
        }
        #[cfg(feature = "extensions")]
        let ext_models = self
            .composite_host
            .as_ref()
            .map(|host| crate::catalog::extension_catalog_models_from_metadata(&host.metadata()))
            .unwrap_or_default();
        #[cfg(not(feature = "extensions"))]
        let ext_models: Vec<loom_providers::ModelInfo> = Vec::new();
        let next_catalog = crate::catalog::try_build_catalog_with_extensions(
            &self.config,
            next_base,
            &ext_models,
        )?;
        let mut next_resolved = self.resolved.clone();
        crate::catalog::refresh_resolved_model_info_always(
            &self.config,
            &next_catalog,
            &mut next_resolved,
        );
        self.catalog = next_catalog;
        self.resolved = next_resolved;
        self.catalog_cache_state = next_cache_state;
        self.sync_after_rebuild();
        Ok(outcome)
    }

    /// Current HTTP cache validators recorded by [`Self::refresh_model_catalog`].
    pub fn catalog_cache_state(&self) -> &loom_providers::CatalogCacheState {
        &self.catalog_cache_state
    }
}
