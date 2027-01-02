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

#[cfg(feature = "extensions")]
struct LeasedModelProvider {
    inner: Arc<dyn loom_core::ModelProvider>,
    _scoped: Arc<loom_ext_host::ScopedContributions>,
}

#[cfg(feature = "extensions")]
impl loom_core::ModelProvider for LeasedModelProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn stream(&self, request: ModelRequest) -> loom_core::ModelStream {
        let scoped = Arc::clone(&self._scoped);
        let mut inner_stream = self.inner.stream(request);
        Box::pin(futures::stream::poll_fn(move |cx| {
            let _keep_alive = &scoped;
            inner_stream.as_mut().poll_next(cx)
        }))
    }
}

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
    #[cfg(feature = "extensions")] scope: loom_ext::abi::AbiExecutionScope,
    hooks: &RuntimeHooks,
) -> Result<ProviderWithAuth, LoomError> {
    #[cfg(feature = "extensions")]
    let scoped = composite_host.and_then(|host| {
        host.metadata()
            .has_provider(&resolved.provider)
            .then(|| Arc::new(host.scoped_contributions_guarded(scope)))
    });
    select_provider_with_contributions_and_auth(
        services,
        config,
        resolved,
        #[cfg(feature = "extensions")]
        scoped.as_ref(),
        hooks,
    )
}

pub(crate) fn select_provider_with_contributions_and_auth(
    services: &SessionServices,
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    #[cfg(feature = "extensions")] scoped: Option<&Arc<loom_ext_host::ScopedContributions>>,
    hooks: &RuntimeHooks,
) -> Result<ProviderWithAuth, LoomError> {
    #[cfg(feature = "extensions")]
    if let Some(scoped) = scoped
        && let Some(entry) = scoped
            .contributions()
            .providers()
            .find(|provider| provider.name == resolved.provider)
    {
        let leased: Arc<dyn loom_core::ModelProvider> = Arc::new(LeasedModelProvider {
            inner: Arc::clone(&entry.provider),
            _scoped: Arc::clone(scoped),
        });
        return Ok((leased, services.provider_auth()));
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

/// Overlay accepted remote catalog entries onto a base [`ModelCatalog`].
pub(crate) fn overlay_remote_catalog_models(
    mut base: ModelCatalog,
    remote_models: &[loom_providers::ModelInfo],
) -> ModelCatalog {
    for model in remote_models {
        base.upsert(model.clone());
    }
    base
}

impl RuntimeSession {
    /// Build the effective base catalog by overlaying accepted remote catalog
    /// models onto the host-supplied base catalog.
    pub(crate) fn effective_base_model_catalog(&self) -> ModelCatalog {
        overlay_remote_catalog_models(
            self.services.base_model_catalog().clone(),
            &self.remote_catalog_models,
        )
    }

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
        let (next_base, next_remote_models) =
            if matches!(outcome, CatalogRefreshOutcome::Updated(_)) {
                let mut next_base = self.services.base_model_catalog().clone();
                for model in remote_stage.models() {
                    let mut remote_model = model.clone();
                    remote_model.source = CatalogSource::Remote;
                    next_base.try_upsert(remote_model)?;
                }
                let next_remote = next_base
                    .iter()
                    .filter(|m| m.source == CatalogSource::Remote)
                    .cloned()
                    .collect();
                (next_base, next_remote)
            } else {
                (
                    self.effective_base_model_catalog(),
                    self.remote_catalog_models.clone(),
                )
            };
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
        let compaction_cfg = self.config.compaction_config(&next_resolved.info);
        self.catalog = next_catalog;
        self.resolved = next_resolved;
        self.remote_catalog_models = next_remote_models;
        self.catalog_cache_state = next_cache_state;
        self.request_projector
            .apply_compaction_budget(&compaction_cfg);
        self.sync_after_rebuild();
        Ok(outcome)
    }

    /// Current HTTP cache validators recorded by [`Self::refresh_model_catalog`].
    pub fn catalog_cache_state(&self) -> &loom_providers::CatalogCacheState {
        &self.catalog_cache_state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use loom_providers::{CatalogDocument, ModelInfo};

    fn serve_json_once(body: String) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).expect("write");
            let _ = stream.flush();
        });
        (format!("http://{addr}/catalog.json"), handle)
    }

    fn base_test_session_with_catalog(
        config: RuntimeConfig,
        base_catalog: Option<ModelCatalog>,
    ) -> (tempfile::TempDir, RuntimeSession) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = match &base_catalog {
            Some(base) => {
                crate::catalog::try_build_catalog_with_extensions(&config, base.clone(), &[])
                    .unwrap()
            }
            None => crate::catalog::build_catalog(&config),
        };
        let resolved = crate::catalog::resolve_model(
            &config,
            &catalog,
            &crate::catalog::EnvKeys::new("T_M", "T_P", "T_U"),
            "model-a",
            &crate::catalog::no_env,
        )
        .unwrap();
        let provider: Arc<dyn loom_core::ModelProvider> =
            Arc::new(loom_testing::ScriptedProvider::new(vec![]));
        let mut options = crate::services::SessionOptions::new()
            .with_session_store(Arc::new(loom_testing::MemorySessionStore::new()))
            .with_blob_store(Arc::new(loom_testing::MemoryBlobStore::new()))
            .without_extensions();
        if let Some(base) = base_catalog {
            options = options.with_model_catalog(base);
        }
        let session = RuntimeSession::new(
            crate::paths::SessionPaths::new(dir.path().join("ws"), ".state"),
            config,
            resolved,
            Some(provider),
            options,
            RuntimeHooks::new(),
        )
        .unwrap();
        (dir, session)
    }

    fn base_test_session(config: RuntimeConfig) -> (tempfile::TempDir, RuntimeSession) {
        base_test_session_with_catalog(config, None)
    }

    fn base_test_config() -> RuntimeConfig {
        let mut config = RuntimeConfig {
            model: Some("model-a".to_string()),
            provider: Some("custom".to_string()),
            ..Default::default()
        };
        config.providers.insert(
            "custom".to_string(),
            crate::config::ProviderSettings {
                kind: "openai-compatible".to_string(),
                api: Some("openai-chat".to_string()),
                base_url: Some("http://127.0.0.1:1/v1".to_string()),
                models: vec![
                    crate::config::ProviderModelConfig {
                        id: "model-a".to_string(),
                        context_window: Some(64_000),
                        max_output_tokens: Some(4_000),
                        ..Default::default()
                    },
                    crate::config::ProviderModelConfig {
                        id: "model-b".to_string(),
                        context_window: Some(64_000),
                        max_output_tokens: Some(4_000),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        config
    }

    fn remote_info(id: &str, context_window: usize, max_output_tokens: usize) -> ModelInfo {
        let caps = loom_providers::ModelCapabilities {
            context_window,
            max_output_tokens,
            ..Default::default()
        };
        ModelInfo::new(id, "custom", caps).with_api(loom_providers::WireApi::OpenAiChat)
    }

    #[tokio::test]
    async fn remote_catalog_models_survive_switch_config_reload_and_mid_turn_switch() {
        let config = base_test_config();
        let (_dir, mut session) = base_test_session(config.clone());

        let doc = CatalogDocument {
            models: vec![remote_info("remote-only", 16_000, 2_000)],
        };
        let (url, server) = serve_json_once(serde_json::to_string(&doc).unwrap());
        let outcome = session.refresh_model_catalog(&url).await.unwrap();
        server.join().unwrap();
        assert!(matches!(outcome, CatalogRefreshOutcome::Updated(_)));
        assert!(session.model_catalog().get("remote-only").is_some());

        session.switch_model("model-b").unwrap();
        assert!(
            session.model_catalog().get("remote-only").is_some(),
            "remote model must survive switch_model"
        );

        let mut next_cfg = config.clone();
        next_cfg.model = Some("model-a".to_string());
        session.apply_runtime_config(next_cfg).unwrap();
        assert!(
            session.model_catalog().get("remote-only").is_some(),
            "remote model must survive apply_runtime_config"
        );

        #[cfg(feature = "extensions")]
        {
            // Verify reload_extensions candidate catalog also preserves remote models.
            let candidate = crate::catalog::try_build_catalog_with_extensions(
                &session.config,
                session.effective_base_model_catalog(),
                &[],
            )
            .unwrap();
            assert!(candidate.get("remote-only").is_some());
        }

        #[cfg(feature = "app-server")]
        {
            use loom_app_server::ModelSwitchHandle;
            let handle = crate::app_server_model_switch::SessionModelSwitchHandle {
                slot: session.model_switch_slot(),
                session_id_shared: session.session_id_shared(),
                store: session.store(),
                live_state: session.live_state.clone(),
                services: session.services.clone(),
                hook_config: session.hook_config.clone(),
                provider_override: session.provider_override.clone(),
                request_projector: Arc::clone(session.request_projector()),
                #[cfg(feature = "extensions")]
                composite_host: session.composite_host.clone(),
                applied: Arc::new(std::sync::Mutex::new(None)),
            };
            let queued = handle.request_model_switch("remote-only").unwrap();
            assert_eq!(
                queued,
                loom_app_server::ModelSwitchOutcome::Queued {
                    model: "remote-only".to_string(),
                    provider: Some("custom".to_string()),
                }
            );
        }
    }

    #[tokio::test]
    async fn refresh_model_catalog_validation_failure_preserves_remote_models_and_updates_budget() {
        let mut config = RuntimeConfig {
            model: Some("model-a".to_string()),
            provider: Some("custom".to_string()),
            ..Default::default()
        };
        config.providers.insert(
            "custom".to_string(),
            crate::config::ProviderSettings {
                kind: "openai-compatible".to_string(),
                api: Some("openai-chat".to_string()),
                base_url: Some("http://127.0.0.1:1/v1".to_string()),
                ..Default::default()
            },
        );
        let mut base_catalog = ModelCatalog::new();
        base_catalog.upsert(remote_info("model-a", 64_000, 4_000));
        let (_dir, mut session) = base_test_session_with_catalog(config, Some(base_catalog));
        let initial_input_limit = session.request_projector().input_limit_tokens();

        // First refresh introduces a valid remote model and shrinks model-a context window.
        let good_doc = CatalogDocument {
            models: vec![
                remote_info("remote-guarded", 16_000, 1_000),
                remote_info("model-a", 12_000, 1_000),
            ],
        };
        let (good_url, good_srv) = serve_json_once(serde_json::to_string(&good_doc).unwrap());
        let outcome = session.refresh_model_catalog(&good_url).await.unwrap();
        good_srv.join().unwrap();
        assert!(matches!(outcome, CatalogRefreshOutcome::Updated(_)));
        assert_eq!(
            session
                .model_catalog()
                .get("remote-guarded")
                .unwrap()
                .effective
                .context_window,
            16_000
        );
        // Active model-a budget reflects the refreshed context window immediately.
        let updated_input_limit = session.request_projector().input_limit_tokens();
        assert_ne!(updated_input_limit, initial_input_limit);
        let expected_budget = session
            .config()
            .compaction_config(session.model_info())
            .context_budget();
        assert_eq!(
            updated_input_limit,
            (expected_budget.input_limit() > 0).then_some(expected_budget.input_limit())
        );
        assert_eq!(
            session.request_projector().soft_limit_tokens(),
            (expected_budget.soft_limit() > 0).then_some(expected_budget.soft_limit())
        );

        // Add a config virtual model referencing remote-guarded; a refresh that drops
        // remote-guarded succeeds at HTTP/upsert time but fails catalog validation
        // in try_build_catalog_with_extensions.
        session.config.models.insert(
            "alias-for-remote".to_string(),
            crate::config::ModelOverride {
                base_model: Some("remote-guarded".to_string()),
                ..Default::default()
            },
        );
        let bad_doc = CatalogDocument {
            models: vec![remote_info("model-a", 12_000, 1_000)],
        };
        let (bad_url, bad_srv) = serve_json_once(serde_json::to_string(&bad_doc).unwrap());
        assert!(session.refresh_model_catalog(&bad_url).await.is_err());
        bad_srv.join().unwrap();

        assert_eq!(
            session
                .remote_catalog_models
                .iter()
                .find(|m| m.id == "remote-guarded")
                .unwrap()
                .effective
                .context_window,
            16_000,
            "failed catalog validation must leave remote_catalog_models untouched"
        );
        assert_eq!(
            session
                .model_catalog()
                .get("remote-guarded")
                .unwrap()
                .effective
                .context_window,
            16_000
        );
    }
}
