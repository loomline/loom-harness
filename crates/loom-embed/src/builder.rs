//! Embedding builder and app-server composition over generic harness APIs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_app_server::{BackendFactory, ExtensionUiBroker as HostUiBroker, ServerConfig, serve};
use loom_artifacts::BlobStore;
use loom_artifacts::file::FileBlobStore;
use loom_core::{ErrorKind, LoomError, ModelProvider};
use loom_ext::{ExtensionHostFactory, ExtensionUiBroker as ExtUiBroker};
use loom_mcp::OAuthTokenStore;
use loom_protocol::WorkspaceInfo;
use loom_providers::{ApiKeyStore, ModelCatalog};
use loom_resources::ResourceLoader;
use loom_runtime::catalog::{EnvKeys, resolve_model};
use loom_runtime::services::DEFAULT_SESSIONS_SUBDIR;
use loom_runtime::{
    PackageValidator, ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionEventSink,
    SessionOptions, SessionPaths, SessionServices, app_server_factory, apply_persisted_model,
    model_list_summaries, options_api_key_store, try_build_catalog_with_base,
};
use loom_session::{FileSessionStore, SessionStore, Summarizer};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::session::EmbeddedSession;
use crate::ui_bridge::ExtUiBrokerAdapter;

/// Session extension host selection for directly built and served sessions.
#[derive(Clone)]
pub enum ExtensionHostOption {
    /// Use the bundled Lua host when the `scripting` feature is enabled;
    /// otherwise extensions stay disabled.
    Default,
    /// Disable extension host loading.
    Disabled,
    /// Install a host-supplied extension factory.
    Custom(Arc<dyn ExtensionHostFactory>),
}

fn default_extension_host_factory() -> Option<Arc<dyn ExtensionHostFactory>> {
    #[cfg(feature = "scripting")]
    {
        Some(Arc::new(loom_script::LoomScriptHostFactory::new()))
    }
    #[cfg(not(feature = "scripting"))]
    {
        None
    }
}

fn default_package_validator() -> Option<Arc<dyn PackageValidator>> {
    #[cfg(feature = "scripting")]
    {
        Some(Arc::new(loom_script::LuaPackageValidator::new()))
    }
    #[cfg(not(feature = "scripting"))]
    {
        None
    }
}

/// Builder for an embedded host composed from harness crates.
///
/// Every service is injectable. The builder supplies explicit
/// [`RuntimeConfig`], [`SessionPaths`], [`SessionOptions`], and
/// [`RuntimeHooks`] to [`loom_runtime`]. It never loads application config
/// TOML files; hosts parse config and pass it through [`Self::with_config`].
/// When no [`ApiKeyStore`] is injected, provider credentials and model/provider
/// environment lookup use `loom-runtime`'s default `EnvApiKeyStore`, which
/// reads the process environment; inject a store such as
/// `MemoryApiKeyStore` for process-environment isolation.
#[derive(Clone)]
pub struct EmbeddingBuilder {
    workspace: PathBuf,
    state_dir_name: Option<String>,
    config: Option<RuntimeConfig>,
    config_dir: Option<PathBuf>,
    provider: Option<Arc<dyn ModelProvider>>,
    model_catalog: Option<ModelCatalog>,
    resource_loader: Option<Arc<dyn ResourceLoader>>,
    session_store: Option<Arc<dyn SessionStore>>,
    blob_store: Option<Arc<dyn BlobStore>>,
    summarizer: Option<Arc<dyn Summarizer>>,
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    clock: Option<Arc<dyn loom_runtime::Clock>>,
    event_sink: Option<Arc<dyn SessionEventSink>>,
    extension_host: Option<ExtensionHostOption>,
    package_validator: Option<Arc<dyn PackageValidator>>,
    hooks: RuntimeHooks,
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
            state_dir_name: None,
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
            package_validator: None,
            hooks: RuntimeHooks::default(),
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

    /// Explicit project state directory name under the workspace root. The
    /// host must supply a non-empty name; there is no facade default and path
    /// or session construction fails closed with a config error when unset.
    pub fn with_state_dir_name(mut self, name: impl Into<String>) -> Self {
        self.state_dir_name = Some(name.into());
        self
    }

    pub fn with_config(mut self, config: RuntimeConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Sets the explicit user config/resource root used for the workspace
    /// layout, resources, packages, MCP config, and extension directories.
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

    pub fn with_clock(mut self, clock: Arc<dyn loom_runtime::Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn with_event_sink(mut self, sink: Arc<dyn SessionEventSink>) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// Injects host seams (tools, prompt assembly, hooks, middleware, plan
    /// state, command handlers, compaction, permission policy) for sessions
    /// built from this builder.
    pub fn with_hooks(mut self, hooks: RuntimeHooks) -> Self {
        self.hooks = hooks;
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

    /// Overrides the package entry validator. When unset, the bundled Lua
    /// validator is used if the `scripting` feature is enabled.
    pub fn with_package_validator(mut self, validator: Arc<dyn PackageValidator>) -> Self {
        self.package_validator = Some(validator);
        self
    }

    /// Effective extension host option (defaulting to [`ExtensionHostOption::Default`]).
    pub fn extension_host_option(&self) -> ExtensionHostOption {
        self.extension_host
            .clone()
            .unwrap_or(ExtensionHostOption::Default)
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

    fn resolved_state_dir_name(&self) -> Result<&str, LoomError> {
        let Some(name) = self.state_dir_name.as_deref() else {
            return Err(LoomError::new(
                ErrorKind::Config,
                "state directory name is required; call EmbeddingBuilder::with_state_dir_name",
            ));
        };
        if name.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::Config,
                "state directory name must not be empty",
            ));
        }
        Ok(name)
    }

    /// Explicit paths derived from the builder's workspace, state dir name,
    /// and config directory. Fails closed when no state dir name was supplied.
    pub fn session_paths(&self) -> Result<SessionPaths, LoomError> {
        let state_dir_name = self.resolved_state_dir_name()?;
        let paths = SessionPaths::new(self.workspace.clone(), state_dir_name.to_string());
        Ok(match &self.config_dir {
            Some(dir) => paths.with_config_dir(dir.clone()),
            None => paths,
        })
    }

    fn effective_config(&self) -> RuntimeConfig {
        self.config.clone().unwrap_or_default()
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
        let factory = match self.extension_host_option() {
            ExtensionHostOption::Default => default_extension_host_factory(),
            ExtensionHostOption::Disabled => None,
            ExtensionHostOption::Custom(factory) => Some(factory),
        };
        let options = options.with_extension_host(factory);
        match &self.package_validator {
            Some(validator) => options.with_package_validator(validator.clone()),
            None => match default_package_validator() {
                Some(validator) => options.with_package_validator(validator),
                None => options,
            },
        }
    }

    fn base_catalog(&self, options: &SessionOptions) -> ModelCatalog {
        options
            .model_catalog
            .clone()
            .unwrap_or_else(ModelCatalog::builtin)
    }

    fn env_lookup(options: &SessionOptions) -> Arc<dyn ApiKeyStore> {
        options_api_key_store(options)
    }

    fn host_broker(&self) -> Option<Arc<dyn HostUiBroker>> {
        if let Some(broker) = &self.host_ui_broker {
            return Some(broker.clone());
        }
        self.ui_broker.as_ref().map(|broker| {
            Arc::new(ExtUiBrokerAdapter::new(broker.clone())) as Arc<dyn HostUiBroker>
        })
    }

    fn install_broker(&self, session: &mut RuntimeSession) {
        if let Some(broker) = self.host_broker() {
            session.set_extension_ui_broker(Some(broker));
        }
    }

    fn resolve_for_builder(
        &self,
        session_id: Option<&str>,
    ) -> Result<
        (
            SessionPaths,
            RuntimeConfig,
            ResolvedModel,
            SessionOptions,
            RuntimeHooks,
        ),
        LoomError,
    > {
        let paths = self.session_paths()?;
        let options = self.session_options();
        let mut config = self.effective_config();
        let base = self.base_catalog(&options);
        let catalog = try_build_catalog_with_base(&config, base)?;
        let services = SessionServices::new(paths.clone(), options.clone());
        if let Some(session_id) = session_id
            && let Ok(existing) = services.session_store().load(session_id)
        {
            apply_persisted_model(&mut config, &catalog, &existing);
        }
        let env_keys = self
            .hooks
            .env_keys
            .clone()
            .unwrap_or_else(|| EnvKeys::new("", "", ""));
        let env_store = Self::env_lookup(&options);
        let env = |key: &str| {
            if key.is_empty() {
                None
            } else {
                env_store.get(key)
            }
        };
        let resolved = resolve_model(&config, &catalog, &env_keys, "", &env)?;
        config.model = Some(resolved.model.clone());
        config.provider = Some(resolved.provider.clone());
        Ok((paths, config, resolved, options, self.hooks.clone()))
    }

    /// Creates a new session with all configured injectables.
    pub fn build_session(&self) -> Result<EmbeddedSession, LoomError> {
        let (paths, config, resolved, options, hooks) = self.resolve_for_builder(None)?;
        let mut session = RuntimeSession::new(
            paths,
            config,
            resolved,
            self.provider.clone(),
            options,
            hooks,
        )?;
        self.install_broker(&mut session);
        Ok(EmbeddedSession::new(session))
    }

    /// Resumes an existing session with all configured injectables.
    pub fn resume_session(&self, session_id: &str) -> Result<EmbeddedSession, LoomError> {
        let (paths, config, resolved, options, hooks) =
            self.resolve_for_builder(Some(session_id))?;
        let mut session = RuntimeSession::resume(
            paths,
            config,
            resolved,
            session_id,
            self.provider.clone(),
            options,
            hooks,
        )?;
        self.install_broker(&mut session);
        Ok(EmbeddedSession::new(session))
    }

    /// Backend factory for the app-server protocol using the builder's
    /// explicit paths, config, session options, hooks, and provider override.
    /// Fails closed when no state dir name was supplied.
    pub fn session_factory(&self) -> Result<BackendFactory, LoomError> {
        let paths = self.session_paths()?;
        let config = self.effective_config();
        let options = self.session_options();
        let hooks = self.hooks.clone();
        let provider = self.provider.clone();
        Ok(Arc::new(move |request| {
            app_server_factory(
                paths.clone(),
                config.clone(),
                options.clone(),
                hooks.clone(),
                provider.clone(),
            )(request)
        }))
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
        Ok(config)
    }

    fn effective_catalog(&self, config: &RuntimeConfig) -> Result<ModelCatalog, LoomError> {
        let base = self
            .model_catalog
            .clone()
            .unwrap_or_else(ModelCatalog::builtin);
        try_build_catalog_with_base(config, base)
    }

    /// Server configuration for the app-server protocol using configured
    /// stores, model catalog, workspace metadata, and journal directory. Fails
    /// closed when no state dir name was supplied; catalog errors yield an
    /// empty model list (use [`Self::try_server_config`] to surface them).
    pub fn server_config(&self) -> Result<ServerConfig, LoomError> {
        let config = self.effective_config();
        let base = self
            .model_catalog
            .clone()
            .unwrap_or_else(ModelCatalog::builtin);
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

/// Entry point for constructing an embedding builder.
pub struct Embedding;

impl Embedding {
    pub fn builder(workspace: impl Into<PathBuf>) -> EmbeddingBuilder {
        EmbeddingBuilder::new(workspace)
    }
}
