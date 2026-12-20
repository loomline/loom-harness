//! Injectable session services and their resolved defaults.
//!
//! Hosts that embed the coding agent (tests, secondary applications, and
//! remote servers) can replace session persistence, blob storage,
//! summarization, provider credentials, MCP OAuth tokens, and the user config
//! directory without relying on environment variables or `~/.loom`. Existing
//! constructors resolve the same defaults the CLI always used.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use std::fmt;

use loom_artifacts::BlobStore;
use loom_core::{AgentEvent, CancellationToken, HookRegistry, ModelProvider};
use loom_ext::ExtensionHostFactory;
use loom_layout::WorkspaceLayout;
use loom_mcp::OAuthTokenStore;
use loom_providers::{ApiKeyStore, EnvApiKeyStore, ModelCatalog, RequestHeaderHook};
use loom_resources::{DefaultResourceLoader, ResourceLoader, ResourceSet};
use loom_session::{FileSessionStore, SessionStore, Summarizer};
use loom_subagent::RolloutBudget;

use crate::artifacts::FileBlobStore;
use crate::compaction::ProviderSummarizer;
use crate::config::{Config, ResolvedModel};
use crate::session_build::sessions_dir;

/// Source of wall-clock time for hosts that need deterministic timestamps.
/// Sessions expose the configured clock so hosts can share one time source
/// without spawning or patching time-dependent code.
pub trait Clock: Send + Sync {
    fn now_unix_ms(&self) -> u64;
}

/// Default wall-clock implementation backed by `SystemTime`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl SystemClock {
    pub fn new() -> Self {
        Self
    }
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| u64::try_from(duration.as_millis()).ok())
            .unwrap_or(0)
    }
}

/// Receives every [`AgentEvent`] emitted by a session turn in addition to the
/// turn's caller callback. Embedded hosts use this to observe streamed events
/// without holding the turn future.
pub trait SessionEventSink: Send + Sync {
    fn on_event(&self, event: &AgentEvent);
}

/// Extension host choice for a session.
///
/// `Default` resolves to the bundled Lua host when the `scripting` feature is
/// enabled and to no extensions otherwise. Secondary hosts can inject their
/// own [`ExtensionHostFactory`] or disable extensions without changing cargo
/// features.
#[derive(Clone)]
pub enum ExtensionHostOption {
    Default,
    Disabled,
    Custom(Arc<dyn ExtensionHostFactory>),
}

impl Default for ExtensionHostOption {
    fn default() -> Self {
        Self::Default
    }
}

impl fmt::Debug for ExtensionHostOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("Default"),
            Self::Disabled => f.write_str("Disabled"),
            Self::Custom(_) => f.write_str("Custom(<factory>)"),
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
    /// Base model catalog before config provider models, overrides, and
    /// virtual models are layered on top. Defaults to the provider builtin
    /// catalog.
    pub model_catalog: Option<ModelCatalog>,
    /// Base resource source. Package bundles, extension contributions,
    /// discovery hooks, and config filters are applied on top.
    pub resource_loader: Option<Arc<dyn ResourceLoader>>,
    /// Event observer invoked for every AgentEvent emitted by turns.
    pub event_sink: Option<Arc<dyn SessionEventSink>>,
    /// Extension host choice. Defaults to the bundled Lua host when compiled
    /// with `scripting`; otherwise extensions are disabled.
    pub extension_host: ExtensionHostOption,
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

    /// Selects a custom extension host factory for this session.
    pub fn with_extension_host_factory(mut self, factory: Arc<dyn ExtensionHostFactory>) -> Self {
        self.extension_host = ExtensionHostOption::Custom(factory);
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
}

/// Environment lookup backed by the options' API key store; the default
/// store reads process environment variables, preserving CLI behavior.
pub(crate) fn options_api_key_store(options: &SessionOptions) -> Arc<dyn ApiKeyStore> {
    options
        .api_key_store
        .clone()
        .unwrap_or_else(|| Arc::new(EnvApiKeyStore::new()))
}

/// Builds the model catalog from a base catalog plus config layers.
pub(crate) fn catalog_for_options(config: &Config, options: &SessionOptions) -> ModelCatalog {
    let base = options
        .model_catalog
        .clone()
        .unwrap_or_else(ModelCatalog::builtin);
    crate::config::build_catalog_with_base(config, base)
}

/// Resolved per-session services: explicit overrides with defaults bound to
/// the session workspace at construction time.
#[derive(Clone)]
pub struct SessionServices {
    workspace: PathBuf,
    config_dir: PathBuf,
    layout: WorkspaceLayout,
    explicit_config_dir: bool,
    session_store: Arc<dyn SessionStore>,
    blob_store: Arc<dyn BlobStore>,
    explicit_blob_store: bool,
    summarizer: Option<Arc<dyn Summarizer>>,
    api_key_store: Arc<dyn ApiKeyStore>,
    mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    clock: Arc<dyn Clock>,
    header_hooks: Arc<Mutex<HookRegistry>>,
    base_catalog: ModelCatalog,
    resource_loader: Arc<dyn ResourceLoader>,
    event_sink: Option<Arc<dyn SessionEventSink>>,
    extension_host_factory: Option<Arc<dyn ExtensionHostFactory>>,
    bundled_goal: bool,
}

impl SessionServices {
    pub fn new(workspace: impl Into<PathBuf>, options: SessionOptions) -> Self {
        let workspace = workspace.into();
        let explicit_config_dir = options.config_dir.is_some();
        let config_dir = options
            .config_dir
            .unwrap_or_else(|| crate::session_build::config_dir(&workspace));
        let layout = crate::config::workspace_layout_with_config_dir(&workspace, &config_dir);
        let session_store = options
            .session_store
            .unwrap_or_else(|| Arc::new(FileSessionStore::new(sessions_dir(&workspace))));
        let explicit_blob_store = options.blob_store.is_some();
        let blob_store = options
            .blob_store
            .unwrap_or_else(|| Arc::new(FileBlobStore::for_layout(&layout)));
        let api_key_store = options
            .api_key_store
            .unwrap_or_else(|| Arc::new(EnvApiKeyStore::new()));
        let (extension_host_factory, bundled_goal) = match options.extension_host {
            ExtensionHostOption::Default => {
                let factory = crate::extension_host::default_extension_host_factory();
                let bundled_goal = factory.is_some();
                (factory, bundled_goal)
            }
            ExtensionHostOption::Disabled => (None, false),
            ExtensionHostOption::Custom(factory) => (Some(factory), false),
        };
        Self {
            workspace,
            config_dir,
            layout,
            explicit_config_dir,
            session_store,
            blob_store,
            explicit_blob_store,
            summarizer: options.summarizer,
            api_key_store,
            mcp_oauth_store: options.mcp_oauth_store,
            clock: options
                .clock
                .unwrap_or_else(|| Arc::new(SystemClock::new())),
            header_hooks: Arc::new(Mutex::new(HookRegistry::new())),
            base_catalog: options.model_catalog.unwrap_or_else(ModelCatalog::builtin),
            resource_loader: options
                .resource_loader
                .unwrap_or_else(|| Arc::new(DefaultResourceLoader::new())),
            event_sink: options.event_sink,
            extension_host_factory,
            bundled_goal,
        }
    }

    /// Resolved extension host factory, or `None` when extensions are
    /// disabled or no default host is compiled in.
    pub fn extension_host_factory(&self) -> Option<Arc<dyn ExtensionHostFactory>> {
        self.extension_host_factory.clone()
    }

    /// Extension host factory honoring the session's host-wide `[extensions]
    /// enabled` switch, including for injected custom hosts.
    pub fn extension_host_factory_for(
        &self,
        config: &Config,
    ) -> Option<Arc<dyn ExtensionHostFactory>> {
        if config.extensions_host_enabled() {
            self.extension_host_factory()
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
        &self.workspace
    }

    /// User config/resource/package/MCP/extension root. Explicit options take
    /// precedence over `LOOM_CONFIG_DIR` and `$HOME/.config/loom`.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Resolved workspace layout for this session's workspace and config dir.
    pub fn layout(&self) -> &WorkspaceLayout {
        &self.layout
    }

    pub fn session_store(&self) -> Arc<dyn SessionStore> {
        self.session_store.clone()
    }

    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        self.blob_store.clone()
    }

    /// Blob store for a child workspace. An explicitly injected store is shared
    /// so host-managed artifacts stay reachable; the default file store is
    /// re-rooted at `workspace` so worktree children write into their own tree.
    pub fn blob_store_for_workspace(&self, workspace: impl AsRef<Path>) -> Arc<dyn BlobStore> {
        if self.explicit_blob_store {
            self.blob_store.clone()
        } else {
            Arc::new(FileBlobStore::for_layout(&crate::config::workspace_layout(
                workspace.as_ref(),
            )))
        }
    }

    pub fn api_key_store(&self) -> Arc<dyn ApiKeyStore> {
        self.api_key_store.clone()
    }

    pub fn mcp_oauth_store(&self) -> Option<Arc<dyn OAuthTokenStore>> {
        self.mcp_oauth_store.clone()
    }

    pub fn injected_summarizer(&self) -> Option<Arc<dyn Summarizer>> {
        self.summarizer.clone()
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    pub fn base_model_catalog(&self) -> &ModelCatalog {
        &self.base_catalog
    }

    pub fn build_model_catalog(&self, config: &Config) -> ModelCatalog {
        crate::config::build_catalog_with_base(config, self.base_catalog.clone())
    }

    pub fn resource_loader(&self) -> Arc<dyn ResourceLoader> {
        self.resource_loader.clone()
    }

    pub fn load_base_resources(&self, project_trusted: bool) -> ResourceSet {
        self.resource_loader.load(&self.layout, project_trusted)
    }

    pub fn event_sink(&self) -> Option<Arc<dyn SessionEventSink>> {
        self.event_sink.clone()
    }

    /// Shared hook registry observed by request-header bridges attached to
    /// providers. Rebuilding hooks updates this registry in place so already
    /// built providers pick up extension reloads on their next request.
    pub fn header_hooks_registry(&self) -> Arc<Mutex<HookRegistry>> {
        Arc::clone(&self.header_hooks)
    }

    pub fn set_header_hooks(&self, hooks: &HookRegistry) {
        *self
            .header_hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = hooks.clone();
    }

    pub fn header_hook(&self) -> Arc<dyn RequestHeaderHook> {
        Arc::new(crate::config::RequestHeaderBridge::new(Arc::clone(
            &self.header_hooks,
        )))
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
    /// injected summarizer is returned as-is (the host owns its budget and
    /// cancellation behavior); otherwise a `ProviderSummarizer` charges the
    /// shared rollout budget and optionally remembers a cancellation token for
    /// branch summary calls that have no explicit token argument.
    pub fn summarizer(
        &self,
        provider: Arc<dyn ModelProvider>,
        resolved: &ResolvedModel,
        budget: Option<Arc<RolloutBudget>>,
        cancel: Option<CancellationToken>,
    ) -> Arc<dyn Summarizer> {
        if let Some(summarizer) = &self.summarizer {
            return summarizer.clone();
        }
        let mut summarizer =
            ProviderSummarizer::new(provider, resolved.model.clone(), resolved.params.clone())
                .with_budget(budget);
        if let Some(cancel) = cancel {
            summarizer = summarizer.with_cancel(cancel);
        }
        Arc::new(summarizer)
    }
}

/// Public constructor helper mirroring the `CodingSession::new*` family.
pub fn session_services(workspace: impl Into<PathBuf>, options: SessionOptions) -> SessionServices {
    SessionServices::new(workspace, options)
}
