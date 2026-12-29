//! App-server configuration and listener helpers for [`EmbeddingBuilder`].

use std::sync::Arc;

use loom_app_server::{BackendCapabilities, BackendFactory, ServerConfig, serve};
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
use loom_session::FileSessionStore;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::builder::{EmbeddingBuilder, ExtensionHostOption};

impl EmbeddingBuilder {
    /// Backend factory for the app-server protocol using the builder's
    /// explicit paths, config, session options, hooks (or per-session hooks
    /// factory), approval recorder, active subagent counter, subsession
    /// control handle, and provider override. Fails closed when no state dir
    /// name was supplied on workspace-backed builders.
    pub fn session_factory(&self) -> Result<BackendFactory, LoomError> {
        let paths = self.session_paths()?;
        let config = self.effective_config();
        let options = self.session_options();
        let hooks = self.hooks.clone();
        let hooks_factory = self.hooks_factory.clone();
        let provider = self.provider.clone();
        let approval_recorder = self.approval_recorder.clone();
        let active_subagents = self.active_subagents.clone();
        let subsession_control = self.subsession_control.clone();
        Ok(Arc::new(move |request| {
            let session_hooks = match &hooks_factory {
                Some(factory) => factory(&request),
                None => hooks.clone(),
            };
            let mut session_config = config.clone();
            let services = SessionServices::new(paths.clone(), options.clone());
            let catalog = try_build_catalog_with_base(
                &session_config,
                services.base_model_catalog().clone(),
            )?;
            let env_store = services.api_key_store();
            let env_keys = session_hooks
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
                    options.clone(),
                    session_hooks,
                ),
                None => RuntimeSession::new(
                    paths.clone(),
                    session_config,
                    resolved,
                    provider.clone(),
                    options.clone(),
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
        let extensions_disabled =
            matches!(self.extension_host_option(), ExtensionHostOption::Disabled)
                || !runtime_config.extensions_host_enabled()
                || !cfg!(feature = "extensions");
        if extensions_disabled {
            capabilities.extensions = false;
            capabilities.ui_descriptors = false;
            capabilities.ui_rich_documents = false;
            capabilities.ui_resources = false;
        }
        for mode in &self.custom_permission_modes {
            capabilities = capabilities.with_permission_mode(mode.clone());
        }
        for mode in &self.hooks.custom_permission_modes {
            capabilities = capabilities.with_permission_mode(mode.clone());
        }
        capabilities
    }

    fn build_server_config(
        &self,
        models: loom_app_server::server::ModelListSource,
    ) -> Result<ServerConfig, LoomError> {
        let paths = self.session_paths()?;
        let layout = paths.layout();
        let blob_store = self
            .blob_store
            .clone()
            .unwrap_or_else(|| Arc::new(FileBlobStore::for_layout(&layout)));
        let mut config = ServerConfig::new(blob_store);
        let store = self.session_store.clone().unwrap_or_else(|| {
            Arc::new(FileSessionStore::new(
                paths.sessions_dir(DEFAULT_SESSIONS_SUBDIR),
            ))
        });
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
        if let Some(hook) = &self.server_config_hook {
            config = hook(config);
        }
        Ok(config)
    }

    fn default_base_catalog(&self) -> ModelCatalog {
        self.model_catalog.clone().unwrap_or_else(|| {
            self.provider_factory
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
        self.build_server_config(models)
    }

    /// Like [`Self::server_config`] but surfaces catalog build errors eagerly.
    pub fn try_server_config(&self) -> Result<ServerConfig, LoomError> {
        let config = self.effective_config();
        let catalog = self.effective_catalog(&config)?;
        let summaries = model_list_summaries(&catalog);
        let models: loom_app_server::server::ModelListSource = Arc::new(move || summaries.clone());
        self.build_server_config(models)
    }

    /// Serves the app-server protocol over any async byte stream using this
    /// builder's session factory and server config.
    pub async fn serve_app_server<R, W>(&self, reader: R, writer: W) -> Result<(), LoomError>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let config = self.try_server_config()?;
        let factory = self.session_factory()?;
        serve(reader, writer, config, factory).await
    }
}
