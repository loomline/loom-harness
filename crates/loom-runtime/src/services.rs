//! Injectable session services and their resolved defaults.
//!
//! All defaults derive from the host-supplied [`SessionPaths`] and injected
//! options: project state lives under the explicit workspace plus
//! `state_dir_name`, user paths only exist when a config directory was
//! supplied, and extensions load only from a host-injected
//! `ExtensionHostFactory` or preloaded extension host/provider (the runtime
//! does not compile in a script host). Hosts can disable extensions outright.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "extensions")]
use crate::extensions::{ExtensionHostSpec, RuntimeExtensionController};
use loom_artifacts::file::FileBlobStore;
use loom_artifacts::{BlobStore, ScopedArtifactFacade};
use loom_core::{
    AgentEvent, ApprovalAuditEvent, CancellationToken, HookRegistry, ModelProvider,
    ObservabilityRecord, ObservabilitySink,
};
use loom_layout::WorkspaceLayout;
#[cfg(feature = "mcp")]
use loom_mcp::OAuthTokenStore;
#[cfg(feature = "packages")]
use loom_packages::PackageValidator;
use loom_providers::{
    ApiKeyStore, AuthProvider, CredentialStore, EnvApiKeyStore, ModelCatalog, ProviderFactory,
    ProviderResponseObserver, RequestHeaderHook,
};
use loom_resources::{DefaultResourceLoader, ResourceLoader, ResourceSet};
use loom_session::{FileSessionStore, SessionStore, Summarizer};
use loom_subagent::RolloutBudget;

use crate::catalog::{ResolvedModel, build_catalog_with_base};
use crate::config::RuntimeConfig;
use crate::context::ContextReportObserver;
use crate::execution::HostStateBackend;
#[cfg(feature = "mcp")]
use crate::mcp::{McpConfig, McpConnectPolicy, McpSettings};
use crate::observability::ObservabilitySinkSlot;
use crate::paths::SessionPaths;
use crate::permission_grants::{ApprovalAuditObserver, GrantStore};
use crate::provider::RequestHeaderBridge;
use crate::resolver::{CatalogModelResolver, ModelResolver};
use crate::summarizer::{ProviderSummarizer, SummarizerCachePrefix};
use crate::token_counter::{HeuristicTokenCounter, TokenCounter};

/// Default subdirectory under the project state directory for session logs.
pub const DEFAULT_SESSIONS_SUBDIR: &str = "sessions";

/// Default maximum number of consecutive post-settle wake continuations
/// allowed before a fresh user turn resets the budget.
pub const DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS: usize = 4;

/// Source of wall-clock time for hosts that need deterministic timestamps.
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
/// turn's caller callback.
pub trait SessionEventSink: Send + Sync {
    fn on_event(&self, event: &AgentEvent);
}

/// Shared slot holding the active user-input broker. Hosts and tools capture
/// the same slot before a session is built so backend-installed brokers reach
/// interactive tools without the tool knowing about the session.
pub type UserInputSlot = crate::slot::SharedSlot<Arc<dyn loom_core::UserInputBroker>>;

/// Host-supplied overrides for services a runtime session depends on.
///
/// Extensions are enabled by default when a host supplies an
/// [`ExtensionHostFactory`] or preloaded host/provider. `without_extensions` or
/// `with_extension_host(None)` disables them outright, including preloaded
/// hosts; `with_extension_host(Some(..))` clears that disable.
#[derive(Clone)]
pub struct SessionOptions {
    pub session_store: Option<Arc<dyn SessionStore>>,
    pub blob_store: Option<Arc<dyn BlobStore>>,
    pub summarizer: Option<Arc<dyn Summarizer>>,
    pub api_key_store: Option<Arc<dyn ApiKeyStore>>,
    /// Injectable OAuth credential store backing `[providers.<name>.auth]` when
    /// `kind = "oauth"`. Fails closed with `ErrorKind::Auth` when unset.
    pub provider_oauth_store: Option<Arc<dyn CredentialStore>>,
    /// Optional [`AuthProvider`] attached directly to `CredentialRefreshMiddleware`
    /// when a host injects a custom `ModelProvider`.
    pub provider_auth: Option<Arc<dyn AuthProvider>>,
    /// Injectable model resolver used for startup selection and model switching.
    pub model_resolver: Option<Arc<dyn ModelResolver>>,
    /// Injectable async token counter backing `RuntimeSession::count_tokens`.
    pub token_counter: Option<Arc<dyn TokenCounter>>,
    #[cfg(feature = "mcp")]
    pub mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    /// Host-supplied MCP configuration. `None` disables MCP entirely: no
    /// manager is created and no server connections or background tasks start.
    #[cfg(feature = "mcp")]
    pub mcp_config: Option<McpConfig>,
    /// Policy controlling when configured MCP servers connect. Defaults to
    /// [`McpConnectPolicy::OnDemand`] so normal turns never block on unrequested
    /// servers.
    #[cfg(feature = "mcp")]
    pub mcp_connect_policy: McpConnectPolicy,
    /// Explicit user config directory; overrides `SessionPaths::config_dir`.
    pub config_dir: Option<PathBuf>,
    pub clock: Option<Arc<dyn Clock>>,
    /// Optional provider factory overriding [`ProviderFactory::builtin`]. Also
    /// supplies the default model catalog when `model_catalog` is `None`.
    pub provider_factory: Option<Arc<ProviderFactory>>,
    /// Base model catalog before config provider models, overrides, and
    /// virtual models are layered on top. Defaults to the resolved provider
    /// factory's `builtin_catalog()`.
    pub model_catalog: Option<ModelCatalog>,
    /// Base resource source. Defaults to filesystem discovery over the
    /// explicit workspace layout.
    pub resource_loader: Option<Arc<dyn ResourceLoader>>,
    /// Event observer invoked for every AgentEvent emitted by turns.
    pub event_sink: Option<Arc<dyn SessionEventSink>>,
    /// Optional observer notified with a [`crate::ContextReport`] on every
    /// projected model request.
    pub context_report_observer: Option<Arc<dyn ContextReportObserver>>,
    /// Optional fail-open observer notified with normalized HTTP response
    /// metadata after each provider request.
    pub response_observer: Option<Arc<dyn ProviderResponseObserver>>,
    /// Optional metadata-only observer notified with [`ApprovalAuditEvent`]s.
    pub approval_audit_observer: Option<Arc<dyn ApprovalAuditObserver>>,
    /// Optional unified metadata-only [`ObservabilitySink`].
    pub observability_sink: Option<Arc<dyn ObservabilitySink>>,
    /// Optional persistent monotonic grant store.
    pub grant_store: Option<Arc<dyn GrantStore>>,
    /// Injected extension host specification.
    #[cfg(feature = "extensions")]
    pub extension_host: Option<ExtensionHostSpec>,
    /// Explicit host-wide disable; wins over extension host spec and preloaded hosts.
    pub extensions_disabled: bool,
    /// Host-provided feature names advertised as `feature:<name>` tokens.
    pub extension_features: Vec<String>,
    /// Host-registered custom permission mode names accepted in addition to
    /// `PermissionMode::BUILTIN_MODES`.
    pub custom_permission_modes: Vec<String>,
    /// Optional static validator for package entry scripts; hosts that
    /// understand a script runtime inject it (for example the Lua validator).
    #[cfg(feature = "packages")]
    pub package_validator: Option<Arc<dyn PackageValidator>>,
    /// Shared user-input slot; when supplied, `set_user_input_broker` writes
    /// this slot so host tools that captured it observe the broker.
    pub user_input_slot: Option<UserInputSlot>,
    /// Optional host-injected durable state backend for `App`/`User` scopes.
    /// Disabled (`None`) by default, rejecting App/User writes fail-closed.
    pub host_state_backend: Option<Arc<dyn HostStateBackend>>,
    /// Optional scoped artifact facade attached to invocation execution services.
    pub artifact_facade: Option<Arc<ScopedArtifactFacade>>,
    /// Optional detached background task registry attached to this session.
    #[cfg(feature = "tasks")]
    pub task_registry: Option<Arc<loom_tasks::TaskRegistry>>,
    /// Whether `RuntimeSession::new` / `resume` acquires an exclusive writer
    /// lease when the backing store supports leases. Defaults to `true`.
    pub acquire_writer_lease: bool,
    /// Maximum number of consecutive post-settle (`agent_settled`) wake
    /// continuations before requiring a fresh user turn to reset the budget.
    /// Defaults to [`DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS`]; `0` disables
    /// post-settle wake continuations.
    pub max_settled_wake_continuations: usize,
    /// Allow session creation to fall back to [`crate::UnconfiguredProvider`]
    /// when provider construction fails due to missing API key or auth config.
    /// Defaults to `false` (fail-fast).
    pub allow_unconfigured_provider: bool,
    /// Optional custom error message emitted by [`crate::UnconfiguredProvider`]
    /// when `allow_unconfigured_provider` is enabled.
    pub unconfigured_provider_message: Option<String>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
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
            config_dir: None,
            clock: None,
            provider_factory: None,
            model_catalog: None,
            resource_loader: None,
            event_sink: None,
            context_report_observer: None,
            response_observer: None,
            approval_audit_observer: None,
            observability_sink: None,
            grant_store: None,
            #[cfg(feature = "extensions")]
            extension_host: None,
            extensions_disabled: false,
            extension_features: Vec::new(),
            custom_permission_modes: Vec::new(),
            #[cfg(feature = "packages")]
            package_validator: None,
            user_input_slot: None,
            host_state_backend: None,
            artifact_facade: None,
            #[cfg(feature = "tasks")]
            task_registry: None,
            acquire_writer_lease: true,
            max_settled_wake_continuations: DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS,
            allow_unconfigured_provider: false,
            unconfigured_provider_message: None,
        }
    }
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

    /// Supply MCP config from explicit host-chosen paths. The project path is
    /// read only when `project_trusted` is true.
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

    /// Supply already-parsed MCP server settings without touching files.
    #[cfg(feature = "mcp")]
    pub fn with_mcp_settings(mut self, settings: McpSettings) -> Self {
        self.mcp_config = Some(McpConfig::settings(settings));
        self
    }

    /// Supply a host-constructed MCP config.
    #[cfg(feature = "mcp")]
    pub fn with_mcp_config(mut self, config: McpConfig) -> Self {
        self.mcp_config = Some(config);
        self
    }

    /// Set the MCP server connection policy (`OnDemand`, `Background`, or `Eager`).
    #[cfg(feature = "mcp")]
    pub fn with_mcp_connect_policy(mut self, policy: McpConnectPolicy) -> Self {
        self.mcp_connect_policy = policy;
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

    pub fn with_context_report_observer(
        mut self,
        observer: Arc<dyn ContextReportObserver>,
    ) -> Self {
        self.context_report_observer = Some(observer);
        self
    }

    /// Install or replace the fail-open [`ProviderResponseObserver`] attached
    /// to constructed HTTP providers.
    pub fn with_response_observer(mut self, observer: Arc<dyn ProviderResponseObserver>) -> Self {
        self.response_observer = Some(observer);
        self
    }

    /// Disable provider HTTP response observation for this session.
    pub fn without_response_observer(mut self) -> Self {
        self.response_observer = None;
        self
    }

    /// Install or replace the metadata-only [`ApprovalAuditObserver`].
    pub fn with_approval_audit_observer(
        mut self,
        observer: Arc<dyn ApprovalAuditObserver>,
    ) -> Self {
        self.approval_audit_observer = Some(observer);
        self
    }

    /// Disable approval audit observation for this session.
    pub fn without_approval_audit_observer(mut self) -> Self {
        self.approval_audit_observer = None;
        self
    }

    /// Install or replace the unified metadata-only [`ObservabilitySink`].
    pub fn with_observability_sink(mut self, sink: Arc<dyn ObservabilitySink>) -> Self {
        self.observability_sink = Some(sink);
        self
    }

    /// Disable unified observability export for this session.
    pub fn without_observability_sink(mut self) -> Self {
        self.observability_sink = None;
        self
    }

    /// Install or replace the persistent monotonic [`GrantStore`].
    pub fn with_grant_store(mut self, store: Arc<dyn GrantStore>) -> Self {
        self.grant_store = Some(store);
        self
    }

    /// Disable persistent grant storage for this session.
    pub fn without_grant_store(mut self) -> Self {
        self.grant_store = None;
        self
    }

    /// Inject an extension host specification for this session.
    #[cfg(feature = "extensions")]
    pub fn with_extension_host_spec(mut self, spec: ExtensionHostSpec) -> Self {
        self.extension_host = Some(spec);
        self.extensions_disabled = false;
        self
    }

    /// Set the extension host explicitly (`None` disables extensions,
    /// including preloaded hosts).
    #[cfg(feature = "extensions")]
    pub fn with_extension_host(mut self, spec: Option<ExtensionHostSpec>) -> Self {
        self.extensions_disabled = spec.is_none();
        self.extension_host = spec;
        self
    }

    /// Attach a preloaded [`RuntimeExtensionController`] to this session.
    #[cfg(feature = "extensions")]
    pub fn with_extension_controller(
        mut self,
        controller: Arc<RuntimeExtensionController>,
    ) -> Self {
        self.extension_host = Some(ExtensionHostSpec::from_controller(controller));
        self.extensions_disabled = false;
        self
    }

    /// Attach a microkernel [`loom_ext_host::CompositeExtensionHost`] to this
    /// session.
    #[cfg(feature = "extensions")]
    pub fn with_composite_host(mut self, host: Arc<loom_ext_host::CompositeExtensionHost>) -> Self {
        self.extension_host = Some(ExtensionHostSpec::from_composite_host(host));
        self.extensions_disabled = false;
        self
    }

    /// Register host-specific custom permission mode names accepted alongside
    /// `PermissionMode::BUILTIN_MODES`.
    pub fn with_custom_permission_modes(mut self, modes: Vec<String>) -> Self {
        self.custom_permission_modes = modes;
        self
    }

    /// Disables extensions for this session: no host is created or called and
    /// no extension tools/hooks/middleware load.
    pub fn without_extensions(mut self) -> Self {
        #[cfg(feature = "extensions")]
        {
            self.extension_host = None;
        }
        self.extensions_disabled = true;
        self
    }

    /// Advertise host-provided features in extension host capabilities.
    pub fn with_extension_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extension_features = features.into_iter().map(Into::into).collect();
        self
    }

    /// Add one host-provided feature (for example `scripting`).
    pub fn with_extension_feature(mut self, feature: impl Into<String>) -> Self {
        self.extension_features.push(feature.into());
        self
    }

    /// Inject the package entry validator used by package discovery.
    #[cfg(feature = "packages")]
    pub fn with_package_validator(mut self, validator: Arc<dyn PackageValidator>) -> Self {
        self.package_validator = Some(validator);
        self
    }

    /// Share a user-input slot between the session and host tools.
    pub fn with_user_input_slot(mut self, slot: UserInputSlot) -> Self {
        self.user_input_slot = Some(slot);
        self
    }

    /// Inject an optional durable `App`/`User` state backend.
    pub fn with_host_state_backend(mut self, backend: Arc<dyn HostStateBackend>) -> Self {
        self.host_state_backend = Some(backend);
        self
    }

    /// Inject a [`ScopedArtifactFacade`] exposed through execution services.
    pub fn with_artifact_facade(mut self, facade: Arc<ScopedArtifactFacade>) -> Self {
        self.artifact_facade = Some(facade);
        self
    }

    /// Attach an optional [`loom_tasks::TaskRegistry`] to this session.
    #[cfg(feature = "tasks")]
    pub fn with_task_registry(mut self, registry: Arc<loom_tasks::TaskRegistry>) -> Self {
        self.task_registry = Some(registry);
        self
    }

    /// Configure whether `RuntimeSession` acquires an exclusive writer lease
    /// on stores that support writer leases (defaults to `true`).
    pub fn with_acquire_writer_lease(mut self, acquire: bool) -> Self {
        self.acquire_writer_lease = acquire;
        self
    }

    /// Configure the cross-wake settle continuation budget. Setting `0`
    /// disables post-settle wake continuations.
    pub fn with_max_settled_wake_continuations(mut self, max: usize) -> Self {
        self.max_settled_wake_continuations = max;
        self
    }

    /// Allow session creation to fall back to [`crate::UnconfiguredProvider`]
    /// when provider construction fails due to missing credentials.
    pub fn with_allow_unconfigured_provider(mut self, allow: bool) -> Self {
        self.allow_unconfigured_provider = allow;
        self
    }

    /// Override the error message emitted by [`crate::UnconfiguredProvider`].
    pub fn with_unconfigured_provider_message(mut self, message: impl Into<String>) -> Self {
        self.unconfigured_provider_message = Some(message.into());
        self
    }
}

/// Resolve the API key store from options, defaulting to the provider crate's
/// environment-backed store. Hosts wanting no process environment inject a
/// store (for example `MemoryApiKeyStore`).
pub fn options_api_key_store(options: &SessionOptions) -> Arc<dyn ApiKeyStore> {
    options
        .api_key_store
        .clone()
        .unwrap_or_else(|| Arc::new(EnvApiKeyStore::new()))
}

/// Resolved per-session services: explicit overrides with defaults bound to
/// the host-supplied paths at construction time.
#[derive(Clone)]
pub struct SessionServices {
    paths: SessionPaths,
    config_dir: Option<PathBuf>,
    layout: WorkspaceLayout,
    session_store: Arc<dyn SessionStore>,
    blob_store: Arc<dyn BlobStore>,
    explicit_blob_store: bool,
    summarizer: Option<Arc<dyn Summarizer>>,
    api_key_store: Arc<dyn ApiKeyStore>,
    provider_oauth_store: Option<Arc<dyn CredentialStore>>,
    provider_auth: Option<Arc<dyn AuthProvider>>,
    model_resolver: Arc<dyn ModelResolver>,
    token_counter: Arc<dyn TokenCounter>,
    #[cfg(feature = "mcp")]
    mcp_oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    #[cfg(feature = "mcp")]
    mcp_config: Option<McpConfig>,
    #[cfg(feature = "mcp")]
    mcp_connect_policy: McpConnectPolicy,
    clock: Arc<dyn Clock>,
    header_hooks: Arc<Mutex<HookRegistry>>,
    provider_factory: Arc<ProviderFactory>,
    base_catalog: ModelCatalog,
    resource_loader: Arc<dyn ResourceLoader>,
    event_sink: Option<Arc<dyn SessionEventSink>>,
    context_report_observer: Option<Arc<dyn ContextReportObserver>>,
    response_observer: Option<Arc<dyn ProviderResponseObserver>>,
    approval_audit_observer: Option<Arc<dyn ApprovalAuditObserver>>,
    observability_sink: ObservabilitySinkSlot,
    grant_store: Option<Arc<dyn GrantStore>>,
    #[cfg(feature = "extensions")]
    extension_host: Option<ExtensionHostSpec>,
    extensions_disabled: bool,
    extension_features: Vec<String>,
    custom_permission_modes: Vec<String>,
    #[cfg(feature = "packages")]
    package_validator: Option<Arc<dyn PackageValidator>>,
    user_input_slot: Option<UserInputSlot>,
    host_state_backend: Option<Arc<dyn HostStateBackend>>,
    artifact_facade: Option<Arc<ScopedArtifactFacade>>,
    #[cfg(feature = "tasks")]
    task_registry: Option<Arc<loom_tasks::TaskRegistry>>,
    acquire_writer_lease: bool,
    max_settled_wake_continuations: usize,
    allow_unconfigured_provider: bool,
    unconfigured_provider_message: Option<String>,
}

impl SessionServices {
    pub fn new(paths: SessionPaths, options: SessionOptions) -> Self {
        let config_dir = options
            .config_dir
            .clone()
            .or_else(|| paths.config_dir.clone());
        let mut layout = WorkspaceLayout::new(paths.workspace(), &paths.state_dir_name);
        if let Some(dir) = &config_dir {
            layout = layout.with_config_dir(dir);
        }
        if let Some(dir) = &paths.state_dir {
            layout = layout.with_state_dir(dir);
        }
        let api_key_store = options_api_key_store(&options);
        let session_store = options.session_store.unwrap_or_else(|| {
            Arc::new(FileSessionStore::new(
                paths.sessions_dir(DEFAULT_SESSIONS_SUBDIR),
            ))
        });
        let explicit_blob_store = options.blob_store.is_some();
        let blob_store = options
            .blob_store
            .unwrap_or_else(|| Arc::new(FileBlobStore::for_layout(&layout)));
        let extensions_disabled = options.extensions_disabled;
        #[cfg(feature = "extensions")]
        let extension_host = if extensions_disabled {
            None
        } else {
            options.extension_host
        };
        let provider_factory = options
            .provider_factory
            .unwrap_or_else(|| Arc::new(ProviderFactory::builtin()));
        let base_catalog = options
            .model_catalog
            .unwrap_or_else(|| provider_factory.builtin_catalog());
        Self {
            paths,
            config_dir,
            layout,
            session_store,
            blob_store,
            explicit_blob_store,
            summarizer: options.summarizer,
            api_key_store,
            provider_oauth_store: options.provider_oauth_store,
            provider_auth: options.provider_auth,
            model_resolver: options
                .model_resolver
                .unwrap_or_else(|| Arc::new(CatalogModelResolver::new())),
            token_counter: options
                .token_counter
                .unwrap_or_else(|| Arc::new(HeuristicTokenCounter::new())),
            #[cfg(feature = "mcp")]
            mcp_oauth_store: options.mcp_oauth_store,
            #[cfg(feature = "mcp")]
            mcp_config: options.mcp_config,
            #[cfg(feature = "mcp")]
            mcp_connect_policy: options.mcp_connect_policy,
            clock: options
                .clock
                .unwrap_or_else(|| Arc::new(SystemClock::new())),
            header_hooks: Arc::new(Mutex::new(HookRegistry::new())),
            provider_factory,
            base_catalog,
            resource_loader: options
                .resource_loader
                .unwrap_or_else(|| Arc::new(DefaultResourceLoader::new())),
            event_sink: options.event_sink,
            context_report_observer: options.context_report_observer,
            response_observer: options.response_observer,
            approval_audit_observer: options.approval_audit_observer,
            observability_sink: match options.observability_sink {
                Some(sink) => crate::slot::SharedSlot::new(sink),
                None => crate::slot::SharedSlot::empty(),
            },
            grant_store: options.grant_store,
            #[cfg(feature = "extensions")]
            extension_host,
            extensions_disabled,
            extension_features: options.extension_features,
            custom_permission_modes: options.custom_permission_modes,
            #[cfg(feature = "packages")]
            package_validator: options.package_validator,
            user_input_slot: options.user_input_slot,
            host_state_backend: options.host_state_backend,
            artifact_facade: options.artifact_facade,
            #[cfg(feature = "tasks")]
            task_registry: options.task_registry,
            acquire_writer_lease: options.acquire_writer_lease,
            max_settled_wake_continuations: options.max_settled_wake_continuations,
            allow_unconfigured_provider: options.allow_unconfigured_provider,
            unconfigured_provider_message: options.unconfigured_provider_message,
        }
    }

    /// Optional host-injected durable `App`/`User` state backend.
    pub fn host_state_backend(&self) -> Option<Arc<dyn HostStateBackend>> {
        self.host_state_backend.clone()
    }

    /// Optional scoped artifact facade attached to execution services.
    pub fn artifact_facade(&self) -> Option<Arc<ScopedArtifactFacade>> {
        self.artifact_facade.clone()
    }

    /// Optional detached background task registry attached to this session.
    #[cfg(feature = "tasks")]
    pub fn task_registry(&self) -> Option<Arc<loom_tasks::TaskRegistry>> {
        self.task_registry.clone()
    }

    /// Whether `RuntimeSession` should acquire a writer lease when supported.
    pub fn acquire_writer_lease(&self) -> bool {
        self.acquire_writer_lease
    }

    /// Configured maximum consecutive post-settle wake continuations.
    pub fn max_settled_wake_continuations(&self) -> usize {
        self.max_settled_wake_continuations
    }

    /// Whether missing credentials fall back to [`crate::UnconfiguredProvider`].
    pub fn allow_unconfigured_provider(&self) -> bool {
        self.allow_unconfigured_provider
    }

    /// Optional custom error message for [`crate::UnconfiguredProvider`].
    pub fn unconfigured_provider_message(&self) -> Option<&str> {
        self.unconfigured_provider_message.as_deref()
    }

    /// Host-supplied shared user-input slot, when one was injected.
    pub fn user_input_slot(&self) -> Option<UserInputSlot> {
        self.user_input_slot.clone()
    }

    /// Resolved extension host specification, or `None` when extensions are
    /// disabled or unset.
    #[cfg(feature = "extensions")]
    pub fn extension_host_spec(&self) -> Option<&ExtensionHostSpec> {
        self.extension_host.as_ref()
    }

    /// Attached preloaded composite extension host, if any.
    #[cfg(feature = "extensions")]
    pub fn composite_host(&self) -> Option<Arc<loom_ext_host::CompositeExtensionHost>> {
        self.extension_host.as_ref().and_then(|spec| {
            spec.preloaded_controller
                .as_ref()
                .map(|c| c.host())
                .or_else(|| spec.preloaded_host.clone())
        })
    }

    /// Host-registered custom permission mode names.
    pub fn custom_permission_modes(&self) -> &[String] {
        &self.custom_permission_modes
    }

    /// Whether the host explicitly disabled extensions for this session.
    pub fn extensions_disabled(&self) -> bool {
        self.extensions_disabled
    }

    /// Host-provided extension feature names.
    pub fn extension_features(&self) -> &[String] {
        &self.extension_features
    }

    /// Resolved package entry validator, when the host injected one.
    #[cfg(feature = "packages")]
    pub fn package_validator(&self) -> Option<Arc<dyn PackageValidator>> {
        self.package_validator.clone()
    }

    pub fn paths(&self) -> &SessionPaths {
        &self.paths
    }

    pub fn workspace(&self) -> &Path {
        self.paths.workspace()
    }

    /// Resolved user config root, or `None` when the host supplied none.
    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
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
    /// re-rooted at `workspace` using the same state dir name and config dir.
    pub fn blob_store_for_workspace(&self, workspace: impl AsRef<Path>) -> Arc<dyn BlobStore> {
        if self.explicit_blob_store
            || (self.paths.state_dir.is_some() && workspace.as_ref() == self.paths.workspace())
        {
            self.blob_store.clone()
        } else {
            let mut layout =
                WorkspaceLayout::new(workspace.as_ref(), self.paths.state_dir_name.clone());
            if let Some(dir) = &self.config_dir {
                layout = layout.with_config_dir(dir);
            }
            Arc::new(FileBlobStore::for_layout(&layout))
        }
    }

    pub fn api_key_store(&self) -> Arc<dyn ApiKeyStore> {
        self.api_key_store.clone()
    }

    pub fn provider_oauth_store(&self) -> Option<Arc<dyn CredentialStore>> {
        self.provider_oauth_store.clone()
    }

    pub fn provider_auth(&self) -> Option<Arc<dyn AuthProvider>> {
        self.provider_auth.clone()
    }

    pub fn model_resolver(&self) -> Arc<dyn ModelResolver> {
        Arc::clone(&self.model_resolver)
    }

    pub fn token_counter(&self) -> Arc<dyn TokenCounter> {
        Arc::clone(&self.token_counter)
    }

    #[cfg(feature = "mcp")]
    pub fn mcp_oauth_store(&self) -> Option<Arc<dyn OAuthTokenStore>> {
        self.mcp_oauth_store.clone()
    }

    /// Host-supplied MCP configuration, when one was configured.
    #[cfg(feature = "mcp")]
    pub fn mcp_config(&self) -> Option<&McpConfig> {
        self.mcp_config.as_ref()
    }

    /// Configured MCP connection policy (`OnDemand` by default).
    #[cfg(feature = "mcp")]
    pub fn mcp_connect_policy(&self) -> McpConnectPolicy {
        self.mcp_connect_policy
    }

    /// Replace the resolved MCP configuration after a runtime session updates
    /// an explicit user config path.
    #[cfg(feature = "mcp")]
    pub(crate) fn set_mcp_config(&mut self, config: Option<McpConfig>) {
        self.mcp_config = config;
    }

    pub fn injected_summarizer(&self) -> Option<Arc<dyn Summarizer>> {
        self.summarizer.clone()
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    pub fn provider_factory(&self) -> Arc<ProviderFactory> {
        Arc::clone(&self.provider_factory)
    }

    pub fn base_model_catalog(&self) -> &ModelCatalog {
        &self.base_catalog
    }

    pub fn build_model_catalog(&self, config: &RuntimeConfig) -> ModelCatalog {
        build_catalog_with_base(config, self.base_catalog.clone())
    }

    pub fn resource_loader(&self) -> Arc<dyn ResourceLoader> {
        self.resource_loader.clone()
    }

    pub fn load_base_resources(&self, project_trusted: bool) -> ResourceSet {
        self.resource_loader.load(&self.layout, project_trusted)
    }

    pub fn load_base_resources_with_filters(
        &self,
        project_trusted: bool,
        filters: &loom_resources::ResourceFilterSet,
    ) -> ResourceSet {
        self.resource_loader
            .load_with_filters(&self.layout, project_trusted, filters)
    }

    pub fn load_base_resources_with_filters_and_skills(
        &self,
        project_trusted: bool,
        filters: &loom_resources::ResourceFilterSet,
        load_skills: bool,
    ) -> ResourceSet {
        self.resource_loader.load_with_filters_and_skills(
            &self.layout,
            project_trusted,
            filters,
            load_skills,
        )
    }

    pub fn load_base_resources_request(
        &self,
        request: &loom_resources::ResourceLoadRequest<'_>,
    ) -> Result<ResourceSet, loom_core::LoomError> {
        self.resource_loader.load_request(request)
    }

    pub fn event_sink(&self) -> Option<Arc<dyn SessionEventSink>> {
        self.event_sink.clone()
    }

    pub fn context_report_observer(&self) -> Option<Arc<dyn ContextReportObserver>> {
        self.context_report_observer.clone()
    }

    pub fn response_observer(&self) -> Option<Arc<dyn ProviderResponseObserver>> {
        self.response_observer.clone()
    }

    pub fn approval_audit_observer(&self) -> Option<Arc<dyn ApprovalAuditObserver>> {
        self.approval_audit_observer.clone()
    }

    pub fn emit_approval_audit(&self, event: &ApprovalAuditEvent) {
        if let Some(observer) = &self.approval_audit_observer {
            observer.on_approval_audit(event);
        }
        if let Some(sink) = self.observability_sink() {
            sink.record(ObservabilityRecord::ApprovalAudit(event.clone()).redacted());
        }
    }

    pub fn observability_sink(&self) -> Option<Arc<dyn ObservabilitySink>> {
        self.observability_sink.get()
    }

    pub(crate) fn observability_sink_slot(&self) -> ObservabilitySinkSlot {
        self.observability_sink.clone()
    }

    pub fn set_observability_sink(&self, sink: Option<Arc<dyn ObservabilitySink>>) {
        self.observability_sink.set(sink);
    }

    pub fn emit_observability(&self, record: ObservabilityRecord) {
        if let Some(sink) = self.observability_sink() {
            sink.record(record.redacted());
        }
    }

    pub fn grant_store(&self) -> Option<Arc<dyn GrantStore>> {
        self.grant_store.clone()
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
        Arc::new(RequestHeaderBridge::new(Arc::clone(&self.header_hooks)))
    }

    /// User-level config path when a config directory was supplied; hosts own
    /// the file format and writing.
    pub fn user_config_path(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("config.toml"))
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
        self.summarizer_with_cache_prefix(provider, resolved, budget, cancel, retry, None)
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
        cache_prefix: Option<SummarizerCachePrefix>,
    ) -> Arc<dyn Summarizer> {
        self.summarizer_with_cache_prefix_and_execution(SummarizerRequest {
            provider,
            resolved,
            budget,
            cancel,
            retry,
            cache_prefix,
            execution: None,
        })
    }

    /// Like [`Self::summarizer_with_cache_prefix`], also attaching parent
    /// execution lineage so auxiliary compaction calls preserve
    /// `session_id`, `branch_id`, `agent_id`, and `invocation_id`.
    pub fn summarizer_with_cache_prefix_and_execution(
        &self,
        req: SummarizerRequest<'_>,
    ) -> Arc<dyn Summarizer> {
        if let Some(summarizer) = &self.summarizer {
            return summarizer.clone();
        }
        let mut summarizer = ProviderSummarizer::new(
            req.provider,
            req.resolved.model.clone(),
            req.resolved.params.clone(),
        )
        .with_budget(req.budget);
        if let Some(cancel) = req.cancel {
            summarizer = summarizer.with_cancel(cancel);
        }
        if let Some(retry) = req.retry {
            summarizer = summarizer.with_retry(retry);
        }
        if let Some(prefix) = req.cache_prefix {
            summarizer = summarizer.with_cache_prefix(prefix);
        }
        if let Some(execution) = req.execution {
            summarizer = summarizer.with_execution(execution);
        }
        Arc::new(summarizer)
    }
}

/// Parameters for constructing a session [`Summarizer`] via
/// [`SessionServices::summarizer_with_cache_prefix_and_execution`].
pub struct SummarizerRequest<'a> {
    pub provider: Arc<dyn ModelProvider>,
    pub resolved: &'a ResolvedModel,
    pub budget: Option<Arc<RolloutBudget>>,
    pub cancel: Option<CancellationToken>,
    pub retry: Option<loom_core::RetryConfig>,
    pub cache_prefix: Option<SummarizerCachePrefix>,
    pub execution: Option<loom_core::ExecutionRef>,
}

/// Constructor helper taking explicit session paths.
pub fn session_services(paths: SessionPaths, options: SessionOptions) -> SessionServices {
    SessionServices::new(paths, options)
}
