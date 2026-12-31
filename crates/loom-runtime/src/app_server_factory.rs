//! Builder for sync and async app-server backend factories over [`RuntimeSession`].

use std::sync::Arc;

use loom_app_server::{ApprovalRecorder, AsyncBackendFactory, BackendFactory, BackendRequest};
use loom_core::{ErrorKind, LoomError, ModelProvider};

use crate::app_server::RuntimeSessionBackend;
use crate::catalog::{
    EnvKeys, apply_persisted_model, resolve_requested_model, try_build_catalog_with_base,
};
use crate::config::RuntimeConfig;
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices};
use crate::session::{RuntimeHooks, RuntimeSession};

/// Composable builder for synchronous and asynchronous app-server backend
/// factories over [`RuntimeSession`].
///
/// Options such as `default_model`, `provider_override`, and
/// `approval_recorder` compose freely without combinatoric constructor variants.
pub struct AppServerFactoryBuilder {
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: String,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
}

impl AppServerFactoryBuilder {
    /// Creates a builder targeting explicit session `paths` and base `config`.
    pub fn new(paths: SessionPaths, config: RuntimeConfig) -> Self {
        Self {
            paths,
            config,
            options: SessionOptions::default(),
            hooks: RuntimeHooks::default(),
            provider_override: None,
            default_model: String::new(),
            approval_recorder: None,
        }
    }

    /// Sets host-injected [`SessionOptions`].
    pub fn with_options(mut self, options: SessionOptions) -> Self {
        self.options = options;
        self
    }

    /// Sets host-supplied [`RuntimeHooks`].
    pub fn with_hooks(mut self, hooks: RuntimeHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Sets an optional provider override passed to every constructed session.
    pub fn with_provider_override(mut self, provider: Option<Arc<dyn ModelProvider>>) -> Self {
        self.provider_override = provider;
        self
    }

    /// Installs a concrete provider override for every constructed session.
    pub fn with_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.provider_override = Some(provider);
        self
    }

    /// Sets the fallback model id used when neither the request nor the config
    /// (nor a resumed session's persisted model) selects one.
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Installs a host-supplied base [`ApprovalRecorder`] on every created
    /// backend. Registered [`crate::ApprovalRecorderWrapper`]s wrap it in
    /// registration order.
    pub fn with_approval_recorder(mut self, recorder: Arc<dyn ApprovalRecorder>) -> Self {
        self.approval_recorder = Some(recorder);
        self
    }

    /// Builds a synchronous [`BackendFactory`].
    ///
    /// Fails closed if `hooks` has registered async
    /// [`crate::SessionContributor`]s; use [`Self::build_async`] in that case.
    pub fn build_sync(self) -> BackendFactory {
        let Self {
            paths,
            config,
            options,
            hooks,
            provider_override,
            default_model,
            approval_recorder,
        } = self;
        Arc::new(move |request: BackendRequest| {
            let (session_config, resolved) =
                resolve_factory_model(&paths, &config, &options, &hooks, &default_model, &request)?;
            let session = match request.session_id {
                Some(session_id) => RuntimeSession::resume(
                    paths.clone(),
                    session_config,
                    resolved,
                    session_id,
                    provider_override.clone(),
                    options.clone(),
                    hooks.clone(),
                ),
                None => RuntimeSession::new(
                    paths.clone(),
                    session_config,
                    resolved,
                    provider_override.clone(),
                    options.clone(),
                    hooks.clone(),
                ),
            }
            .map_err(map_missing_session)?;
            Ok(wrap_backend(session, approval_recorder.clone()))
        })
    }

    /// Builds an asynchronous [`AsyncBackendFactory`] supporting
    /// [`crate::SessionContributor`] attach/rollback and bounded async teardown
    /// on session close.
    pub fn build_async(self) -> AsyncBackendFactory {
        let Self {
            paths,
            config,
            options,
            hooks,
            provider_override,
            default_model,
            approval_recorder,
        } = self;
        Arc::new(move |request: BackendRequest| {
            let paths = paths.clone();
            let config = config.clone();
            let options = options.clone();
            let hooks = hooks.clone();
            let provider_override = provider_override.clone();
            let default_model = default_model.clone();
            let approval_recorder = approval_recorder.clone();
            Box::pin(async move {
                let (session_config, resolved) = resolve_factory_model(
                    &paths,
                    &config,
                    &options,
                    &hooks,
                    &default_model,
                    &request,
                )?;
                let session = match request.session_id {
                    Some(session_id) => {
                        RuntimeSession::resume_async(
                            paths,
                            session_config,
                            resolved,
                            session_id,
                            provider_override,
                            options,
                            hooks,
                        )
                        .await
                    }
                    None => {
                        RuntimeSession::new_async(
                            paths,
                            session_config,
                            resolved,
                            provider_override,
                            options,
                            hooks,
                        )
                        .await
                    }
                }
                .map_err(map_missing_session)?;
                Ok(wrap_backend(session, approval_recorder))
            })
        })
    }
}

fn resolve_factory_model(
    paths: &SessionPaths,
    config: &RuntimeConfig,
    options: &SessionOptions,
    hooks: &RuntimeHooks,
    default_model: &str,
    request: &BackendRequest,
) -> Result<(RuntimeConfig, crate::catalog::ResolvedModel), LoomError> {
    let mut session_config = config.clone();
    let services = SessionServices::new(paths.clone(), options.clone());
    let catalog =
        try_build_catalog_with_base(&session_config, services.base_model_catalog().clone())?;
    let env_store = services.api_key_store();
    let env_keys = hooks
        .lifecycle
        .env_keys
        .clone()
        .unwrap_or_else(|| EnvKeys::new("", "", ""));
    let env = |key: &str| {
        if key.is_empty() {
            None
        } else {
            env_store.get(key)
        }
    };
    if request.model.is_none()
        && let Some(session_id) = request.session_id.as_deref()
        && let Ok(existing) = services.session_store().load(session_id)
    {
        apply_persisted_model(&mut session_config, &catalog, &existing);
    }
    let resolved = resolve_requested_model(
        &mut session_config,
        &catalog,
        &env_keys,
        default_model,
        request.model.as_deref(),
        &env,
    )?;
    Ok((session_config, resolved))
}

fn wrap_backend(
    session: RuntimeSession,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
) -> Box<dyn loom_app_server::SessionBackend> {
    let backend = RuntimeSessionBackend::new(session);
    let backend = match approval_recorder {
        Some(recorder) => backend.with_approval_recorder(recorder),
        None => backend,
    };
    Box::new(backend)
}

fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom_app_server::{ApprovalRecorder, BackendRequest, RememberedApproval};
    use loom_core::PendingInteraction;
    use loom_providers::{MemoryApiKeyStore, ModelCatalog, ModelInfo};
    use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

    use super::*;

    struct NoopRemembered;

    impl RememberedApproval for NoopRemembered {
        fn matches(&self, _request: &loom_core::PermissionRequest) -> bool {
            false
        }
    }

    struct CountingRecorder(Arc<AtomicUsize>);

    impl ApprovalRecorder for CountingRecorder {
        fn remember_tool_approval(
            &self,
            _interaction: &PendingInteraction,
        ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(NoopRemembered))
        }
    }

    fn test_options() -> SessionOptions {
        let mut catalog = ModelCatalog::new();
        catalog.upsert(ModelInfo::new(
            "fallback-model",
            "test-provider",
            loom_providers::ModelCapabilities::default(),
        ));
        SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
            .with_model_catalog(catalog)
    }

    fn test_interaction() -> PendingInteraction {
        PendingInteraction::tool_approval("i1", "tc1", "tool", serde_json::json!({}), None)
    }

    fn test_config() -> RuntimeConfig {
        RuntimeConfig {
            provider: Some("test-provider".to_string()),
            ..RuntimeConfig::default()
        }
    }

    #[test]
    fn builder_sync_combines_default_model_and_approval_recorder() {
        let calls = Arc::new(AtomicUsize::new(0));
        let recorder = Arc::new(CountingRecorder(Arc::clone(&calls)));
        let factory = AppServerFactoryBuilder::new(
            SessionPaths::new(std::path::PathBuf::new(), ".test"),
            test_config(),
        )
        .with_options(test_options())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_default_model("fallback-model")
        .with_approval_recorder(recorder)
        .build_sync();

        let backend = factory(BackendRequest::default()).expect("build sync backend");
        assert_eq!(
            backend.session_info().model.as_deref(),
            Some("fallback-model")
        );
        backend
            .approval_recorder()
            .expect("approval recorder installed")
            .remember_tool_approval(&test_interaction())
            .expect("approval recorder invoked");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn builder_async_combines_default_model_and_approval_recorder() {
        let calls = Arc::new(AtomicUsize::new(0));
        let recorder = Arc::new(CountingRecorder(Arc::clone(&calls)));
        let factory = AppServerFactoryBuilder::new(
            SessionPaths::new(std::path::PathBuf::new(), ".test"),
            test_config(),
        )
        .with_options(test_options())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_default_model("fallback-model")
        .with_approval_recorder(recorder)
        .build_async();

        let backend = factory(BackendRequest::default())
            .await
            .expect("build async backend");
        assert_eq!(
            backend.session_info().model.as_deref(),
            Some("fallback-model")
        );
        backend
            .approval_recorder()
            .expect("approval recorder installed")
            .remember_tool_approval(&test_interaction())
            .expect("approval recorder invoked");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
