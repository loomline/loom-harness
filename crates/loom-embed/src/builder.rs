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
use loom_runtime::services::DEFAULT_SESSIONS_SUBDIR;
#[cfg(feature = "mcp")]
use loom_runtime::{McpConfig, McpConnectPolicy, McpSettings};
use loom_runtime::{
    ModelResolveRequest, ModelResolver, ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSession,
    SessionEventSink, SessionOptions, SessionPaths, SessionServices, SkillsRuntimeConfig,
    TokenCounter, options_api_key_store, try_build_catalog_with_base,
};
use loom_session::{
    AsyncFileSessionStore, DEFAULT_WRITER_QUEUE_CAPACITY, SessionStore, Summarizer,
};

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

/// Persistence mode for the default file-backed session store constructed by
/// [`EmbeddingBuilder`] when no custom [`SessionStore`] is injected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionPersistenceMode {
    /// Use synchronous [`loom_session::FileSessionStore`] commits on the
    /// calling thread.
    #[default]
    Sync,
    /// Use [`AsyncFileSessionStore`] with a bounded background writer queue of
    /// `queue_capacity.max(1)` commands.
    Async { queue_capacity: usize },
}

impl SessionPersistenceMode {
    /// Async file persistence using [`DEFAULT_WRITER_QUEUE_CAPACITY`].
    pub const fn async_default() -> Self {
        Self::Async {
            queue_capacity: DEFAULT_WRITER_QUEUE_CAPACITY,
        }
    }
}

pub(crate) struct ResolvedBuilder {
    pub(crate) paths: SessionPaths,
    pub(crate) config: RuntimeConfig,
    pub(crate) resolved: ResolvedModel,
    pub(crate) options: SessionOptions,
    pub(crate) hooks: RuntimeHooks,
    pub(crate) owned_async_store: Option<AsyncFileSessionStore>,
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
/// Embeds [`SessionOptions`] directly as the single authoritative store for
/// injectable services, stores, observers, and host capabilities while layering
/// extension-host defaults, execution contributors, and app-server wiring.
#[derive(Clone)]
pub struct EmbeddingBuilder {
    pub(crate) workspace: PathBuf,
    pub(crate) state_dir_name: Option<String>,
    pub(crate) in_memory: bool,
    config: Option<RuntimeConfig>,
    pub(crate) options: SessionOptions,
    pub(crate) session_persistence: SessionPersistenceMode,
    pub(crate) provider: Option<Arc<dyn ModelProvider>>,
    extension_host: Option<ExtensionHostOption>,
    #[cfg(feature = "extensions")]
    composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    #[cfg(feature = "extensions")]
    subagent_port: Option<Arc<dyn loom_runtime::SubagentControlPort>>,
    #[cfg(all(feature = "extensions", feature = "collab"))]
    collab_board: Option<Arc<loom_collab::SharedBoardService>>,
    #[cfg(all(feature = "extensions", feature = "collab"))]
    collab_milestones: Option<Arc<loom_collab::MilestoneArtifactStore>>,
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
            options: SessionOptions::new(),
            session_persistence: SessionPersistenceMode::Sync,
            provider: None,
            extension_host: None,
            #[cfg(feature = "extensions")]
            composite_host: None,
            #[cfg(feature = "extensions")]
            subagent_port: None,
            #[cfg(all(feature = "extensions", feature = "collab"))]
            collab_board: None,
            #[cfg(all(feature = "extensions", feature = "collab"))]
            collab_milestones: None,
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
    pub fn in_memory() -> Self {
        let mut builder = Self::new(PathBuf::new());
        builder.in_memory = true;
        builder.extension_host = Some(ExtensionHostOption::Disabled);
        builder
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn is_in_memory(&self) -> bool {
        self.in_memory
    }

    /// Replaces the embedded [`SessionOptions`].
    pub fn with_options(mut self, options: SessionOptions) -> Self {
        self.options = options;
        self
    }

    /// Mutates the embedded [`SessionOptions`] in place.
    pub fn configure_options(mut self, configure: impl FnOnce(&mut SessionOptions)) -> Self {
        configure(&mut self.options);
        self
    }

    /// Returns a reference to the embedded [`SessionOptions`].
    pub fn options(&self) -> &SessionOptions {
        &self.options
    }

    pub fn with_state_dir_name(mut self, name: impl Into<String>) -> Self {
        self.state_dir_name = Some(name.into());
        self
    }

    pub fn with_config(mut self, config: RuntimeConfig) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.options = self.options.with_config_dir(dir);
        self
    }

    pub fn with_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn with_provider_factory(mut self, factory: Arc<ProviderFactory>) -> Self {
        self.options = self.options.with_provider_factory(factory);
        self
    }

    pub fn with_model_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.options = self.options.with_model_catalog(catalog);
        self
    }

    pub fn with_resource_loader(mut self, loader: Arc<dyn ResourceLoader>) -> Self {
        self.options = self.options.with_resource_loader(loader);
        self
    }

    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.options = self.options.with_session_store(store);
        self
    }

    /// Configures persistence for the default file-backed session store used
    /// when no explicit [`SessionStore`] is injected via
    /// [`Self::with_session_store`] or `options.session_store`.
    pub fn with_session_persistence(mut self, mode: SessionPersistenceMode) -> Self {
        self.session_persistence = mode;
        self
    }

    /// Enables or disables [`AsyncFileSessionStore`] with
    /// [`DEFAULT_WRITER_QUEUE_CAPACITY`] for the default file-backed store.
    /// An explicit [`Self::with_session_store`] always takes precedence.
    pub fn with_async_session_store(mut self, enabled: bool) -> Self {
        self.session_persistence = if enabled {
            SessionPersistenceMode::async_default()
        } else {
            SessionPersistenceMode::Sync
        };
        self
    }

    /// Enables [`AsyncFileSessionStore`] with an explicit bounded queue
    /// capacity for the default file-backed store.
    pub fn with_async_file_session_store_capacity(mut self, queue_capacity: usize) -> Self {
        self.session_persistence = SessionPersistenceMode::Async { queue_capacity };
        self
    }

    /// Returns the configured persistence mode for the default file-backed
    /// session store.
    pub fn session_persistence(&self) -> SessionPersistenceMode {
        self.session_persistence
    }

    pub fn with_blob_store(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.options = self.options.with_blob_store(store);
        self
    }

    pub fn with_summarizer(mut self, summarizer: Arc<dyn Summarizer>) -> Self {
        self.options = self.options.with_summarizer(summarizer);
        self
    }

    pub fn with_api_key_store(mut self, store: Arc<dyn ApiKeyStore>) -> Self {
        self.options = self.options.with_api_key_store(store);
        self
    }

    pub fn with_provider_oauth_store(mut self, store: Arc<dyn CredentialStore>) -> Self {
        self.options = self.options.with_provider_oauth_store(store);
        self
    }

    pub fn with_provider_auth(mut self, auth: Arc<dyn AuthProvider>) -> Self {
        self.options = self.options.with_provider_auth(auth);
        self
    }

    pub fn with_model_resolver(mut self, resolver: Arc<dyn ModelResolver>) -> Self {
        self.options = self.options.with_model_resolver(resolver);
        self
    }

    pub fn with_token_counter(mut self, counter: Arc<dyn TokenCounter>) -> Self {
        self.options = self.options.with_token_counter(counter);
        self
    }

    #[cfg(feature = "mcp")]
    pub fn with_mcp_oauth_store(mut self, store: Arc<dyn OAuthTokenStore>) -> Self {
        self.options = self.options.with_mcp_oauth_store(store);
        self
    }

    #[cfg(feature = "mcp")]
    pub fn with_mcp_config(mut self, config: McpConfig) -> Self {
        self.options = self.options.with_mcp_config(config);
        self
    }

    #[cfg(feature = "mcp")]
    pub fn with_mcp_settings(mut self, settings: McpSettings) -> Self {
        self.options = self.options.with_mcp_settings(settings);
        self
    }

    #[cfg(feature = "mcp")]
    pub fn with_mcp_config_paths(
        mut self,
        user_config_path: Option<PathBuf>,
        project_config_path: Option<PathBuf>,
        project_trusted: bool,
    ) -> Self {
        self.options = self.options.with_mcp_config_paths(
            user_config_path,
            project_config_path,
            project_trusted,
        );
        self
    }

    #[cfg(feature = "mcp")]
    pub fn with_mcp_connect_policy(mut self, policy: McpConnectPolicy) -> Self {
        self.options = self.options.with_mcp_connect_policy(policy);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn loom_runtime::Clock>) -> Self {
        self.options = self.options.with_clock(clock);
        self
    }

    pub fn with_event_sink(mut self, sink: Arc<dyn SessionEventSink>) -> Self {
        self.options = self.options.with_event_sink(sink);
        self
    }

    pub fn with_context_report_observer(
        mut self,
        observer: Arc<dyn loom_runtime::ContextReportObserver>,
    ) -> Self {
        self.options = self.options.with_context_report_observer(observer);
        self
    }

    pub fn with_observability_sink(mut self, sink: Arc<dyn loom_core::ObservabilitySink>) -> Self {
        self.options = self.options.with_observability_sink(sink);
        self
    }

    pub fn without_observability_sink(mut self) -> Self {
        self.options = self.options.without_observability_sink();
        self
    }

    pub fn with_hooks(mut self, hooks: RuntimeHooks) -> Self {
        self.hooks = hooks;
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_hooks_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&loom_app_server::BackendRequest) -> RuntimeHooks + Send + Sync + 'static,
    {
        self.hooks_factory = Some(Arc::new(factory));
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_approval_recorder(
        mut self,
        recorder: Arc<dyn loom_app_server::ApprovalRecorder>,
    ) -> Self {
        self.approval_recorder = Some(recorder);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_active_subagents_counter(
        mut self,
        counter: loom_runtime::app_server::ActiveSubagentCounter,
    ) -> Self {
        self.active_subagents = Some(counter);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_subsession_control(
        mut self,
        control: Arc<dyn loom_app_server::SubsessionControl>,
    ) -> Self {
        self.subsession_control = Some(control);
        self
    }

    pub fn without_skills(mut self) -> Self {
        self.hooks = self.hooks.without_skills();
        self
    }

    pub fn with_skills_config(mut self, config: SkillsRuntimeConfig) -> Self {
        self.hooks = self.hooks.with_skills_config(config);
        self
    }

    pub fn with_skill_index_renderer(mut self, renderer: Arc<dyn SkillIndexRenderer>) -> Self {
        self.hooks = self.hooks.with_skill_index_renderer(renderer);
        self
    }

    pub fn with_skill_body_reader(mut self, reader: Arc<dyn SkillBodyReader>) -> Self {
        self.hooks = self.hooks.with_skill_body_reader(reader);
        self
    }

    pub fn with_skill_load_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.hooks = self.hooks.with_skill_load_cache(cache);
        self
    }

    #[cfg(feature = "tools")]
    pub fn with_default_tools(self) -> Self {
        self.with_tools_config(loom_tools::BaseToolsConfig::default())
    }

    #[cfg(feature = "tools")]
    pub fn with_tools_config(mut self, config: loom_tools::BaseToolsConfig) -> Self {
        self.tools_config = Some(config);
        self
    }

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

    #[cfg(feature = "extensions")]
    pub fn with_extension_host_spec(mut self, spec: loom_runtime::ExtensionHostSpec) -> Self {
        self.extension_host = Some(ExtensionHostOption::Custom(Box::new(spec)));
        self
    }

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

    #[cfg(feature = "extensions")]
    pub fn with_composite_host(mut self, host: Arc<loom_ext_host::CompositeExtensionHost>) -> Self {
        self.composite_host = Some(host);
        if self.extensions_disabled() {
            // Clear to `None` (not `Some(Default)`) so `session_options()`
            // preserves any `options.extension_host` spec already attached.
            self.extension_host = None;
            self.options.extensions_disabled = false;
        }
        self
    }

    pub fn with_extension_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options = self.options.with_extension_features(features);
        self
    }

    pub fn with_extension_feature(mut self, feature: impl Into<String>) -> Self {
        let feature = feature.into();
        if !self.options.extension_features.contains(&feature) {
            self.options.extension_features.push(feature);
        }
        self
    }

    pub fn with_custom_permission_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options = self
            .options
            .with_custom_permission_modes(modes.into_iter().map(Into::into).collect());
        self
    }

    pub fn without_extensions(mut self) -> Self {
        self.extension_host = Some(ExtensionHostOption::Disabled);
        #[cfg(feature = "extensions")]
        {
            self.composite_host = None;
        }
        self
    }

    #[cfg(feature = "packages")]
    pub fn with_package_validator(mut self, validator: Arc<dyn PackageValidator>) -> Self {
        self.options = self.options.with_package_validator(validator);
        self
    }

    #[cfg(feature = "tasks")]
    pub fn with_task_registry(mut self, registry: Arc<loom_tasks::TaskRegistry>) -> Self {
        self.options = self.options.with_task_registry(registry);
        self
    }

    #[cfg(feature = "extensions")]
    pub fn with_subagent_runtime(
        mut self,
        port: Arc<dyn loom_runtime::SubagentControlPort>,
    ) -> Self {
        self.subagent_port = Some(port);
        self
    }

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

    pub fn extension_host_option(&self) -> ExtensionHostOption {
        self.extension_host
            .clone()
            .unwrap_or(ExtensionHostOption::Default)
    }

    #[cfg_attr(
        not(any(feature = "extensions", feature = "app-server")),
        allow(dead_code)
    )]
    pub(crate) fn extensions_disabled(&self) -> bool {
        match &self.extension_host {
            Some(ExtensionHostOption::Disabled) => true,
            Some(_) => false,
            None => self.options.extensions_disabled,
        }
    }

    #[cfg(feature = "app-server")]
    pub fn with_ui_broker(mut self, broker: Arc<dyn UiBrokerBackend>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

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

    #[cfg(feature = "app-server")]
    pub fn with_server_capabilities(mut self, capabilities: BackendCapabilities) -> Self {
        self.server_capabilities = Some(capabilities);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_ownership(
        mut self,
        ownership: Arc<loom_app_server::SessionOwnershipRegistry>,
    ) -> Self {
        self.ownership = Some(ownership);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_server_config_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn(ServerConfig) -> ServerConfig + Send + Sync + 'static,
    {
        self.server_config_hook = Some(Arc::new(hook));
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_action_authorizer(
        mut self,
        authorizer: Arc<dyn loom_app_server::ActionAuthorizer>,
    ) -> Self {
        self.action_authorizer = Some(authorizer);
        self
    }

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

    pub fn session_paths(&self) -> Result<SessionPaths, LoomError> {
        let state_dir_name = if self.in_memory {
            if self.options.session_store.is_none() || self.options.blob_store.is_none() {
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
        Ok(match &self.options.config_dir {
            Some(dir) => paths.with_config_dir(dir.clone()),
            None => paths,
        })
    }

    pub(crate) fn effective_config(&self) -> RuntimeConfig {
        self.config.clone().unwrap_or_default()
    }

    /// Resolves host-supplied [`SessionOptions`] with builder defaults for
    /// in-memory resource loading, extension hosts, and package validation.
    pub fn session_options(&self) -> SessionOptions {
        let mut options = self.options.clone();
        if options.resource_loader.is_none() && self.in_memory {
            options = options.with_resource_loader(Arc::new(EmptyResourceLoader));
        }
        let ext_option = self.extension_host_option();
        #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
        let mut features = options.extension_features.clone();
        #[cfg(feature = "extensions")]
        let had_explicit_spec = options.extension_host.is_some();
        options = match &ext_option {
            ExtensionHostOption::Default => {
                #[cfg(feature = "extensions")]
                {
                    if self.extension_host.is_none() && options.extensions_disabled {
                        options.without_extensions()
                    } else if self.extension_host.is_none()
                        && let Some(mut spec) = options.extension_host.take()
                    {
                        self.apply_abi_services(&mut spec);
                        options.with_extension_host_spec(spec)
                    } else {
                        let mut spec = default_extension_host_spec();
                        #[cfg(feature = "scripting")]
                        if spec.is_some() && !features.iter().any(|feature| feature == "scripting")
                        {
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
        if !self.extensions_disabled()
            && let Some(composite) = &self.composite_host
        {
            options.extensions_disabled = false;
            let preserve_spec =
                had_explicit_spec || matches!(ext_option, ExtensionHostOption::Custom(_));
            if preserve_spec && let Some(mut spec) = options.extension_host.take() {
                spec.preloaded_host = Some(composite.clone());
                options.extension_host = Some(spec);
            } else {
                options = options.with_composite_host(composite.clone());
            }
        }
        if !features.is_empty() {
            options = options.with_extension_features(features);
        }
        #[cfg(feature = "packages")]
        if options.package_validator.is_none()
            && let Some(validator) = default_package_validator()
        {
            options = options.with_package_validator(validator);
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

    pub(crate) fn resolve_session_store(
        &self,
        paths: &SessionPaths,
        options: &mut SessionOptions,
    ) -> Option<AsyncFileSessionStore> {
        if options.session_store.is_some() || self.in_memory {
            return None;
        }
        match self.session_persistence {
            SessionPersistenceMode::Sync => None,
            SessionPersistenceMode::Async { queue_capacity } => {
                let async_store = AsyncFileSessionStore::with_capacity(
                    paths.sessions_dir(DEFAULT_SESSIONS_SUBDIR),
                    queue_capacity,
                );
                options.session_store = Some(Arc::new(async_store.clone()));
                Some(async_store)
            }
        }
    }

    pub(crate) fn resolve_for_builder(
        &self,
        session_id: Option<&str>,
    ) -> Result<ResolvedBuilder, LoomError> {
        let paths = self.session_paths()?;
        let mut options = self.session_options();
        let owned_async_store = self.resolve_session_store(&paths, &mut options);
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
            .lifecycle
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
        Ok(ResolvedBuilder {
            paths,
            config,
            resolved,
            options,
            hooks,
            owned_async_store,
        })
    }

    /// Creates a new session with all configured injectables.
    pub fn build_session(&self) -> Result<EmbeddedSession, LoomError> {
        let ResolvedBuilder {
            paths,
            config,
            resolved,
            mut options,
            mut hooks,
            owned_async_store,
        } = self.resolve_for_builder(None)?;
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
        Ok(EmbeddedSession::new(session).with_owned_async_store(owned_async_store))
    }

    /// Resumes an existing session with all configured injectables.
    pub fn resume_session(&self, session_id: &str) -> Result<EmbeddedSession, LoomError> {
        let ResolvedBuilder {
            paths,
            config,
            resolved,
            mut options,
            mut hooks,
            owned_async_store,
        } = self.resolve_for_builder(Some(session_id))?;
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
        Ok(EmbeddedSession::new(session).with_owned_async_store(owned_async_store))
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
