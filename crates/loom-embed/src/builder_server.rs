//! App-server configuration and listener helpers for [`EmbeddingBuilder`].

use std::sync::Arc;

use loom_app_server::{
    AsyncBackendFactory, BackendCapabilities, BackendFactory, ServerConfig, serve, serve_async,
};
use loom_artifacts::file::FileBlobStore;
use loom_core::{ErrorKind, LoomError};
use loom_protocol::WorkspaceInfo;
use loom_providers::ModelCatalog;
use loom_runtime::catalog::{EnvKeys, resolve_requested_model};
use loom_runtime::services::DEFAULT_SESSIONS_SUBDIR;
use loom_runtime::{
    RuntimeSession, RuntimeSessionBackend, SessionServices, apply_persisted_model,
    model_list_summaries, try_build_catalog_with_base,
};
use loom_session::{AsyncFileSessionStore, FileSessionStore, SessionStore};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::builder::EmbeddingBuilder;

impl EmbeddingBuilder {
    /// Backend factory for the app-server protocol using the builder's
    /// explicit paths, config, session options, hooks (or per-session hooks
    /// factory), approval recorder, active subagent counter, subsession
    /// control handle, and provider override. Fails closed when no state dir
    /// name was supplied on workspace-backed builders.
    pub fn session_factory(&self) -> Result<BackendFactory, LoomError> {
        self.session_factory_with_store(None)
    }

    fn session_factory_with_store(
        &self,
        shared_store: Option<Arc<dyn SessionStore>>,
    ) -> Result<BackendFactory, LoomError> {
        crate::execution_contributor::ensure_no_async_contributors(
            &self.contributors,
            &self.hooks,
        )?;
        let paths = self.session_paths()?;
        let config = self.effective_config();
        let mut options = self.session_options();
        if let Some(store) = shared_store {
            options.session_store = Some(store);
        } else {
            let _ = self.resolve_session_store(&paths, &mut options);
        }
        let hooks = self.hooks.clone();
        let hooks_factory = self.hooks_factory.clone();
        let provider = self.provider.clone();
        let approval_recorder = self.approval_recorder.clone();
        let active_subagents = self.active_subagents.clone();
        let subsession_control = self.subsession_control.clone();
        let workspace = self.workspace.clone();
        #[cfg(feature = "tools")]
        let tools_config = self.tools_config.clone();
        #[cfg(feature = "tasks")]
        let task_backend = self.task_backend.clone();
        Ok(Arc::new(move |request| {
            #[cfg_attr(not(feature = "tools"), allow(unused_mut))]
            let mut session_hooks = match &hooks_factory {
                Some(factory) => factory(&request),
                None => hooks.clone(),
            };
            crate::execution_contributor::ensure_no_async_contributors(&[], &session_hooks)?;
            #[cfg_attr(not(feature = "tasks"), allow(unused_mut))]
            let mut session_options = options.clone();
            #[cfg(any(feature = "tools", feature = "tasks"))]
            crate::execution_contributor::apply_sync_execution_overrides(
                #[cfg(feature = "tools")]
                &workspace,
                #[cfg(feature = "tools")]
                tools_config.as_ref(),
                #[cfg(feature = "tasks")]
                task_backend.as_ref(),
                #[cfg(feature = "tasks")]
                &mut session_options,
                #[cfg(feature = "tools")]
                &mut session_hooks,
            );
            #[cfg(not(any(feature = "tools", feature = "tasks")))]
            let _ = &workspace;
            let mut session_config = config.clone();
            let services = SessionServices::new(paths.clone(), session_options.clone());
            let catalog = try_build_catalog_with_base(
                &session_config,
                services.base_model_catalog().clone(),
            )?;
            let env_store = services.api_key_store();
            let env_keys = session_hooks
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
                "",
                request.model.as_deref(),
                &env,
            )?;
            let session = match request.session_id {
                Some(session_id) => RuntimeSession::resume(
                    paths.clone(),
                    session_config,
                    resolved,
                    session_id,
                    provider.clone(),
                    session_options,
                    session_hooks,
                ),
                None => RuntimeSession::new(
                    paths.clone(),
                    session_config,
                    resolved,
                    provider.clone(),
                    session_options,
                    session_hooks,
                ),
            }
            .map_err(|error| {
                if error.kind == ErrorKind::Session
                    && error.message.starts_with("session not found")
                {
                    LoomError::new(ErrorKind::NotFound, error.message)
                } else {
                    error
                }
            })?;
            let mut backend = RuntimeSessionBackend::new(session);
            if let Some(recorder) = &approval_recorder {
                backend = backend.with_approval_recorder(Arc::clone(recorder));
            }
            if let Some(counter) = &active_subagents {
                backend = backend.with_active_subagents_counter(Arc::clone(counter));
            }
            if let Some(control) = &subsession_control {
                backend = backend.with_subsession_control(Arc::clone(control));
            }
            Ok(Box::new(backend))
        }))
    }

    /// Asynchronous backend factory supporting [`crate::SessionContributor`]
    /// and [`crate::ExecutionContributor`] attach/rollback per session and
    /// async shutdown hooks on session close.
    pub fn session_factory_async(&self) -> Result<AsyncBackendFactory, LoomError> {
        self.session_factory_async_with_store(None)
    }

    fn session_factory_async_with_store(
        &self,
        shared_store: Option<Arc<dyn SessionStore>>,
    ) -> Result<AsyncBackendFactory, LoomError> {
        let paths = self.session_paths()?;
        let config = self.effective_config();
        let mut options = self.session_options();
        if let Some(store) = shared_store {
            options.session_store = Some(store);
        } else {
            let _ = self.resolve_session_store(&paths, &mut options);
        }
        let hooks = self.hooks.clone();
        let hooks_factory = self.hooks_factory.clone();
        let provider = self.provider.clone();
        let approval_recorder = self.approval_recorder.clone();
        let active_subagents = self.active_subagents.clone();
        let subsession_control = self.subsession_control.clone();
        let workspace = self.workspace.clone();
        let contributors = self.contributors.clone();
        #[cfg(feature = "tools")]
        let tools_config = self.tools_config.clone();
        #[cfg(feature = "tasks")]
        let task_backend = self.task_backend.clone();
        Ok(Arc::new(move |request| {
            let paths = paths.clone();
            let config = config.clone();
            let options = options.clone();
            let hooks = hooks.clone();
            let hooks_factory = hooks_factory.clone();
            let provider = provider.clone();
            let approval_recorder = approval_recorder.clone();
            let active_subagents = active_subagents.clone();
            let subsession_control = subsession_control.clone();
            let workspace = workspace.clone();
            let contributors = contributors.clone();
            #[cfg(feature = "tools")]
            let tools_config = tools_config.clone();
            #[cfg(feature = "tasks")]
            let task_backend = task_backend.clone();
            Box::pin(async move {
                #[cfg_attr(not(feature = "tools"), allow(unused_mut))]
                let mut session_hooks = match &hooks_factory {
                    Some(factory) => factory(&request),
                    None => hooks,
                };
                let mut session_options = options;
                crate::execution_contributor::prepare_contributors(
                    &workspace,
                    &contributors,
                    #[cfg(feature = "tools")]
                    tools_config.as_ref(),
                    #[cfg(feature = "tasks")]
                    task_backend.as_ref(),
                    &mut session_options,
                    &mut session_hooks,
                );
                let mut session_config = config;
                let services = SessionServices::new(paths.clone(), session_options.clone());
                let catalog = try_build_catalog_with_base(
                    &session_config,
                    services.base_model_catalog().clone(),
                )?;
                let env_store = services.api_key_store();
                let env_keys = session_hooks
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
                    "",
                    request.model.as_deref(),
                    &env,
                )?;
                let session = match request.session_id {
                    Some(session_id) => {
                        RuntimeSession::resume_async(
                            paths,
                            session_config,
                            resolved,
                            session_id,
                            provider,
                            session_options,
                            session_hooks,
                        )
                        .await
                    }
                    None => {
                        RuntimeSession::new_async(
                            paths,
                            session_config,
                            resolved,
                            provider,
                            session_options,
                            session_hooks,
                        )
                        .await
                    }
                }
                .map_err(|error| {
                    if error.kind == ErrorKind::Session
                        && error.message.starts_with("session not found")
                    {
                        LoomError::new(ErrorKind::NotFound, error.message)
                    } else {
                        error
                    }
                })?;
                let mut backend = RuntimeSessionBackend::new(session);
                if let Some(recorder) = &approval_recorder {
                    backend = backend.with_approval_recorder(Arc::clone(recorder));
                }
                if let Some(counter) = &active_subagents {
                    backend = backend.with_active_subagents_counter(Arc::clone(counter));
                }
                if let Some(control) = &subsession_control {
                    backend = backend.with_subsession_control(Arc::clone(control));
                }
                Ok(Box::new(backend) as Box<dyn loom_app_server::SessionBackend>)
            })
        }))
    }

    /// Builds the `(ServerConfig, AsyncBackendFactory)` pair for serving
    /// app-server connections with async session and execution contributors.
    pub fn build_app_server_async(&self) -> Result<(ServerConfig, AsyncBackendFactory), LoomError> {
        let (config, factory, _async_store) = self.build_app_server_parts_async()?;
        Ok((config, factory))
    }

    fn build_app_server_parts_async(
        &self,
    ) -> Result<
        (
            ServerConfig,
            AsyncBackendFactory,
            Option<AsyncFileSessionStore>,
        ),
        LoomError,
    > {
        let paths = self.session_paths()?;
        let mut options = self.session_options();
        let owned_async_store = self.resolve_session_store(&paths, &mut options);
        let shared_store = options.session_store.clone();
        let config = self.try_server_config_with_store(shared_store.clone())?;
        let factory = self.session_factory_async_with_store(shared_store)?;
        Ok((config, factory, owned_async_store))
    }

    pub(crate) fn resolve_workspace_info(&self) -> WorkspaceInfo {
        if let Some(info) = &self.workspace_info {
            return info.clone();
        }
        WorkspaceInfo {
            root: self.workspace.display().to_string(),
            name: self
                .workspace
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
        }
    }

    fn derived_capabilities(
        &self,
        runtime_config: &loom_runtime::RuntimeConfig,
    ) -> BackendCapabilities {
        let mut capabilities = BackendCapabilities::default();
        let extensions_disabled = self.extensions_disabled()
            || !runtime_config.extensions_host_enabled()
            || !cfg!(feature = "extensions");
        if extensions_disabled {
            capabilities.extensions = false;
            capabilities.ui_descriptors = false;
            capabilities.ui_rich_documents = false;
            capabilities.ui_resources = false;
        }
        for mode in &self.options.custom_permission_modes {
            capabilities = capabilities.with_permission_mode(mode.clone());
        }
        capabilities
    }

    fn build_server_config(
        &self,
        models: loom_app_server::server::ModelListSource,
        shared_store: Option<Arc<dyn SessionStore>>,
    ) -> Result<ServerConfig, LoomError> {
        let paths = self.session_paths()?;
        let layout = paths.layout();
        let blob_store = self
            .options
            .blob_store
            .clone()
            .unwrap_or_else(|| Arc::new(FileBlobStore::for_layout(&layout)));
        let mut config = ServerConfig::new(blob_store);
        let store = match shared_store.or_else(|| self.options.session_store.clone()) {
            Some(store) => store,
            None => {
                let mut options = self.options.clone();
                let _ = self.resolve_session_store(&paths, &mut options);
                options.session_store.unwrap_or_else(|| {
                    Arc::new(FileSessionStore::new(
                        paths.sessions_dir(DEFAULT_SESSIONS_SUBDIR),
                    ))
                })
            }
        };
        let runtime_config = self.effective_config();
        let capabilities = match &self.server_capabilities {
            Some(caps) => caps.clone(),
            None => self.derived_capabilities(&runtime_config),
        };
        config = config
            .with_store(store)
            .with_models(models)
            .with_capabilities(capabilities);
        if self.workspace_info.is_some()
            || !self.in_memory
            || !self.workspace.as_os_str().is_empty()
        {
            config = config.with_workspace(self.resolve_workspace_info());
        }
        if !paths.state_dir_name.trim().is_empty() {
            config = config.with_ignored_search_names([paths.state_dir_name.clone()]);
        }
        if let Some(dir) = &self.journal_dir {
            config = config.with_journal_dir(dir.clone());
        }
        if let Some(timeout) = self.extension_ui_timeout {
            config = config.with_extension_ui_timeout(timeout);
        }
        if let Some(name) = &self.server_name {
            config.server_name = name.clone();
        }
        if let Some(version) = &self.server_version {
            config.server_version = version.clone();
        }
        if let Some(ownership) = &self.ownership {
            config = config.with_ownership(ownership.clone());
        }
        if let Some(authorizer) = &self.action_authorizer {
            config = config.with_action_authorizer(authorizer.clone());
        }
        if let Some(hook) = &self.server_config_hook {
            config = hook(config);
        }
        Ok(config)
    }

    fn default_base_catalog(&self) -> ModelCatalog {
        self.options.model_catalog.clone().unwrap_or_else(|| {
            self.options
                .provider_factory
                .as_ref()
                .map_or_else(ModelCatalog::builtin, |factory| factory.builtin_catalog())
        })
    }

    fn effective_catalog(
        &self,
        config: &loom_runtime::RuntimeConfig,
    ) -> Result<ModelCatalog, LoomError> {
        let base = self.default_base_catalog();
        try_build_catalog_with_base(config, base)
    }

    /// Server configuration for the app-server protocol using configured
    /// stores, model catalog, workspace metadata, and journal directory. Fails
    /// closed when no state dir name was supplied on workspace-backed builders;
    /// catalog errors yield an empty model list (use [`Self::try_server_config`]
    /// to surface them).
    pub fn server_config(&self) -> Result<ServerConfig, LoomError> {
        let config = self.effective_config();
        let base = self.default_base_catalog();
        let summaries = if let Ok(catalog) = try_build_catalog_with_base(&config, base) {
            model_list_summaries(&catalog)
        } else {
            Vec::new()
        };
        let models: loom_app_server::server::ModelListSource = Arc::new(move || summaries.clone());
        self.build_server_config(models, None)
    }

    /// Like [`Self::server_config`] but surfaces catalog build errors eagerly.
    pub fn try_server_config(&self) -> Result<ServerConfig, LoomError> {
        self.try_server_config_with_store(None)
    }

    fn try_server_config_with_store(
        &self,
        shared_store: Option<Arc<dyn SessionStore>>,
    ) -> Result<ServerConfig, LoomError> {
        let config = self.effective_config();
        let catalog = self.effective_catalog(&config)?;
        let summaries = model_list_summaries(&catalog);
        let models: loom_app_server::server::ModelListSource = Arc::new(move || summaries.clone());
        self.build_server_config(models, shared_store)
    }

    /// Serves the app-server protocol over any async byte stream using this
    /// builder's session factory and server config.
    pub async fn serve_app_server<R, W>(&self, reader: R, writer: W) -> Result<(), LoomError>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let paths = self.session_paths()?;
        let mut options = self.session_options();
        let owned_async_store = self.resolve_session_store(&paths, &mut options);
        let shared_store = options.session_store.clone();
        let config = self.try_server_config_with_store(shared_store.clone())?;
        let factory = self.session_factory_with_store(shared_store)?;
        let result = serve(reader, writer, config, factory).await;
        finish_async_store(owned_async_store, result).await
    }

    /// Serves the app-server protocol over any async byte stream using this
    /// builder's async session factory (supporting session and execution
    /// contributors and async shutdown on session close).
    pub async fn serve_app_server_async<R, W>(&self, reader: R, writer: W) -> Result<(), LoomError>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (config, factory, owned_async_store) = self.build_app_server_parts_async()?;
        let result = serve_async(reader, writer, config, factory).await;
        finish_async_store(owned_async_store, result).await
    }
}

async fn finish_async_store(
    store: Option<AsyncFileSessionStore>,
    result: Result<(), LoomError>,
) -> Result<(), LoomError> {
    if let Some(store) = store
        && let Err(error) = store.shutdown().await
    {
        tracing::warn!(
            error = %error,
            "failed to flush async session store during app-server shutdown"
        );
        if result.is_ok() {
            return Err(error);
        }
    }
    result
}
