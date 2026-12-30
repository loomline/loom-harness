//! Embedding builder and app-server composition over generic harness APIs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "app-server")]
use std::time::Duration;

#[cfg(feature = "app-server")]
use loom_app_server::{BackendCapabilities, ExtensionUiBroker as HostUiBroker, ServerConfig};
use loom_artifacts::BlobStore;
use loom_core::{ErrorKind, LoomError, ModelProvider};
#[cfg(feature = "app-server")]
use loom_ext::abi::UiBrokerBackend;
use loom_layout::WorkspaceLayout;
#[cfg(feature = "mcp")]
use loom_mcp::OAuthTokenStore;
use loom_protocol::WorkspaceInfo;
use loom_providers::{ApiKeyStore, AuthProvider, CredentialStore, ModelCatalog, ProviderFactory};
use loom_resources::{
    ResourceLoader, ResourceSet, SkillBodyReader, SkillIndexRenderer, SkillLoadCache,
};
#[cfg(feature = "packages")]
use loom_runtime::PackageValidator;
use loom_runtime::apply_persisted_model;
use loom_runtime::catalog::EnvKeys;
#[cfg(feature = "mcp")]
use loom_runtime::{McpConfig, McpConnectPolicy, McpSettings};
use loom_runtime::{
    ModelResolveRequest, ModelResolver, ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSession,
    SessionEventSink, SessionOptions, SessionPaths, SessionServices, SkillsRuntimeConfig,
    TokenCounter, options_api_key_store, try_build_catalog_with_base,
};
use loom_session::{SessionStore, Summarizer};

use crate::session::EmbeddedSession;
#[cfg(feature = "app-server")]
use crate::ui_bridge::ExtUiBrokerAdapter;

/// Host hook invoked after [`EmbeddingBuilder`] populates a [`ServerConfig`],
/// letting embedders override capabilities, register custom RPC methods, or
/// extend search ignore lists.
#[cfg(feature = "app-server")]
pub type ServerConfigHook = Arc<dyn Fn(ServerConfig) -> ServerConfig + Send + Sync>;

/// Factory constructing per-session [`RuntimeHooks`] for each session built or
/// resumed by [`EmbeddingBuilder`].
#[cfg(feature = "app-server")]
pub type HooksFactory = Arc<dyn Fn(&loom_app_server::BackendRequest) -> RuntimeHooks + Send + Sync>;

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
        let result = loom_script::discover_lua_specs_with_satisfied_deps(
            &ctx.layout,
            ctx.workspace_trusted,
            None,
            &ctx.package_dirs,
            &host_caps,
            &ctx.extension_configs,
            &ctx.satisfied_dependencies,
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
    pub(crate) workspace: PathBuf,
    pub(crate) state_dir_name: Option<String>,
    pub(crate) in_memory: bool,
    config: Option<RuntimeConfig>,
    config_dir: Option<PathBuf>,
    pub(crate) provider: Option<Arc<dyn ModelProvider>>,
    pub(crate) provider_factory: Option<Arc<ProviderFactory>>,
    pub(crate) model_catalog: Option<ModelCatalog>,
    resource_loader: Option<Arc<dyn ResourceLoader>>,
    pub(crate) session_store: Option<Arc<dyn SessionStore>>,
    pub(crate) blob_store: Option<Arc<dyn BlobStore>>,
    summarizer: Option<Arc<dyn Summarizer>>,
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    provider_oauth_store: Option<Arc<dyn CredentialStore>>,
    provider_auth: Option<Arc<dyn AuthProvider>>,
    model_resolver: Option<Arc<dyn ModelResolver>>,
    token_counter: Option<Arc<dyn TokenCounter>>,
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
    #[cfg(feature = "extensions")]
    subagent_port: Option<Arc<dyn loom_runtime::SubagentControlPort>>,
    #[cfg(all(feature = "extensions", feature = "collab"))]
    collab_board: Option<Arc<loom_collab::SharedBoardService>>,
    #[cfg(all(feature = "extensions", feature = "collab"))]
    collab_milestones: Option<Arc<loom_collab::MilestoneArtifactStore>>,
    extension_features: Vec<String>,
    pub(crate) custom_permission_modes: Vec<String>,
    #[cfg(feature = "packages")]
    package_validator: Option<Arc<dyn PackageValidator>>,
    #[cfg(feature = "tasks")]
    task_registry: Option<Arc<loom_tasks::TaskRegistry>>,
    #[cfg(feature = "tasks")]
    pub(crate) task_backend: Option<Arc<dyn loom_tasks::TaskBackend>>,
    #[cfg(feature = "tools")]
    pub(crate) tools_config: Option<loom_tools::BaseToolsConfig>,
    pub(crate) contributors: Vec<crate::execution_contributor::BuilderContributor>,
    pub(crate) hooks: RuntimeHooks,
    #[cfg(feature = "app-server")]
    pub(crate) hooks_factory: Option<HooksFactory>,
    #[cfg(feature = "app-server")]
    pub(crate) approval_recorder: Option<Arc<dyn loom_app_server::ApprovalRecorder>>,
    #[cfg(feature = "app-server")]
    pub(crate) active_subagents: Option<loom_runtime::app_server::ActiveSubagentCounter>,
    #[cfg(feature = "app-server")]
    pub(crate) subsession_control: Option<Arc<dyn loom_app_server::SubsessionControl>>,
    #[cfg(feature = "app-server")]
    ui_broker: Option<Arc<dyn UiBrokerBackend>>,
    #[cfg(feature = "app-server")]
    host_ui_broker: Option<Arc<dyn HostUiBroker>>,
    #[cfg(feature = "app-server")]
    pub(crate) journal_dir: Option<PathBuf>,
    #[cfg(feature = "app-server")]
    pub(crate) server_name: Option<String>,
    #[cfg(feature = "app-server")]
    pub(crate) server_version: Option<String>,
    pub(crate) workspace_info: Option<WorkspaceInfo>,
    #[cfg(feature = "app-server")]
    pub(crate) extension_ui_timeout: Option<Duration>,
    #[cfg(feature = "app-server")]
    pub(crate) server_capabilities: Option<BackendCapabilities>,
    #[cfg(feature = "app-server")]
    pub(crate) server_config_hook: Option<ServerConfigHook>,
    #[cfg(feature = "app-server")]
    pub(crate) ownership: Option<Arc<loom_app_server::SessionOwnershipRegistry>>,
    #[cfg(feature = "app-server")]
    pub(crate) action_authorizer: Option<Arc<dyn loom_app_server::ActionAuthorizer>>,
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
            provider_oauth_store: None,
            provider_auth: None,
            model_resolver: None,
            token_counter: None,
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
            #[cfg(feature = "extensions")]
            subagent_port: None,
            #[cfg(all(feature = "extensions", feature = "collab"))]
            collab_board: None,
            #[cfg(all(feature = "extensions", feature = "collab"))]
            collab_milestones: None,
            extension_features: Vec::new(),
            custom_permission_modes: Vec::new(),
            #[cfg(feature = "packages")]
            package_validator: None,
            #[cfg(feature = "tasks")]
            task_registry: None,
            #[cfg(feature = "tasks")]
            task_backend: None,
            #[cfg(feature = "tools")]
            tools_config: None,
            contributors: Vec::new(),
            hooks: RuntimeHooks::default(),
            #[cfg(feature = "app-server")]
            hooks_factory: None,
            #[cfg(feature = "app-server")]
            approval_recorder: None,
            #[cfg(feature = "app-server")]
            active_subagents: None,
            #[cfg(feature = "app-server")]
            subsession_control: None,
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
            #[cfg(feature = "app-server")]
            action_authorizer: None,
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

    pub fn with_provider_oauth_store(mut self, store: Arc<dyn CredentialStore>) -> Self {
        self.provider_oauth_store = Some(store);
        self
    }

    pub fn with_provider_auth(mut self, auth: Arc<dyn AuthProvider>) -> Self {
        self.provider_auth = Some(auth);
        self
    }

    pub fn with_model_resolver(mut self, resolver: Arc<dyn ModelResolver>) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    pub fn with_token_counter(mut self, counter: Arc<dyn TokenCounter>) -> Self {
        self.token_counter = Some(counter);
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

    /// Injects host seams (tools, prompt assembly, hooks, middleware,
    /// command handlers, compaction, permission policy) for sessions
    /// built from this builder.
    pub fn with_hooks(mut self, hooks: RuntimeHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Installs a per-session [`RuntimeHooks`] factory used when creating or
    /// resuming sessions through [`Self::session_factory`],
    /// [`Self::serve_app_server`], [`Self::build_session`], or
    /// [`Self::resume_session`].
    #[cfg(feature = "app-server")]
    pub fn with_hooks_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&loom_app_server::BackendRequest) -> RuntimeHooks + Send + Sync + 'static,
    {
        self.hooks_factory = Some(Arc::new(factory));
        self
    }

    /// Installs an [`loom_app_server::ApprovalRecorder`] forwarded to every
    /// [`loom_runtime::RuntimeSessionBackend`] created by
    /// [`Self::session_factory`].
    #[cfg(feature = "app-server")]
    pub fn with_approval_recorder(
        mut self,
        recorder: Arc<dyn loom_app_server::ApprovalRecorder>,
    ) -> Self {
        self.approval_recorder = Some(recorder);
        self
    }

    /// Installs an [`loom_runtime::app_server::ActiveSubagentCounter`] forwarded to every
    /// [`loom_runtime::RuntimeSessionBackend`] created by
    /// [`Self::session_factory`].
    #[cfg(feature = "app-server")]
    pub fn with_active_subagents_counter(
        mut self,
        counter: loom_runtime::app_server::ActiveSubagentCounter,
    ) -> Self {
        self.active_subagents = Some(counter);
        self
    }

    /// Installs a [`loom_app_server::SubsessionControl`] handle forwarded to
    /// every [`loom_runtime::RuntimeSessionBackend`] created by
    /// [`Self::session_factory`].
    #[cfg(feature = "app-server")]
    pub fn with_subsession_control(
        mut self,
        control: Arc<dyn loom_app_server::SubsessionControl>,
    ) -> Self {
        self.subsession_control = Some(control);
        self
    }

    /// Completely disables skills (disk discovery, `SkillTool`, S0 `# Skills`,
    /// `/skill:*` commands, and skill metadata diagnostics).
    pub fn without_skills(mut self) -> Self {
        self.hooks = self.hooks.without_skills();
        self
    }

    /// Configures skills runtime behavior (auto-registration, S0 prompt
    /// injection, body paging/file caps, bundle manifest limits, deduplication).
    pub fn with_skills_config(mut self, config: SkillsRuntimeConfig) -> Self {
        self.hooks = self.hooks.with_skills_config(config);
        self
    }

    /// Replaces the default S0 [`SkillIndexRenderer`] strategy.
    pub fn with_skill_index_renderer(mut self, renderer: Arc<dyn SkillIndexRenderer>) -> Self {
        self.hooks = self.hooks.with_skill_index_renderer(renderer);
        self
    }

    /// Replaces the default [`SkillBodyReader`] strategy used by `SkillTool`
    /// and `/skill:<name>` expansion.
    pub fn with_skill_body_reader(mut self, reader: Arc<dyn SkillBodyReader>) -> Self {
        self.hooks = self.hooks.with_skill_body_reader(reader);
        self
    }

    /// Replaces the default session [`SkillLoadCache`] strategy.
    pub fn with_skill_load_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.hooks = self.hooks.with_skill_load_cache(cache);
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
    ///
    /// When [`ExecutionContributor`](crate::ExecutionContributor)s are
    /// registered, they receive this config to wrap or replace before tools
    /// are built.
    #[cfg(feature = "tools")]
    pub fn with_tools_config(mut self, config: loom_tools::BaseToolsConfig) -> Self {
        self.tools_config = Some(config);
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

    /// Attaches a [`loom_runtime::SubagentControlPort`] wired into the
    /// `subagent` ABI host service when extensions are enabled.
    #[cfg(feature = "extensions")]
    pub fn with_subagent_runtime(
        mut self,
        port: Arc<dyn loom_runtime::SubagentControlPort>,
    ) -> Self {
        self.subagent_port = Some(port);
        self
    }

    /// Attaches collaboration board and optional milestone artifact stores
    /// wired into the `board` and `artifacts` ABI host services when
    /// extensions are enabled.
    #[cfg(all(feature = "extensions", feature = "collab"))]
    pub fn with_collab(
        mut self,
        board: Arc<loom_collab::SharedBoardService>,
        milestones: Option<Arc<loom_collab::MilestoneArtifactStore>>,
    ) -> Self {
        self.collab_board = Some(board);
        self.collab_milestones = milestones;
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

    /// Installs an [`loom_app_server::ActionAuthorizer`] gating `command/run`
    /// and custom extension RPC (`ext/*`) dispatch.
    #[cfg(feature = "app-server")]
    pub fn with_action_authorizer(
        mut self,
        authorizer: Arc<dyn loom_app_server::ActionAuthorizer>,
    ) -> Self {
        self.action_authorizer = Some(authorizer);
        self
    }

    /// Disables non-tool privileged action authorization (pass-through).
    #[cfg(feature = "app-server")]
    pub fn without_action_authorizer(mut self) -> Self {
        self.action_authorizer = None;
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

    pub(crate) fn effective_config(&self) -> RuntimeConfig {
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
        if let Some(store) = &self.provider_oauth_store {
            options = options.with_provider_oauth_store(store.clone());
        }
        if let Some(auth) = &self.provider_auth {
            options = options.with_provider_auth(auth.clone());
        }
        if let Some(resolver) = &self.model_resolver {
            options = options.with_model_resolver(resolver.clone());
        }
        if let Some(counter) = &self.token_counter {
            options = options.with_token_counter(counter.clone());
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
                    let mut spec = default_extension_host_spec();
                    #[cfg(feature = "scripting")]
                    if spec.is_some() && !features.iter().any(|feature| feature == "scripting") {
                        features.push("scripting".to_string());
                    }
                    if self.has_attached_abi_services() && spec.is_none() {
                        spec = Some(loom_runtime::ExtensionHostSpec::new());
                    }
                    match spec {
                        Some(mut spec) => {
                            self.apply_abi_services(&mut spec);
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
            ExtensionHostOption::Custom(spec) => {
                let mut spec = (**spec).clone();
                self.apply_abi_services(&mut spec);
                options.with_extension_host_spec(spec)
            }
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

    #[cfg(feature = "extensions")]
    fn has_attached_abi_services(&self) -> bool {
        if self.subagent_port.is_some() {
            return true;
        }
        #[cfg(feature = "collab")]
        if self.collab_board.is_some() || self.collab_milestones.is_some() {
            return true;
        }
        false
    }

    #[cfg(feature = "extensions")]
    fn apply_abi_services(&self, spec: &mut loom_runtime::ExtensionHostSpec) {
        if let Some(port) = &self.subagent_port {
            spec.subagent_port = Some(Arc::clone(port));
        }
        #[cfg(feature = "collab")]
        if let Some(board) = &self.collab_board {
            spec.board = Some(Arc::clone(board));
        }
        #[cfg(feature = "collab")]
        if let Some(milestones) = &self.collab_milestones {
            spec.milestones = Some(Arc::clone(milestones));
        }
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
    pub(crate) fn install_broker(&self, session: &mut RuntimeSession) {
        if let Some(broker) = self.host_broker() {
            session.set_extension_ui_broker(Some(broker));
        }
    }

    #[cfg(not(feature = "app-server"))]
    pub(crate) fn install_broker(&self, _session: &mut RuntimeSession) {}

    pub(crate) fn resolve_for_builder(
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
        #[cfg(feature = "app-server")]
        let hooks = if let Some(factory) = &self.hooks_factory {
            let req = loom_app_server::BackendRequest {
                session_id: session_id.map(str::to_string),
                model: config.model.clone(),
                cwd: (!self.workspace.as_os_str().is_empty())
                    .then(|| self.workspace.display().to_string()),
                profile: None,
                capabilities: self.server_capabilities.clone().unwrap_or_default(),
            };
            factory(&req)
        } else {
            self.hooks.clone()
        };
        #[cfg(not(feature = "app-server"))]
        let hooks = self.hooks.clone();
        let env_keys = hooks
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
        let resolve_req = ModelResolveRequest::startup(&config, &catalog, &env_keys, "", &env);
        let resolved = services.model_resolver().resolve(&resolve_req)?;
        config.model = Some(resolved.model.clone());
        config.provider = Some(resolved.provider.clone());
        Ok((paths, config, resolved, options, hooks))
    }

    /// Creates a new session with all configured injectables.
    ///
    /// Fails closed when async contributors are registered; use
    /// [`Self::build_session_async`] in that case.
    pub fn build_session(&self) -> Result<EmbeddedSession, LoomError> {
        let (paths, config, resolved, mut options, mut hooks) = self.resolve_for_builder(None)?;
        crate::execution_contributor::ensure_no_async_contributors(&self.contributors, &hooks)?;
        self.apply_sync_overrides(&mut options, &mut hooks);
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
    ///
    /// Fails closed when async contributors are registered; use
    /// [`Self::resume_session_async`] in that case.
    pub fn resume_session(&self, session_id: &str) -> Result<EmbeddedSession, LoomError> {
        let (paths, config, resolved, mut options, mut hooks) =
            self.resolve_for_builder(Some(session_id))?;
        crate::execution_contributor::ensure_no_async_contributors(&self.contributors, &hooks)?;
        self.apply_sync_overrides(&mut options, &mut hooks);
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
