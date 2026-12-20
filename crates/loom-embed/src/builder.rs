//! Embedding builder and app-server composition.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_app_server::{BackendFactory, ExtensionUiBroker as HostUiBroker, ServerConfig, serve};
use loom_artifacts::BlobStore;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{
    build_catalog_with_base, workspace_layout, workspace_layout_with_config_dir,
};
use loom_coding_agent::{
    Clock, CodingSession, Config, ExtensionHostOption, SessionEventSink, SessionOptions,
    app_server_factory_with_options, model_list_summaries, sessions_dir,
};
use loom_core::{LoomError, ModelProvider};
use loom_ext::{ExtensionHostFactory, ExtensionUiBroker as ExtUiBroker};
use loom_mcp::OAuthTokenStore;
use loom_protocol::WorkspaceInfo;
use loom_providers::{ApiKeyStore, ModelCatalog};
use loom_resources::ResourceLoader;
use loom_session::{FileSessionStore, SessionStore, Summarizer};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::session::EmbeddedSession;
use crate::ui_bridge::ExtUiBrokerAdapter;

/// Loads config either from an explicit value or from the workspace/config
/// directory using the coding-agent layering rules.
#[derive(Clone)]
struct ConfigSource {
    workspace: PathBuf,
    config: Option<Config>,
    config_dir: Option<PathBuf>,
}

impl ConfigSource {
    fn load(&self) -> Result<Config, LoomError> {
        if let Some(config) = &self.config {
            return Ok(config.clone());
        }
        match &self.config_dir {
            Some(dir) => Config::load_with_config_dir(&self.workspace, dir),
            None => Config::load(&self.workspace),
        }
    }
}

/// Builder for an embedded coding-agent host.
///
/// Every service is injectable; unset services resolve the coding-agent
/// defaults. `with_config_dir` also isolates user resources, packages, MCP
/// config, and extension directories from `$HOME`.
#[derive(Clone)]
pub struct EmbeddingBuilder {
    workspace: PathBuf,
    config: Option<Config>,
    config_dir: Option<PathBuf>,
    provider: Option<Arc<dyn ModelProvider>>,
    model_catalog: Option<ModelCatalog>,
    resource_loader: Option<Arc<dyn ResourceLoader>>,
    session_store: Option<Arc<dyn SessionStore>>,
    blob_store: Option<Arc<dyn BlobStore>>,
    summarizer: Option<Arc<dyn Summarizer>>,
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    clock: Option<Arc<dyn Clock>>,
    event_sink: Option<Arc<dyn SessionEventSink>>,
    extension_host: Option<ExtensionHostOption>,
    ui_broker: Option<Arc<dyn ExtUiBroker>>,
    host_ui_broker: Option<Arc<dyn HostUiBroker>>,
    journal_dir: Option<PathBuf>,
    server_name: Option<String>,
    server_version: Option<String>,
    workspace_info: Option<WorkspaceInfo>,
    extension_ui_timeout: Option<Duration>,
}

impl EmbeddingBuilder {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            config: None,
            config_dir: None,
            provider: None,
            model_catalog: None,
            resource_loader: None,
            session_store: None,
            blob_store: None,
            summarizer: None,
            api_key_store: None,
            mcp_oauth_store: None,
            clock: None,
            event_sink: None,
            extension_host: None,
            ui_broker: None,
            host_ui_broker: None,
            journal_dir: None,
            server_name: None,
            server_version: None,
            workspace_info: None,
            extension_ui_timeout: None,
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn with_config(mut self, config: Config) -> Self {
        self.config = Some(config);
        self
    }

    /// Uses `config_dir` for user config/resources/packages/MCP/extensions and
    /// loads the layered config from it unless `with_config` was also called.
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(dir.into());
        self
    }

    pub fn with_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn with_model_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    pub fn with_resource_loader(mut self, loader: Arc<dyn ResourceLoader>) -> Self {
        self.resource_loader = Some(loader);
        self
    }

    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    pub fn with_blob_store(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.blob_store = Some(store);
        self
    }

    pub fn with_summarizer(mut self, summarizer: Arc<dyn Summarizer>) -> Self {
        self.summarizer = Some(summarizer);
        self
    }

    pub fn with_api_key_store(mut self, store: Arc<dyn ApiKeyStore>) -> Self {
        self.api_key_store = Some(store);
        self
    }

    pub fn with_mcp_oauth_store(mut self, store: Arc<dyn OAuthTokenStore>) -> Self {
        self.mcp_oauth_store = Some(store);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn with_event_sink(mut self, sink: Arc<dyn SessionEventSink>) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// Selects the extension host used by sessions built from this builder.
    pub fn with_extension_host(mut self, option: ExtensionHostOption) -> Self {
        self.extension_host = Some(option);
        self
    }

    /// Injects a custom extension host factory for sessions built from this
    /// builder.
    pub fn with_extension_host_factory(mut self, factory: Arc<dyn ExtensionHostFactory>) -> Self {
        self.extension_host = Some(ExtensionHostOption::Custom(factory));
        self
    }

    /// Disables extensions for sessions built from this builder.
    pub fn without_extensions(mut self) -> Self {
        self.extension_host = Some(ExtensionHostOption::Disabled);
        self
    }

    /// Installs an extension-facing UI broker on directly built sessions.
    /// Served app-server sessions use the protocol broker instead.
    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    /// Installs a host-facing app-server UI broker. Takes precedence over
    /// `with_ui_broker` when both are supplied.
    pub fn with_host_ui_broker(mut self, broker: Arc<dyn HostUiBroker>) -> Self {
        self.host_ui_broker = Some(broker);
        self
    }

    pub fn with_journal_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.journal_dir = Some(dir.into());
        self
    }

    pub fn with_server_info(mut self, name: impl Into<String>, version: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self.server_version = Some(version.into());
        self
    }

    pub fn with_workspace_info(mut self, info: WorkspaceInfo) -> Self {
        self.workspace_info = Some(info);
        self
    }

    pub fn with_extension_ui_timeout(mut self, timeout: Duration) -> Self {
        self.extension_ui_timeout = Some(timeout);
        self
    }

    fn config_source(&self) -> ConfigSource {
        ConfigSource {
            workspace: self.workspace.clone(),
            config: self.config.clone(),
            config_dir: self.config_dir.clone(),
        }
    }

    /// Host-supplied session options matching this builder.
    pub fn session_options(&self) -> SessionOptions {
        let mut options = SessionOptions::new();
        if let Some(store) = &self.session_store {
            options = options.with_session_store(store.clone());
        }
        if let Some(store) = &self.blob_store {
            options = options.with_blob_store(store.clone());
        }
        if let Some(summarizer) = &self.summarizer {
            options = options.with_summarizer(summarizer.clone());
        }
        if let Some(store) = &self.api_key_store {
            options = options.with_api_key_store(store.clone());
        }
        if let Some(store) = &self.mcp_oauth_store {
            options = options.with_mcp_oauth_store(store.clone());
        }
        if let Some(dir) = &self.config_dir {
            options = options.with_config_dir(dir.clone());
        }
        if let Some(clock) = &self.clock {
            options = options.with_clock(clock.clone());
        }
        if let Some(catalog) = &self.model_catalog {
            options = options.with_model_catalog(catalog.clone());
        }
        if let Some(loader) = &self.resource_loader {
            options = options.with_resource_loader(loader.clone());
        }
        if let Some(sink) = &self.event_sink {
            options = options.with_event_sink(sink.clone());
        }
        if let Some(option) = &self.extension_host {
            options = options.with_extension_host(option.clone());
        }
        options
    }

    fn effective_catalog(&self, config: &Config) -> ModelCatalog {
        let base = self
            .model_catalog
            .clone()
            .unwrap_or_else(ModelCatalog::builtin);
        build_catalog_with_base(config, base)
    }

    fn env_lookup(&self) -> Arc<dyn ApiKeyStore> {
        self.api_key_store
            .clone()
            .unwrap_or_else(|| Arc::new(loom_providers::EnvApiKeyStore::new()))
    }

    fn host_broker(&self) -> Option<Arc<dyn HostUiBroker>> {
        if let Some(broker) = &self.host_ui_broker {
            return Some(broker.clone());
        }
        self.ui_broker.as_ref().map(|broker| {
            Arc::new(ExtUiBrokerAdapter::new(broker.clone())) as Arc<dyn HostUiBroker>
        })
    }

    fn install_broker(&self, session: &mut CodingSession) {
        if let Some(broker) = self.host_broker() {
            session.set_extension_ui_broker(Some(broker));
        }
    }

    /// Creates a new session with all configured injectables.
    pub fn build_session(&self) -> Result<EmbeddedSession, LoomError> {
        let config = self.config_source().load()?;
        let options = self.session_options();
        let mut session = match &self.provider {
            Some(provider) => CodingSession::new_with_options(
                self.workspace.clone(),
                config,
                provider.clone(),
                options,
            )?,
            None => {
                let catalog = self.effective_catalog(&config);
                let env_store = self.env_lookup();
                let resolved =
                    loom_coding_agent::config::resolve_model_with_env(&config, &catalog, &|key| {
                        env_store.get(key)
                    })?;
                CodingSession::new_with_config_and_resolved_and_options(
                    self.workspace.clone(),
                    config,
                    resolved,
                    options,
                )?
            }
        };
        self.install_broker(&mut session);
        Ok(EmbeddedSession::new(session))
    }

    /// Resumes an existing session with all configured injectables.
    pub fn resume_session(&self, session_id: &str) -> Result<EmbeddedSession, LoomError> {
        let config = self.config_source().load()?;
        let options = self.session_options();
        let mut session = match &self.provider {
            Some(provider) => CodingSession::resume_with_provider_and_options(
                self.workspace.clone(),
                config,
                session_id,
                provider.clone(),
                options,
            )?,
            None => CodingSession::resume_with_options(
                self.workspace.clone(),
                config,
                session_id,
                options,
            )?,
        };
        self.install_broker(&mut session);
        Ok(EmbeddedSession::new(session))
    }

    /// Backend factory for the app-server protocol. Config is loaded per
    /// request so config errors surface as request errors.
    pub fn session_factory(&self) -> BackendFactory {
        let source = self.config_source();
        let workspace = self.workspace.clone();
        let provider = self.provider.clone();
        let options = self.session_options();
        Arc::new(move |request| {
            let config = source.load()?;
            app_server_factory_with_options(
                workspace.clone(),
                config,
                provider.clone(),
                options.clone(),
            )(request)
        })
    }

    fn workspace_info(&self) -> WorkspaceInfo {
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

    fn build_server_config(
        &self,
        models: loom_app_server::server::ModelListSource,
    ) -> ServerConfig {
        let layout = match &self.config_dir {
            Some(dir) => workspace_layout_with_config_dir(&self.workspace, dir),
            None => workspace_layout(&self.workspace),
        };
        let blob_store = self
            .blob_store
            .clone()
            .unwrap_or_else(|| Arc::new(FileBlobStore::for_layout(&layout)));
        let mut config = ServerConfig::new(blob_store);
        let store = self
            .session_store
            .clone()
            .unwrap_or_else(|| Arc::new(FileSessionStore::new(sessions_dir(&self.workspace))));
        config = config
            .with_store(store)
            .with_models(models)
            .with_workspace(self.workspace_info());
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
        config
    }

    fn eager_model_summaries(&self, config: &Config) -> Vec<loom_protocol::ModelSummary> {
        model_list_summaries(&self.effective_catalog(config))
    }

    /// Server configuration for the app-server protocol using configured
    /// stores, model catalog, workspace metadata, and journal directory.
    /// Config errors are deferred to requests; use [`Self::try_server_config`]
    /// to surface them before serving.
    pub fn server_config(&self) -> ServerConfig {
        let source = self.config_source();
        let catalog = self.model_catalog.clone();
        let models: loom_app_server::server::ModelListSource = Arc::new(move || {
            let Ok(config) = source.load() else {
                return Vec::new();
            };
            let base = catalog.clone().unwrap_or_else(ModelCatalog::builtin);
            model_list_summaries(&build_catalog_with_base(&config, base))
        });
        self.build_server_config(models)
    }

    /// Like [`Self::server_config`] but fails if the config cannot be loaded.
    pub fn try_server_config(&self) -> Result<ServerConfig, LoomError> {
        let config = self.config_source().load()?;
        let summaries = self.eager_model_summaries(&config);
        let models: loom_app_server::server::ModelListSource = Arc::new(move || summaries.clone());
        Ok(self.build_server_config(models))
    }

    /// Serves the app-server protocol over any async byte stream using this
    /// builder's session factory and server config.
    pub async fn serve_app_server<R, W>(&self, reader: R, writer: W) -> Result<(), LoomError>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let config = self.try_server_config()?;
        let factory = self.session_factory();
        serve(reader, writer, config, factory).await
    }
}

/// Entry point for constructing an embedding builder.
pub struct Embedding;

impl Embedding {
    pub fn builder(workspace: impl Into<PathBuf>) -> EmbeddingBuilder {
        EmbeddingBuilder::new(workspace)
    }
}
