//! Injectable session services and their resolved defaults.
//!
//! Hosts that embed the coding agent (tests, secondary applications, and
//! remote servers) can replace session persistence, blob storage,
//! summarization, provider credentials, MCP OAuth tokens, and the user config
//! directory without relying on environment variables or `~/.loom`. Existing
//! constructors resolve the same defaults the CLI always used; the shared
//! service resolution lives in `loom-runtime`, while coding-agent keeps the
//! default extension host choice and bundled-goal lifecycle.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::{CancellationToken, HookRegistry, ModelProvider};
use loom_layout::WorkspaceLayout;
use loom_mcp::OAuthTokenStore;
use loom_providers::{
    ApiKeyStore, ChainedApiKeyStore, EnvApiKeyStore, ModelCatalog, ProviderFactory,
    RequestHeaderHook,
};
use loom_resources::{ResourceLoader, ResourceSet};
use loom_runtime::{
    ExtensionHostSpec, RuntimeExtensionController, SessionServices as RuntimeSessionServices,
};
use loom_session::{SessionStore, Summarizer};
use loom_subagent::RolloutBudget;

use crate::artifacts::FileBlobStore;
use crate::config::{Config, ResolvedModel};

pub use loom_runtime::{Clock, SessionEventSink, SystemClock};

/// Extension host choice for a session.
///
/// `Default` resolves to coding-agent's native built-in adapter plus the
/// isolated Lua adapter when the `scripting` feature is enabled. Secondary
/// hosts can inject their own [`ExtensionHostSpec`] or disable extensions
/// without changing cargo features.
#[derive(Clone, Default)]
pub enum ExtensionHostOption {
    #[default]
    Default,
    Disabled,
    Custom(Box<ExtensionHostSpec>),
}

impl fmt::Debug for ExtensionHostOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("Default"),
            Self::Disabled => f.write_str("Disabled"),
            Self::Custom(_) => f.write_str("Custom(<spec>)"),
        }
    }
}

/// Host-supplied overrides for services a coding session depends on.
#[derive(Clone, Default)]
pub struct SessionOptions {
    pub session_store: Option<Arc<dyn SessionStore>>,
    pub blob_store: Option<Arc<dyn BlobStore>>,
    pub summarizer: Option<Arc<dyn Summarizer>>,
    pub api_key_store: Option<Arc<dyn ApiKeyStore>>,
    pub mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    pub config_dir: Option<PathBuf>,
    pub clock: Option<Arc<dyn Clock>>,
    /// Optional provider factory overriding [`ProviderFactory::builtin`]. Also
    /// supplies the default model catalog when `model_catalog` is `None`.
    pub provider_factory: Option<Arc<ProviderFactory>>,
    /// Base model catalog before config provider models, overrides, and
    /// virtual models are layered on top. Defaults to the resolved provider
    /// factory's `builtin_catalog()`.
    pub model_catalog: Option<ModelCatalog>,
    /// Base resource source. Package bundles, extension contributions,
    /// discovery hooks, and config filters are applied on top.
    pub resource_loader: Option<Arc<dyn ResourceLoader>>,
    /// Event observer invoked for every AgentEvent emitted by turns.
    pub event_sink: Option<Arc<dyn SessionEventSink>>,
    /// Extension host choice. Defaults to the bundled Lua host when compiled
    /// with `scripting`; otherwise extensions are disabled.
    pub extension_host: ExtensionHostOption,
    /// Allow session creation to fall back to [`loom_runtime::UnconfiguredProvider`]
    /// when provider construction fails due to missing credentials.
    pub allow_unconfigured_provider: bool,
    /// Optional base tool configuration overriding default local file, shell,
    /// search backends, workspace confinement, and image limits. When omitted,
    /// defaults to local backends with image limits derived from `[media]`.
    pub tools_config: Option<loom_tools::BaseToolsConfig>,
    /// Optional background task backend overriding [`crate::tasks::ShellTaskBackend`].
    pub task_backend: Option<Arc<dyn loom_tasks::TaskBackend>>,
    /// Async tool-agnostic contributors attached during async session creation
    /// and inherited by child subagents by default.
    pub session_contributors: Vec<Arc<dyn loom_runtime::SessionContributor>>,
    /// Async execution-backend decorator contributors attached before tools
    /// and task backends are finalized.
    pub execution_contributors: Vec<Arc<dyn crate::host::ExecutionContributor>>,
    /// Additive permission overlays chained after `ChildWorktreePermissionOverlay`.
    pub permission_overlays: Vec<Arc<dyn loom_runtime::PermissionOverlay>>,
    /// Wrappers applied in order around the session's `ApprovalRecorder`.
    pub approval_recorder_wrappers: Vec<loom_runtime::ApprovalRecorderWrapper>,
    /// Extra slash command specs appended without overwriting built-ins.
    pub extra_commands: Vec<loom_runtime::CommandSpec>,
    /// Additive UI descriptor providers merged into `client_ui_state`.
    pub extra_ui_descriptors: Vec<loom_runtime::HostUiDescriptorsProvider>,
    /// Additive synchronous shutdown hooks run in reverse registration order.
    pub shutdown_hooks: Vec<Arc<dyn loom_runtime::session::ShutdownHook>>,
    /// Additive asynchronous shutdown hooks run in reverse registration order.
    pub async_shutdown_hooks: Vec<Arc<dyn loom_runtime::AsyncShutdownHook>>,
    /// Whether child subagents inherit `session_contributors` and
    /// `execution_contributors`. Defaults to `true` when `None`.
    pub inherit_subagent_contributors: Option<bool>,
}

impl SessionOptions {
    pub fn new() -> Self {
        Self::default()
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

    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(dir.into());
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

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

    pub fn with_event_sink(mut self, sink: Arc<dyn SessionEventSink>) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// Selects a custom [`ExtensionHostSpec`] for this session.
    pub fn with_extension_host_spec(mut self, spec: ExtensionHostSpec) -> Self {
        self.extension_host = ExtensionHostOption::Custom(Box::new(spec));
        self
    }

    /// Attaches a preloaded [`RuntimeExtensionController`] for this session.
    pub fn with_extension_controller(
        mut self,
        controller: Arc<RuntimeExtensionController>,
    ) -> Self {
        self.extension_host =
            ExtensionHostOption::Custom(Box::new(ExtensionHostSpec::from_controller(controller)));
        self
    }

    /// Attaches a preloaded [`loom_ext_host::CompositeExtensionHost`] for this session.
    pub fn with_composite_host(mut self, host: Arc<loom_ext_host::CompositeExtensionHost>) -> Self {
        self.extension_host =
            ExtensionHostOption::Custom(Box::new(ExtensionHostSpec::from_composite_host(host)));
        self
    }

    /// Selects an explicit extension host option.
    pub fn with_extension_host(mut self, option: ExtensionHostOption) -> Self {
        self.extension_host = option;
        self
    }

    /// Disables extensions for this session: no host is created, no extension
    /// tools/hooks/middleware load, and the bundled goal package is skipped.
    pub fn without_extensions(mut self) -> Self {
        self.extension_host = ExtensionHostOption::Disabled;
        self
    }

    /// Allow session creation to succeed with [`loom_runtime::UnconfiguredProvider`]
    /// when credentials are missing.
    pub fn with_allow_unconfigured_provider(mut self, allow: bool) -> Self {
        self.allow_unconfigured_provider = allow;
        self
    }

    /// Override base tool configuration (file/shell/search backends, workspace
    /// confinement, and image limits).
    pub fn with_tools_config(mut self, config: loom_tools::BaseToolsConfig) -> Self {
        self.tools_config = Some(config);
        self
    }

    /// Override the background task backend used by `TaskRegistry` and
    /// `BackgroundBashTool`.
    pub fn with_task_backend(mut self, backend: Arc<dyn loom_tasks::TaskBackend>) -> Self {
        self.task_backend = Some(backend);
        self
    }

    pub fn with_session_contributor(
        mut self,
        contributor: Arc<dyn loom_runtime::SessionContributor>,
    ) -> Self {
        self.session_contributors.push(contributor);
        self
    }

    pub fn with_execution_contributor(
        mut self,
        contributor: Arc<dyn crate::host::ExecutionContributor>,
    ) -> Self {
        self.execution_contributors.push(contributor);
        self
    }

    pub fn with_permission_overlay(
        mut self,
        overlay: Arc<dyn loom_runtime::PermissionOverlay>,
    ) -> Self {
        self.permission_overlays.push(overlay);
        self
    }

    pub fn with_approval_recorder_wrapper(
        mut self,
        wrapper: loom_runtime::ApprovalRecorderWrapper,
    ) -> Self {
        self.approval_recorder_wrappers.push(wrapper);
        self
    }

    pub fn with_extra_commands(
        mut self,
        specs: impl IntoIterator<Item = loom_runtime::CommandSpec>,
    ) -> Self {
        self.extra_commands.extend(specs);
        self
    }

    pub fn with_extra_ui_descriptors(
        mut self,
        provider: loom_runtime::HostUiDescriptorsProvider,
    ) -> Self {
        self.extra_ui_descriptors.push(provider);
        self
    }

    pub fn with_shutdown_hook(
        mut self,
        hook: Arc<dyn loom_runtime::session::ShutdownHook>,
    ) -> Self {
        self.shutdown_hooks.push(hook);
        self
    }

    pub fn with_async_shutdown_hook(
        mut self,
        hook: Arc<dyn loom_runtime::AsyncShutdownHook>,
    ) -> Self {
        self.async_shutdown_hooks.push(hook);
        self
    }

    pub fn with_subagent_contributors_inherited(mut self, inherit: bool) -> Self {
        self.inherit_subagent_contributors = Some(inherit);
        self
    }

    pub fn has_async_contributors(&self) -> bool {
        !self.session_contributors.is_empty() || !self.execution_contributors.is_empty()
    }

    pub(crate) fn ordered_contributors(&self) -> Vec<crate::host::HostContributor> {
        let mut ordered =
            Vec::with_capacity(self.execution_contributors.len() + self.session_contributors.len());
        for contributor in &self.execution_contributors {
            ordered.push(crate::host::HostContributor::Execution(Arc::clone(
                contributor,
            )));
        }
        for contributor in &self.session_contributors {
            ordered.push(crate::host::HostContributor::Session(Arc::clone(
                contributor,
            )));
        }
        ordered
    }
}

/// Resolve the API key store from session options.
///
/// When `options.api_key_store` is `None`, chains [`EnvApiKeyStore`] ahead of
/// [`crate::config::CredentialsFileApiKeyStore`] rooted at
/// `options.config_dir` (or [`crate::config::CredentialsFile::default_path`])
/// so environment variables always take precedence over `credentials.toml`.
pub(crate) fn options_api_key_store(options: &SessionOptions) -> Arc<dyn ApiKeyStore> {
    if let Some(store) = &options.api_key_store {
        return Arc::clone(store);
    }
    let creds_path = options
        .config_dir
        .as_ref()
        .map(|dir| dir.join(crate::config::CREDENTIALS_FILE_NAME))
        .or_else(crate::config::CredentialsFile::default_path);
    match creds_path {
        Some(path) => Arc::new(ChainedApiKeyStore::new([
            Arc::new(EnvApiKeyStore::new()) as Arc<dyn ApiKeyStore>,
            Arc::new(crate::config::CredentialsFileApiKeyStore::new(path)),
        ])),
        None => Arc::new(EnvApiKeyStore::new()),
    }
}

/// Builds the model catalog from a base catalog plus config layers.
pub(crate) fn catalog_for_options(config: &Config, options: &SessionOptions) -> ModelCatalog {
    let base = options.model_catalog.clone().unwrap_or_else(|| {
        options
            .provider_factory
            .as_ref()
            .map_or_else(ModelCatalog::builtin, |factory| factory.builtin_catalog())
    });
    crate::config::build_catalog_with_base(config, base)
}

/// Resolved per-session services: explicit overrides with defaults bound to
/// the session workspace at construction time.
#[derive(Clone)]
pub struct SessionServices {
    inner: RuntimeSessionServices,
    config_dir: PathBuf,
    explicit_config_dir: bool,
    explicit_blob_store: bool,
    explicit_resource_loader: bool,
    explicit_api_key_store: bool,
    bundled_goal: bool,
    tools_config: Option<loom_tools::BaseToolsConfig>,
    task_backend: Option<Arc<dyn loom_tasks::TaskBackend>>,
    contributors: Vec<crate::host::HostContributor>,
    permission_overlays: Vec<Arc<dyn loom_runtime::PermissionOverlay>>,
    inherit_subagent_contributors: bool,
}

impl SessionServices {
    pub fn new(workspace: impl Into<PathBuf>, options: SessionOptions) -> Self {
        let workspace = workspace.into();
        let resolved_api_key_store = options_api_key_store(&options);
        let SessionOptions {
            session_store,
            blob_store,
            summarizer,
            api_key_store,
            mcp_oauth_store,
            config_dir,
            clock,
            provider_factory,
            model_catalog,
            resource_loader,
            event_sink,
            extension_host,
            allow_unconfigured_provider,
            tools_config,
            task_backend,
            session_contributors,
            execution_contributors,
            permission_overlays,
            approval_recorder_wrappers: _,
            extra_commands: _,
            extra_ui_descriptors: _,
            shutdown_hooks: _,
            async_shutdown_hooks: _,
            inherit_subagent_contributors,
        } = options;
        let mut contributors =
            Vec::with_capacity(execution_contributors.len() + session_contributors.len());
        for contributor in execution_contributors {
            contributors.push(crate::host::HostContributor::Execution(contributor));
        }
        for contributor in session_contributors {
            contributors.push(crate::host::HostContributor::Session(contributor));
        }
        let inherit_subagent_contributors = inherit_subagent_contributors.unwrap_or(true);
        let explicit_config_dir = config_dir.is_some();
        let config_dir = config_dir.unwrap_or_else(|| crate::session_build::config_dir(&workspace));
        let explicit_blob_store = blob_store.is_some();
        let explicit_resource_loader = resource_loader.is_some();
        let explicit_api_key_store = api_key_store.is_some();
        let (extension_host_spec, bundled_goal) = match extension_host {
            ExtensionHostOption::Default => {
                let spec = crate::extension_host::default_extension_host_spec();
                let bundled_goal = cfg!(feature = "scripting") && spec.is_some();
                (spec, bundled_goal)
            }
            ExtensionHostOption::Disabled => (None, false),
            ExtensionHostOption::Custom(spec) => (Some(*spec), false),
        };
        let state_dir = crate::config::project_state_dir(&workspace, &config_dir);
        let paths =
            loom_runtime::SessionPaths::new(workspace, crate::config::DEFAULT_STATE_DIR_NAME)
                .with_config_dir(config_dir.clone())
                .with_state_dir(state_dir);
        let extension_features = if cfg!(feature = "scripting") {
            vec!["scripting".to_string()]
        } else {
            Vec::new()
        };
        let runtime_options = loom_runtime::SessionOptions {
            session_store,
            blob_store,
            summarizer,
            api_key_store: Some(resolved_api_key_store),
            mcp_oauth_store,
            config_dir: None,
            clock,
            provider_factory,
            model_catalog,
            resource_loader,
            event_sink,
            context_report_observer: None,
            extension_host: extension_host_spec,
            extensions_disabled: false,
            extension_features,
            custom_permission_modes: Vec::new(),
            package_validator: crate::packages::package_validator(),
            mcp_config: None,
            mcp_connect_policy: loom_runtime::McpConnectPolicy::default(),
            user_input_slot: None,
            allow_unconfigured_provider,
            ..Default::default()
        };
        let inner = RuntimeSessionServices::new(paths, runtime_options);
        Self {
            inner,
            config_dir,
            explicit_config_dir,
            explicit_blob_store,
            explicit_resource_loader,
            explicit_api_key_store,
            bundled_goal,
            tools_config,
            task_backend,
            contributors,
            permission_overlays,
            inherit_subagent_contributors,
        }
    }

    /// Contributors propagated to child/subagent sessions (empty when
    /// inheritance was explicitly disabled).
    pub(crate) fn subagent_contributors(&self) -> &[crate::host::HostContributor] {
        if self.inherit_subagent_contributors {
            &self.contributors
        } else {
            &[]
        }
    }

    /// Additive permission overlays supplied through `SessionOptions`.
    pub(crate) fn permission_overlays(&self) -> &[Arc<dyn loom_runtime::PermissionOverlay>] {
        &self.permission_overlays
    }

    /// Host-supplied base tool configuration override, if any.
    pub fn tools_config(&self) -> Option<&loom_tools::BaseToolsConfig> {
        self.tools_config.as_ref()
    }

    /// Effective shell backend for base tools, `BackgroundBashTool`, and
    /// `/shell` / `/shell-local` commands.
    pub fn shell_backend(&self) -> Arc<dyn loom_tools::ShellBackend> {
        self.tools_config
            .as_ref()
            .and_then(|config| config.shell_backend.clone())
            .unwrap_or_else(|| Arc::new(loom_tools::LocalShellBackend::new()))
    }

    /// Host-supplied background task backend override, if any.
    pub fn task_backend(&self) -> Option<Arc<dyn loom_tasks::TaskBackend>> {
        self.task_backend.clone()
    }

    /// Resolved extension host specification, or `None` when extensions are
    /// disabled or no default host is compiled in.
    pub fn extension_host_spec(&self) -> Option<&ExtensionHostSpec> {
        self.inner.extension_host_spec()
    }

    /// Extension host specification honoring the session's host-wide
    /// `[extensions] enabled` switch, including for injected custom hosts.
    pub fn extension_host_spec_for(&self, config: &Config) -> Option<ExtensionHostSpec> {
        if config.extensions_host_enabled() {
            self.extension_host_spec().cloned()
        } else {
            None
        }
    }

    /// Bundled goal materialization for a config, honoring the host-wide
    /// `[extensions] enabled` switch.
    pub(crate) fn use_bundled_goal_for(&self, config: &Config) -> bool {
        self.bundled_goal && config.extensions_host_enabled()
    }

    pub fn workspace(&self) -> &Path {
        self.inner.workspace()
    }

    /// User config/resource/package/MCP/extension root. Explicit options take
    /// precedence over `LOOM_CONFIG_DIR` and `$HOME/.loom`.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Resolved workspace layout for this session's workspace and config dir.
    pub fn layout(&self) -> &WorkspaceLayout {
        self.inner.layout()
    }

    pub fn session_store(&self) -> Arc<dyn SessionStore> {
        self.inner.session_store()
    }

    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        self.inner.blob_store()
    }

    /// Blob store for a child workspace. An explicitly injected store (or the
    /// session's own workspace) returns the primary store; otherwise the file
    /// store is re-rooted at `workspace` under this session's `config_dir` so
    /// worktree children write into the matching state root without env lookups.
    pub fn blob_store_for_workspace(&self, workspace: impl AsRef<Path>) -> Arc<dyn BlobStore> {
        let workspace = workspace.as_ref();
        if self.explicit_blob_store || workspace == self.inner.workspace() {
            self.inner.blob_store()
        } else {
            Arc::new(FileBlobStore::for_layout(
                &crate::config::workspace_layout_for(workspace, Some(&self.config_dir)),
            ))
        }
    }

    pub fn api_key_store(&self) -> Arc<dyn ApiKeyStore> {
        self.inner.api_key_store()
    }

    pub(crate) fn has_explicit_api_key_store(&self) -> bool {
        self.explicit_api_key_store
    }

    pub fn mcp_oauth_store(&self) -> Option<Arc<dyn OAuthTokenStore>> {
        self.inner.mcp_oauth_store()
    }

    pub fn injected_summarizer(&self) -> Option<Arc<dyn Summarizer>> {
        self.inner.injected_summarizer()
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        self.inner.clock()
    }

    pub fn provider_factory(&self) -> Arc<ProviderFactory> {
        self.inner.provider_factory()
    }

    pub fn base_model_catalog(&self) -> &ModelCatalog {
        self.inner.base_model_catalog()
    }

    pub fn build_model_catalog(&self, config: &Config) -> ModelCatalog {
        self.inner.build_model_catalog(&config.runtime_config())
    }

    pub fn resource_loader(&self) -> Arc<dyn ResourceLoader> {
        self.inner.resource_loader()
    }

    pub(crate) fn resource_load_options_for_config(
        &self,
        config: &Config,
    ) -> loom_resources::ResourceLoadOptions {
        let env_config_dir_override = std::env::var("LOOM_CONFIG_DIR")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        config.resource_load_options(
            self.workspace(),
            self.config_dir(),
            !self.explicit_config_dir && !env_config_dir_override,
        )
    }

    pub fn resource_loader_for_config(&self, config: &Config) -> Arc<dyn ResourceLoader> {
        if self.explicit_resource_loader {
            return self.inner.resource_loader();
        }
        let options = self.resource_load_options_for_config(config);
        Arc::new(loom_resources::DefaultResourceLoader::with_options(options))
    }

    pub fn load_base_resources(&self, project_trusted: bool) -> ResourceSet {
        self.inner.load_base_resources(project_trusted)
    }

    pub fn load_base_resources_for_config(&self, config: &Config) -> ResourceSet {
        self.resource_loader_for_config(config)
            .load(self.layout(), config.trust_project)
    }

    pub fn event_sink(&self) -> Option<Arc<dyn SessionEventSink>> {
        self.inner.event_sink()
    }

    /// Shared hook registry observed by request-header bridges attached to
    /// providers. Rebuilding hooks updates this registry in place so already
    /// built providers pick up extension reloads on their next request.
    pub fn header_hooks_registry(&self) -> Arc<Mutex<HookRegistry>> {
        self.inner.header_hooks_registry()
    }

    pub fn set_header_hooks(&self, hooks: &HookRegistry) {
        self.inner.set_header_hooks(hooks)
    }

    pub fn header_hook(&self) -> Arc<dyn RequestHeaderHook> {
        self.inner.header_hook()
    }

    /// Path written by `/permissions` style config updates. An explicit
    /// config dir owns the whole config tree, so no HOME lookup happens there.
    pub fn user_config_path(&self) -> PathBuf {
        if self.explicit_config_dir {
            return self.config_dir.join("config.toml");
        }
        Config::user_config_path().unwrap_or_else(|| self.config_dir.join("config.toml"))
    }

    /// Summarizer used by compaction middleware and branch summaries. An
    /// injected summarizer is returned as-is (the host owns its budget, retry,
    /// and cancellation behavior); otherwise a `ProviderSummarizer` charges
    /// the shared rollout budget, applies `retry`, and optionally remembers a
    /// cancellation token for branch summary calls that have no explicit token
    /// argument.
    pub fn summarizer(
        &self,
        provider: Arc<dyn ModelProvider>,
        resolved: &ResolvedModel,
        budget: Option<Arc<RolloutBudget>>,
        cancel: Option<CancellationToken>,
        retry: Option<loom_core::RetryConfig>,
    ) -> Arc<dyn Summarizer> {
        self.inner
            .summarizer(provider, resolved, budget, cancel, retry)
    }

    /// Like [`Self::summarizer`], also attaching the live session's warm-cache
    /// prefix (`tools[]`, `system`, `prompt_cache_key`) when no custom
    /// summarizer was injected.
    pub fn summarizer_with_cache_prefix(
        &self,
        provider: Arc<dyn ModelProvider>,
        resolved: &ResolvedModel,
        budget: Option<Arc<RolloutBudget>>,
        cancel: Option<CancellationToken>,
        retry: Option<loom_core::RetryConfig>,
        cache_prefix: Option<loom_runtime::SummarizerCachePrefix>,
    ) -> Arc<dyn Summarizer> {
        self.inner.summarizer_with_cache_prefix(
            provider,
            resolved,
            budget,
            cancel,
            retry,
            cache_prefix,
        )
    }
}

/// Public constructor helper mirroring the `CodingSession::new*` family.
pub fn session_services(workspace: impl Into<PathBuf>, options: SessionOptions) -> SessionServices {
    SessionServices::new(workspace, options)
}
