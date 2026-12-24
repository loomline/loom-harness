//! Embedding builder and app-server composition over generic harness APIs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "app-server")]
use std::time::Duration;

#[cfg(feature = "app-server")]
use loom_app_server::{
    BackendCapabilities, BackendFactory, ExtensionUiBroker as HostUiBroker, ServerConfig, serve,
};
use loom_artifacts::BlobStore;
#[cfg(feature = "app-server")]
use loom_artifacts::file::FileBlobStore;
use loom_core::{ErrorKind, LoomError, ModelProvider};
#[cfg(feature = "app-server")]
use loom_ext::abi::UiBrokerBackend;
use loom_layout::WorkspaceLayout;
#[cfg(feature = "mcp")]
use loom_mcp::OAuthTokenStore;
use loom_protocol::WorkspaceInfo;
use loom_providers::{ApiKeyStore, ModelCatalog, ProviderFactory};
use loom_resources::{ResourceLoader, ResourceSet};
#[cfg(feature = "packages")]
use loom_runtime::PackageValidator;
use loom_runtime::catalog::{EnvKeys, resolve_model};
#[cfg(feature = "app-server")]
use loom_runtime::services::DEFAULT_SESSIONS_SUBDIR;
#[cfg(feature = "mcp")]
use loom_runtime::{McpConfig, McpConnectPolicy, McpSettings};
use loom_runtime::{
    ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionEventSink, SessionOptions,
    SessionPaths, SessionServices, options_api_key_store, try_build_catalog_with_base,
};
#[cfg(feature = "app-server")]
use loom_runtime::{app_server_factory, apply_persisted_model, model_list_summaries};
#[cfg(feature = "app-server")]
use loom_session::FileSessionStore;
use loom_session::{SessionStore, Summarizer};
#[cfg(feature = "app-server")]
use tokio::io::{AsyncRead, AsyncWrite};

use crate::session::EmbeddedSession;
#[cfg(feature = "app-server")]
use crate::ui_bridge::ExtUiBrokerAdapter;

/// Host hook invoked after [`EmbeddingBuilder`] populates a [`ServerConfig`],
/// letting embedders override capabilities, register custom RPC methods, or
/// extend search ignore lists.
#[cfg(feature = "app-server")]
pub type ServerConfigHook = Arc<dyn Fn(ServerConfig) -> ServerConfig + Send + Sync>;

/// No-op resource loader used by [`EmbeddingBuilder::in_memory`] so pure
/// in-memory sessions never probe the filesystem for skills, prompts, or themes.
struct EmptyResourceLoader;

impl ResourceLoader for EmptyResourceLoader {
    fn load(&self, _layout: &WorkspaceLayout, _project_trusted: bool) -> ResourceSet {
        ResourceSet::default()
    }
}

/// Session extension host selection for directly built and served sessions.
#[derive(Clone)]
pub enum ExtensionHostOption {
    /// Use the bundled isolated Lua adapter when the `scripting` feature is
    /// enabled; otherwise leave extensions enabled for preloaded/composite
    /// hosts without injecting a default adapter.
    Default,
    /// Disable extension host loading, including preloaded and composite hosts.
    Disabled,
    /// Install a host-supplied [`loom_runtime::ExtensionHostSpec`].
    #[cfg(feature = "extensions")]
    Custom(Box<loom_runtime::ExtensionHostSpec>),
}

#[cfg(feature = "scripting")]
struct LuaExtensionSource;

#[cfg(feature = "scripting")]
#[async_trait::async_trait]
impl loom_runtime::RuntimeExtensionSource for LuaExtensionSource {
    async fn discover(
        &self,
        ctx: &loom_runtime::ExtensionSourceContext,
    ) -> Result<loom_runtime::ExtensionSourceOutput, LoomError> {
        let host_caps: Vec<String> = ctx
            .host_capabilities
            .tokens()
            .iter()
            .map(str::to_string)
            .collect();
        let result = loom_script::discover_lua_specs(
            &ctx.layout,
            ctx.workspace_trusted,
            None,
            &ctx.package_dirs,
            &host_caps,
            &ctx.extension_configs,
        );
        Ok(loom_runtime::ExtensionSourceOutput::new(result.specs)
            .with_load_errors(result.load_errors))
    }
}

#[cfg(feature = "extensions")]
fn default_extension_host_spec() -> Option<loom_runtime::ExtensionHostSpec> {
    #[cfg(feature = "scripting")]
    {
        Some(
            loom_runtime::ExtensionHostSpec::new()
                .with_default_runtime("lua")
                .with_adapter_factory(|ctx| {
                    Arc::new(
                        loom_script::LuaRuntimeAdapter::new()
                            .with_model_catalog(ctx.model_catalog.clone()),
                    )
                })
                .with_source(Arc::new(LuaExtensionSource)),
        )
    }
    #[cfg(not(feature = "scripting"))]
    {
        None
    }
}

#[cfg(feature = "packages")]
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
    in_memory: bool,
    config: Option<RuntimeConfig>,
    config_dir: Option<PathBuf>,
    provider: Option<Arc<dyn ModelProvider>>,
    provider_factory: Option<Arc<ProviderFactory>>,
    model_catalog: Option<ModelCatalog>,
    resource_loader: Option<Arc<dyn ResourceLoader>>,
    session_store: Option<Arc<dyn SessionStore>>,
    blob_store: Option<Arc<dyn BlobStore>>,
    summarizer: Option<Arc<dyn Summarizer>>,
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    #[cfg(feature = "mcp")]
    mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    #[cfg(feature = "mcp")]
    mcp_config: Option<McpConfig>,
    #[cfg(feature = "mcp")]
    mcp_connect_policy: McpConnectPolicy,
    clock: Option<Arc<dyn loom_runtime::Clock>>,
    event_sink: Option<Arc<dyn SessionEventSink>>,
    observability_sink: Option<Arc<dyn loom_core::ObservabilitySink>>,
    extension_host: Option<ExtensionHostOption>,
    #[cfg(feature = "extensions")]
    composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    extension_features: Vec<String>,
    custom_permission_modes: Vec<String>,
    #[cfg(feature = "packages")]
    package_validator: Option<Arc<dyn PackageValidator>>,
    #[cfg(feature = "tasks")]
    task_registry: Option<Arc<loom_tasks::TaskRegistry>>,
    hooks: RuntimeHooks,
    #[cfg(feature = "app-server")]
    ui_broker: Option<Arc<dyn UiBrokerBackend>>,
    #[cfg(feature = "app-server")]
    host_ui_broker: Option<Arc<dyn HostUiBroker>>,
    #[cfg(feature = "app-server")]
    journal_dir: Option<PathBuf>,
    #[cfg(feature = "app-server")]
    server_name: Option<String>,
    #[cfg(feature = "app-server")]
    server_version: Option<String>,
    workspace_info: Option<WorkspaceInfo>,
    #[cfg(feature = "app-server")]
    extension_ui_timeout: Option<Duration>,
    #[cfg(feature = "app-server")]
    server_capabilities: Option<BackendCapabilities>,
    #[cfg(feature = "app-server")]
    server_config_hook: Option<ServerConfigHook>,
    #[cfg(feature = "app-server")]
    ownership: Option<Arc<loom_app_server::SessionOwnershipRegistry>>,
}

impl EmbeddingBuilder {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            state_dir_name: None,
            in_memory: false,
            config: None,
            config_dir: None,
            provider: None,
            provider_factory: None,
            model_catalog: None,
            resource_loader: None,
            session_store: None,
            blob_store: None,
            summarizer: None,
            api_key_store: None,
            #[cfg(feature = "mcp")]
            mcp_oauth_store: None,
            #[cfg(feature = "mcp")]
            mcp_config: None,
            #[cfg(feature = "mcp")]
            mcp_connect_policy: McpConnectPolicy::default(),
            clock: None,
            event_sink: None,
            observability_sink: None,
            extension_host: None,
            #[cfg(feature = "extensions")]
            composite_host: None,
            extension_features: Vec::new(),
            custom_permission_modes: Vec::new(),
            #[cfg(feature = "packages")]
            package_validator: None,
            #[cfg(feature = "tasks")]
            task_registry: None,
            hooks: RuntimeHooks::default(),
            #[cfg(feature = "app-server")]
            ui_broker: None,
            #[cfg(feature = "app-server")]
            host_ui_broker: None,
            #[cfg(feature = "app-server")]
            journal_dir: None,
            #[cfg(feature = "app-server")]
            server_name: None,
            #[cfg(feature = "app-server")]
            server_version: None,
            workspace_info: None,
            #[cfg(feature = "app-server")]
            extension_ui_timeout: None,
            #[cfg(feature = "app-server")]
            server_capabilities: None,
            #[cfg(feature = "app-server")]
            server_config_hook: None,
            #[cfg(feature = "app-server")]
            ownership: None,
        }
    }

    /// Creates a workspace-less builder for pure in-memory sessions.
    ///
    /// Hosts do not need a workspace root or `state_dir_name`. Both a session
    /// store and a blob store must be injected (for example
    /// `MemorySessionStore` and `MemoryBlobStore`), resource discovery defaults
    /// to an empty in-memory loader, and extensions default to disabled.
    pub fn in_memory() -> Self {
        let mut builder = Self::new(PathBuf::new());
        builder.in_memory = true;
        builder.extension_host = Some(ExtensionHostOption::Disabled);
        builder
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns whether this builder was constructed in workspace-less in-memory
    /// mode via [`Self::in_memory`].
    pub fn is_in_memory(&self) -> bool {
        self.in_memory
    }

    /// Explicit project state directory name under the workspace root. The
    /// host must supply a non-empty name for workspace-backed builders; there
    /// is no facade default and path or session construction fails closed with
    /// a config error when unset.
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

    /// Installs a custom [`ProviderFactory`] for catalog defaults and provider
    /// construction. Supplying an empty [`ProviderFactory::new`] disables all
    /// built-in wire adapters.
    pub fn with_provider_factory(mut self, factory: Arc<ProviderFactory>) -> Self {
        self.provider_factory = Some(factory);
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

    #[cfg(feature = "mcp")]
    pub fn with_mcp_oauth_store(mut self, store: Arc<dyn OAuthTokenStore>) -> Self {
        self.mcp_oauth_store = Some(store);
        self
    }

    /// Supplies a host-constructed MCP configuration for sessions built from
    /// this builder.
    #[cfg(feature = "mcp")]
    pub fn with_mcp_config(mut self, config: McpConfig) -> Self {
        self.mcp_config = Some(config);
        self
    }

    /// Supplies parsed MCP server settings without reading files from disk.
    #[cfg(feature = "mcp")]
    pub fn with_mcp_settings(mut self, settings: McpSettings) -> Self {
        self.mcp_config = Some(McpConfig::settings(settings));
        self
    }

    /// Supplies MCP config file paths. The project path is loaded only when
    /// `project_trusted` is true.
    #[cfg(feature = "mcp")]
    pub fn with_mcp_config_paths(
        mut self,
        user_config_path: Option<PathBuf>,
        project_config_path: Option<PathBuf>,
        project_trusted: bool,
    ) -> Self {
        self.mcp_config = Some(McpConfig::paths(
            user_config_path,
            project_config_path,
            project_trusted,
        ));
        self
    }

    #[cfg(feature = "mcp")]
    pub fn with_mcp_connect_policy(mut self, policy: McpConnectPolicy) -> Self {
        self.mcp_connect_policy = policy;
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

    pub fn with_observability_sink(mut self, sink: Arc<dyn loom_core::ObservabilitySink>) -> Self {
        self.observability_sink = Some(sink);
        self
    }

    pub fn without_observability_sink(mut self) -> Self {
        self.observability_sink = None;
        self
    }

    /// Injects host seams (tools, prompt assembly, hooks, middleware, plan
    /// state, command handlers, compaction, permission policy) for sessions
    /// built from this builder.
    pub fn with_hooks(mut self, hooks: RuntimeHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Registers the standard base tool set (`read`, `write`, `edit`, `bash`,
    /// `glob`, `grep`) bound to this builder's workspace root using default
    /// local backends and image limits.
    #[cfg(feature = "tools")]
    pub fn with_default_tools(self) -> Self {
        self.with_tools_config(loom_tools::BaseToolsConfig::default())
    }

    /// Registers the standard base tool set bound to this builder's workspace
    /// root using the supplied [`loom_tools::BaseToolsConfig`] (for example to
    /// replace the shell or search backend or tighten image limits).
    #[cfg(feature = "tools")]
    pub fn with_tools_config(mut self, config: loom_tools::BaseToolsConfig) -> Self {
        let tools = loom_tools::base_tools(self.workspace.clone(), config);
        self.hooks.base_tools.extend(tools);
        self
    }

    /// Selects the extension host used by sessions built from this builder.
    pub fn with_extension_host(mut self, option: ExtensionHostOption) -> Self {
        if matches!(option, ExtensionHostOption::Disabled) {
            #[cfg(feature = "extensions")]
            {
                self.composite_host = None;
            }
        }
        self.extension_host = Some(option);
        self
    }

    /// Injects a custom [`loom_runtime::ExtensionHostSpec`] for sessions built
    /// from this builder.
    #[cfg(feature = "extensions")]
    pub fn with_extension_host_spec(mut self, spec: loom_runtime::ExtensionHostSpec) -> Self {
        self.extension_host = Some(ExtensionHostOption::Custom(Box::new(spec)));
        self
    }

    /// Attaches a preloaded [`loom_runtime::RuntimeExtensionController`] to
    /// sessions built from this builder.
    #[cfg(feature = "extensions")]
    pub fn with_extension_controller(
        mut self,
        controller: Arc<loom_runtime::RuntimeExtensionController>,
    ) -> Self {
        self.extension_host = Some(ExtensionHostOption::Custom(Box::new(
            loom_runtime::ExtensionHostSpec::from_controller(controller),
        )));
        self
    }

    /// Attaches a microkernel [`loom_ext_host::CompositeExtensionHost`] to
    /// sessions built from this builder.
    #[cfg(feature = "extensions")]
    pub fn with_composite_host(mut self, host: Arc<loom_ext_host::CompositeExtensionHost>) -> Self {
        self.composite_host = Some(host);
        if matches!(self.extension_host, Some(ExtensionHostOption::Disabled)) {
            self.extension_host = Some(ExtensionHostOption::Default);
        }
        self
    }

    /// Sets host-provided feature names advertised as `feature:<name>` tokens
    /// in extension host capabilities.
    pub fn with_extension_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extension_features = features.into_iter().map(Into::into).collect();
        self
    }

    /// Adds one host-provided feature name (if not already present).
    pub fn with_extension_feature(mut self, feature: impl Into<String>) -> Self {
        let feature = feature.into();
        if !self.extension_features.contains(&feature) {
            self.extension_features.push(feature);
        }
        self
    }

    /// Registers host-specific custom permission mode names accepted alongside
    /// `PermissionMode::BUILTIN_MODES`.
    pub fn with_custom_permission_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.custom_permission_modes = modes.into_iter().map(Into::into).collect();
        self
    }

    /// Disables extensions for sessions built from this builder.
    pub fn without_extensions(mut self) -> Self {
        self.extension_host = Some(ExtensionHostOption::Disabled);
        #[cfg(feature = "extensions")]
        {
            self.composite_host = None;
        }
        self
    }

    /// Overrides the package entry validator. When unset, the bundled Lua
    /// validator is used if the `scripting` feature is enabled.
    #[cfg(feature = "packages")]
    pub fn with_package_validator(mut self, validator: Arc<dyn PackageValidator>) -> Self {
        self.package_validator = Some(validator);
        self
    }

    /// Attaches an optional [`loom_tasks::TaskRegistry`] to sessions built from
    /// this builder.
    #[cfg(feature = "tasks")]
    pub fn with_task_registry(mut self, registry: Arc<loom_tasks::TaskRegistry>) -> Self {
        self.task_registry = Some(registry);
        self
    }

    /// Effective extension host option (defaulting to [`ExtensionHostOption::Default`]).
    pub fn extension_host_option(&self) -> ExtensionHostOption {
        self.extension_host
            .clone()
            .unwrap_or(ExtensionHostOption::Default)
    }

    /// Installs an ABI UI broker backend on directly built sessions.
    /// Served app-server sessions use the protocol broker instead.
    #[cfg(feature = "app-server")]
    pub fn with_ui_broker(mut self, broker: Arc<dyn UiBrokerBackend>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    /// Installs a host-facing app-server UI broker. Takes precedence over
    /// `with_ui_broker` when both are supplied.
    #[cfg(feature = "app-server")]
    pub fn with_host_ui_broker(mut self, broker: Arc<dyn HostUiBroker>) -> Self {
        self.host_ui_broker = Some(broker);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_journal_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.journal_dir = Some(dir.into());
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_server_info(mut self, name: impl Into<String>, version: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self.server_version = Some(version.into());
        self
    }

    pub fn with_workspace_info(mut self, info: WorkspaceInfo) -> Self {
        self.workspace_info = Some(info);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_extension_ui_timeout(mut self, timeout: Duration) -> Self {
        self.extension_ui_timeout = Some(timeout);
        self
    }

    /// Overrides the [`BackendCapabilities`] advertised by app-server
    /// `initialize` and used for method gating.
    #[cfg(feature = "app-server")]
    pub fn with_server_capabilities(mut self, capabilities: BackendCapabilities) -> Self {
        self.server_capabilities = Some(capabilities);
        self
    }

    /// Shares a server-level [`loom_app_server::SessionOwnershipRegistry`]
    /// across multiple embedded app-server connections.
    #[cfg(feature = "app-server")]
    pub fn with_ownership(
        mut self,
        ownership: Arc<loom_app_server::SessionOwnershipRegistry>,
    ) -> Self {
        self.ownership = Some(ownership);
        self
    }

    /// Installs a hook to customize the built [`ServerConfig`] (for example to
    /// register custom RPC methods or append extra ignored search names).
    #[cfg(feature = "app-server")]
    pub fn with_server_config_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn(ServerConfig) -> ServerConfig + Send + Sync + 'static,
    {
        self.server_config_hook = Some(Arc::new(hook));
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
    /// and config directory. Fails closed when no state dir name was supplied
    /// for workspace-backed builders, or when required in-memory stores are
    /// absent in [`Self::in_memory`] mode.
    pub fn session_paths(&self) -> Result<SessionPaths, LoomError> {
        let state_dir_name = if self.in_memory {
            if self.session_store.is_none() || self.blob_store.is_none() {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    "in-memory mode requires both session_store and blob_store",
                ));
            }
            self.state_dir_name.as_deref().unwrap_or_default()
        } else {
            self.resolved_state_dir_name()?
        };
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
        #[cfg(feature = "mcp")]
        if let Some(store) = &self.mcp_oauth_store {
            options = options.with_mcp_oauth_store(store.clone());
        }
        #[cfg(feature = "mcp")]
        if let Some(config) = &self.mcp_config {
            options = options.with_mcp_config(config.clone());
        }
        #[cfg(feature = "mcp")]
        {
            options = options.with_mcp_connect_policy(self.mcp_connect_policy);
        }
        if let Some(dir) = &self.config_dir {
            options = options.with_config_dir(dir.clone());
        }
        if let Some(clock) = &self.clock {
            options = options.with_clock(clock.clone());
        }
        if let Some(factory) = &self.provider_factory {
            options = options.with_provider_factory(factory.clone());
        }
        if let Some(catalog) = &self.model_catalog {
            options = options.with_model_catalog(catalog.clone());
        }
        if let Some(loader) = &self.resource_loader {
            options = options.with_resource_loader(loader.clone());
        } else if self.in_memory {
            options = options.with_resource_loader(Arc::new(EmptyResourceLoader));
        }
        if let Some(sink) = &self.event_sink {
            options = options.with_event_sink(sink.clone());
        }
        if let Some(sink) = &self.observability_sink {
            options = options.with_observability_sink(sink.clone());
        }
        let ext_option = self.extension_host_option();
        #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
        let mut features = self.extension_features.clone();
        let mut options = match &ext_option {
            ExtensionHostOption::Default => {
                #[cfg(feature = "extensions")]
                {
                    match default_extension_host_spec() {
                        Some(spec) => {
                            #[cfg(feature = "scripting")]
                            if !features.iter().any(|feature| feature == "scripting") {
                                features.push("scripting".to_string());
                            }
                            options.with_extension_host_spec(spec)
                        }
                        None => options,
                    }
                }
                #[cfg(not(feature = "extensions"))]
                {
                    options
                }
            }
            ExtensionHostOption::Disabled => options.without_extensions(),
            #[cfg(feature = "extensions")]
            ExtensionHostOption::Custom(spec) => options.with_extension_host_spec((**spec).clone()),
        };
        #[cfg(feature = "extensions")]
        if !matches!(ext_option, ExtensionHostOption::Disabled)
            && let Some(composite) = &self.composite_host
        {
            options = options.with_composite_host(composite.clone());
        }
        if !features.is_empty() {
            options = options.with_extension_features(features);
        }
        if !self.custom_permission_modes.is_empty() {
            options = options.with_custom_permission_modes(self.custom_permission_modes.clone());
        }
        #[cfg(feature = "packages")]
        {
            options = match &self.package_validator {
                Some(validator) => options.with_package_validator(validator.clone()),
                None => match default_package_validator() {
                    Some(validator) => options.with_package_validator(validator),
                    None => options,
                },
            };
        }
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry {
            options = options.with_task_registry(registry.clone());
        }
        options
    }

    fn base_catalog(&self, options: &SessionOptions) -> ModelCatalog {
        options.model_catalog.clone().unwrap_or_else(|| {
            options
                .provider_factory
                .as_ref()
                .map_or_else(ModelCatalog::builtin, |factory| factory.builtin_catalog())
        })
    }

    fn env_lookup(options: &SessionOptions) -> Arc<dyn ApiKeyStore> {
        options_api_key_store(options)
    }

    #[cfg(feature = "app-server")]
    fn host_broker(&self) -> Option<Arc<dyn HostUiBroker>> {
        if let Some(broker) = &self.host_ui_broker {
            return Some(broker.clone());
        }
        self.ui_broker.as_ref().map(|broker| {
            Arc::new(ExtUiBrokerAdapter::new(broker.clone())) as Arc<dyn HostUiBroker>
        })
    }

    #[cfg(feature = "app-server")]
    fn install_broker(&self, session: &mut RuntimeSession) {
        if let Some(broker) = self.host_broker() {
            session.set_extension_ui_broker(Some(broker));
        }
    }

    #[cfg(not(feature = "app-server"))]
    fn install_broker(&self, _session: &mut RuntimeSession) {}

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
            #[cfg(feature = "app-server")]
            apply_persisted_model(&mut config, &catalog, &existing);
            #[cfg(not(feature = "app-server"))]
            apply_persisted_model_local(&mut config, &catalog, &existing);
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
    /// Fails closed when no state dir name was supplied on workspace-backed
    /// builders.
    #[cfg(feature = "app-server")]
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

    #[cfg(feature = "app-server")]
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

    #[cfg(feature = "app-server")]
    fn derived_capabilities(&self, runtime_config: &RuntimeConfig) -> BackendCapabilities {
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
        capabilities.plan = self.hooks.plan_state.is_some();
        for mode in &self.custom_permission_modes {
            capabilities = capabilities.with_permission_mode(mode.clone());
        }
        for mode in &self.hooks.custom_permission_modes {
            capabilities = capabilities.with_permission_mode(mode.clone());
        }
        capabilities
    }

    #[cfg(feature = "app-server")]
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
            config = config.with_workspace(self.workspace_info());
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

    #[cfg(feature = "app-server")]
    fn default_base_catalog(&self) -> ModelCatalog {
        self.model_catalog.clone().unwrap_or_else(|| {
            self.provider_factory
                .as_ref()
                .map_or_else(ModelCatalog::builtin, |factory| factory.builtin_catalog())
        })
    }

    #[cfg(feature = "app-server")]
    fn effective_catalog(&self, config: &RuntimeConfig) -> Result<ModelCatalog, LoomError> {
        let base = self.default_base_catalog();
        try_build_catalog_with_base(config, base)
    }

    /// Server configuration for the app-server protocol using configured
    /// stores, model catalog, workspace metadata, and journal directory. Fails
    /// closed when no state dir name was supplied on workspace-backed builders;
    /// catalog errors yield an empty model list (use [`Self::try_server_config`]
    /// to surface them).
    #[cfg(feature = "app-server")]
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
    #[cfg(feature = "app-server")]
    pub fn try_server_config(&self) -> Result<ServerConfig, LoomError> {
        let config = self.effective_config();
        let catalog = self.effective_catalog(&config)?;
        let summaries = model_list_summaries(&catalog);
        let models: loom_app_server::server::ModelListSource = Arc::new(move || summaries.clone());
        self.build_server_config(models)
    }

    /// Serves the app-server protocol over any async byte stream using this
    /// builder's session factory and server config.
    #[cfg(feature = "app-server")]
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

#[cfg(not(feature = "app-server"))]
fn apply_persisted_model_local(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    session: &loom_session::Session,
) -> bool {
    let Some((model, provider)) = session.current_path().ok().and_then(|path| {
        path.iter().rev().find_map(|entry| match &entry.kind {
            loom_session::EntryKind::ModelChange { model, provider } => {
                Some((model.clone(), provider.clone()))
            }
            _ => None,
        })
    }) else {
        return false;
    };
    if catalog.get(&model).is_some() {
        config.model = Some(model);
        config.provider = provider;
        true
    } else {
        false
    }
}

/// Entry point for constructing an embedding builder.
pub struct Embedding;

impl Embedding {
    pub fn builder(workspace: impl Into<PathBuf>) -> EmbeddingBuilder {
        EmbeddingBuilder::new(workspace)
    }

    pub fn in_memory() -> EmbeddingBuilder {
        EmbeddingBuilder::in_memory()
    }
}
