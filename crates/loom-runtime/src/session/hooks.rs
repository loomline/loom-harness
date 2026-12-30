//! Host seams supplied to a [`RuntimeSession`](super::RuntimeSession).
//!
//! Hosts own text, tools, prompt assembly, permission and compaction policy;
//! the runtime owns persistence, ordering, and the agent loop.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_compaction::CompactionHandler;
use loom_core::{
    Hook, HookRegistry, LoomError, Middleware, PermissionBroker, PermissionMode, PromptSection,
    RequestProjector, Tool, ToolDefinition, ToolGroup,
};
use loom_protocol::results::CommandInfo;
use loom_resources::{
    ResourceFilterSet, ResourceSet, ResourceSnapshotHandle, SkillBodyReader, SkillIndexRenderer,
    SkillLoadCache,
};
use loom_session::{MicroCompactionConfig, SessionStore};
use loom_subagent::RolloutBudget;

use crate::catalog::{EnvKeys, ResolvedModel};
use crate::config::RuntimeConfig;
use crate::context::{
    ClockFn, ContextReportObserver, DefaultProvenanceFormatter, ErrorEvidenceConfig,
    FailureLoopConfig, ProvenanceFormatter, S3BudgetConfig,
};
use crate::context_files::ContextFilePolicy;
use crate::extensions::ResourcePolicyFn;
#[cfg(feature = "extensions")]
use crate::extensions::RuntimeExtensionController;
use crate::middleware::MiddlewareLayer;
use crate::permission::PermissionOverlay;
use crate::prompt::PromptParts;
use crate::tools::{ContextToolsConfig, HandleAccessPolicy, ToolOverlayPolicy, ToolSearchIndex};

use super::commands::CommandSpec;
#[cfg(feature = "app-server")]
use super::contributors::ApprovalRecorderWrapper;
use super::contributors::{
    AsyncShutdownHook, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT, SessionContributor,
};
use super::seams::{
    BackgroundInputHook, ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, SessionSwitchHook,
    ShutdownHook,
};
use super::skills::SkillsRuntimeConfig;
use crate::model_rewrite::ModelRewritePolicy;

/// Host-visible inputs to prompt assembly, evaluated on initial build and on
/// every agent rebuild (model switch, extension reload).
pub struct PromptContext<'a> {
    pub workspace: &'a Path,
    pub config: &'a RuntimeConfig,
    pub resources: &'a ResourceSet,
    pub context: &'a [PromptSection],
    pub tools: &'a [ToolDefinition],
    pub skills_config: &'a SkillsRuntimeConfig,
    /// Pre-rendered S0 skill metadata index body (`Some(...)` only when skills
    /// are enabled, a `"skill"` tool is registered in the effective toolkit,
    /// and the configured [`SkillIndexRenderer`] produces a non-empty body).
    /// Custom `prompt_assembler` implementations should consume this field
    /// directly instead of re-rendering from `resources` so tool filtering,
    /// `skills_config.enabled`, byte budgets, and custom renderers stay
    /// consistent.
    pub skills_metadata_body: Option<&'a str>,
}

/// Callback producing host prompt parts from the current session state.
pub type PromptAssembler = Arc<dyn Fn(&PromptContext<'_>) -> PromptParts + Send + Sync>;

/// Host-visible inputs available while rebuilding base tools.
pub struct ToolBuildContext<'a> {
    pub resources: &'a ResourceSet,
    pub resource_snapshot: &'a ResourceSnapshotHandle,
    pub config: &'a RuntimeConfig,
    pub resolved: &'a ResolvedModel,
    pub store: &'a Arc<dyn SessionStore>,
    pub skills_config: &'a SkillsRuntimeConfig,
    pub skill_load_cache: &'a Arc<dyn SkillLoadCache>,
    pub skill_body_reader: Option<&'a Arc<dyn SkillBodyReader>>,
    #[cfg(feature = "extensions")]
    pub extension_controller: Option<&'a Arc<RuntimeExtensionController>>,
    #[cfg(feature = "extensions")]
    pub composite_host: Option<&'a Arc<loom_ext_host::CompositeExtensionHost>>,
    /// Active or candidate staged extension contributions for this rebuild.
    /// During atomic extension reloads this carries generation `N+1` while
    /// `composite_host` remains at generation `N` until commit.
    #[cfg(feature = "extensions")]
    pub extension_contributions: Option<&'a loom_ext::abi::ExtensionContributionSet>,
    /// Candidate package-discovered subagent definitions during pre-commit
    /// extension reload preparation (`None` on non-reload rebuilds).
    pub candidate_package_subagents: Option<&'a [loom_subagent::SubagentDefinition]>,
}

/// Callback producing base tools from candidate session state on every
/// rebuild.
pub type BaseToolsProvider = Arc<dyn Fn(&ToolBuildContext<'_>) -> Vec<Arc<dyn Tool>> + Send + Sync>;

/// Host eligibility check for a resolved model whose provider is not supplied
/// by an extension provider.
pub type ProviderPolicy = Arc<dyn Fn(&ResolvedModel) -> Result<(), LoomError> + Send + Sync>;

/// Host callback supplying extra metadata entries merged into
/// [`loom_ext::abi::AbiExecutionScope::host`].
pub type ScopeMetadataProvider = Arc<dyn Fn() -> BTreeMap<String, serde_json::Value> + Send + Sync>;

/// Host callback supplying extra UI descriptors merged with extension-owned UI
/// descriptors for `ui_descriptor_state`.
pub type HostUiDescriptorsProvider = Arc<
    dyn Fn() -> (
            Vec<loom_ui_contract::UiDescriptor>,
            Vec<loom_ui_contract::UiRenderDescriptor>,
        ) + Send
        + Sync,
>;

/// Host-provided command handler reachable through
/// [`RuntimeSession::run_command`](super::RuntimeSession::run_command).
#[async_trait]
pub trait CommandHandler: Send + Sync {
    fn description(&self) -> &str {
        ""
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError>;
}

/// Adapter turning a boxed-future closure into a [`CommandHandler`].
pub struct CommandHandlerFn<F>(pub F);

impl<F> CommandHandlerFn<F> {
    pub fn new(handler: F) -> Self {
        Self(handler)
    }
}

#[async_trait]
impl<F> CommandHandler for CommandHandlerFn<F>
where
    F: for<'a> Fn(&'a str) -> BoxFuture<'a, Result<String, LoomError>> + Send + Sync,
{
    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        (self.0)(args).await
    }
}

/// Host-supplied construction and rebuild seams for a runtime session.
#[derive(Clone)]
pub struct RuntimeHooks {
    pub base_tools: Vec<Arc<dyn Tool>>,
    /// Host callback producing base tools from the current merged session
    /// resources, evaluated on every agent rebuild (for example to add or
    /// remove a skill tool when resource discovery changes).
    pub base_tools_provider: Option<BaseToolsProvider>,
    pub tool_groups: Vec<ToolGroup>,
    pub tool_policy: Arc<dyn ToolOverlayPolicy>,
    pub prompt_parts: PromptParts,
    pub prompt_assembler: Option<PromptAssembler>,
    pub context_files: ContextFilePolicy,
    pub hooks: HookRegistry,
    pub middlewares: Vec<MiddlewareLayer>,
    pub extra_middlewares: Vec<Arc<dyn Middleware>>,
    pub permission_overlay: Option<Arc<dyn PermissionOverlay>>,
    /// Additive permission overlays evaluated after [`Self::permission_overlay`]
    /// in registration order; any denial short-circuits subsequent overlays.
    pub permission_overlays: Vec<Arc<dyn PermissionOverlay>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
    /// Host-supplied protected authority-bearing path glob patterns passed to
    /// [`loom_policy::PolicyEngine::with_protected_paths`].
    pub protected_paths: Vec<String>,
    /// Opt-in fail-closed read-only shell classifier (disabled by default).
    pub readonly_shell_classifier: Option<loom_policy::ReadOnlyShellPolicy>,
    /// Optional persistent monotonic [`crate::permission_grants::GrantStore`].
    pub grant_store: Option<Arc<dyn crate::permission_grants::GrantStore>>,
    /// Optional shared [`crate::permission_grants::SessionGrantCache`] (for
    /// sharing live session grants with subagents or secondary hosts).
    pub session_grants: Option<crate::permission_grants::SessionGrantCache>,
    /// Host policy checked before building a config-configured provider.
    pub provider_policy: Option<ProviderPolicy>,
    pub default_permission_mode: Option<String>,
    /// Host-registered custom permission mode names accepted alongside
    /// `PermissionMode::BUILTIN_MODES`.
    pub custom_permission_modes: Vec<String>,
    /// Optional callback supplying host-owned metadata merged into
    /// [`ExecutionScope::host`].
    pub scope_metadata_provider: Option<ScopeMetadataProvider>,
    /// Optional callback contributing host-owned UI descriptors without
    /// wrapping the app-server backend.
    pub host_ui_descriptors: Option<HostUiDescriptorsProvider>,
    /// Additive host UI descriptor providers merged after
    /// [`Self::host_ui_descriptors`] in registration order.
    pub host_ui_descriptor_providers: Vec<HostUiDescriptorsProvider>,
    /// Host-provided extension feature names advertised as `feature:<name>`.
    pub extension_features: Vec<String>,
    /// Rich command registrations (`RuntimeCommandHandler` or `ActionOnly`)
    /// resolved through [`crate::CommandRegistry`].
    pub command_specs: BTreeMap<String, CommandSpec>,
    pub command_handlers: BTreeMap<String, Arc<dyn CommandHandler>>,
    /// Whether the runtime automatically registers the built-in `/mcp` command
    /// when MCP is configured. Set to `false` when the host registers or
    /// disables `/mcp` explicitly.
    pub register_mcp_command: bool,
    /// Explicit compaction handler for the middleware; wins over the generic
    /// session-backed summarizer handler.
    pub compaction_handler: Option<Arc<dyn CompactionHandler>>,
    /// Install the generic session-backed compaction middleware using
    /// `ProviderSummarizer` and the configured compaction thresholds.
    pub session_compaction: bool,
    /// Host env key names used for provider/model resolution on switches.
    pub env_keys: Option<EnvKeys>,
    /// Host coordination seam for background wake inputs and steered messages.
    pub background_input_hook: Option<Arc<dyn BackgroundInputHook>>,
    /// Host validation of candidate model/config state before commit.
    pub model_config_validator: Option<Arc<dyn ModelConfigValidator>>,
    /// Host policy for extension package roots, preview validation, and
    /// post-reload provider selection.
    pub extension_load_policy: Option<Arc<dyn ExtensionLoadPolicy>>,
    /// Host callbacks around runtime agent rebuilds.
    pub rebuild_hooks: Vec<Arc<dyn RebuildHook>>,
    /// Host cleanup invoked once during session shutdown.
    pub shutdown_hook: Option<Arc<dyn ShutdownHook>>,
    /// Additive sync cleanup hooks invoked in reverse registration order
    /// before [`Self::shutdown_hook`].
    pub shutdown_hooks: Vec<Arc<dyn ShutdownHook>>,
    /// Additive async cleanup hooks invoked in reverse registration order
    /// under [`Self::async_shutdown_timeout`] before sync shutdown hooks.
    pub async_shutdown_hooks: Vec<Arc<dyn AsyncShutdownHook>>,
    /// Per-hook timeout applied to [`Self::async_shutdown_hooks`].
    pub async_shutdown_timeout: Duration,
    /// Wrappers applied in registration order around the base/host
    /// [`loom_app_server::ApprovalRecorder`].
    #[cfg(feature = "app-server")]
    pub approval_recorder_wrappers: Vec<ApprovalRecorderWrapper>,
    /// Async session contributors attached before session construction returns.
    pub session_contributors: Vec<Arc<dyn SessionContributor>>,
    /// Whether this session is attached to an interactive frontend (forwarded
    /// in [`super::SessionAttachContext::interactive`]).
    pub interactive: bool,
    /// Extra capability tool names advertised to extension packages in
    /// addition to host base tools.
    pub capability_tools: Vec<String>,
    /// Extra host package directories scanned during extension loading and
    /// reload (for example bundled packages managed by the host).
    pub package_dirs: Vec<PathBuf>,
    /// Resource filters applied to the merged session resources.
    pub resource_filters: ResourceFilterSet,
    /// Resource policy run last during session resource merging.
    pub resource_policy: Option<ResourcePolicyFn>,
    /// Optional byte cap for rendered skill metadata in system prompts and
    /// truncation diagnostics. `None` uses the default cap; `Some(None)`
    /// disables truncation; `Some(Some(n))` caps metadata to `n` bytes.
    pub skills_metadata_max_bytes: Option<Option<usize>>,
    /// Runtime configuration controlling skill loading, `SkillTool`
    /// auto-registration, S0 `# Skills` prompt injection, and body limits.
    pub skills_config: SkillsRuntimeConfig,
    /// Optional custom S0 skill metadata index renderer overriding
    /// [`loom_resources::DefaultSkillIndexRenderer`].
    pub skill_index_renderer: Option<Arc<dyn SkillIndexRenderer>>,
    /// Optional custom skill body reader overriding
    /// [`loom_resources::VerifiedSkillBodyReader`].
    pub skill_body_reader: Option<Arc<dyn SkillBodyReader>>,
    /// Optional custom or shared session skill load deduplication cache
    /// overriding [`loom_resources::BoundedSkillLoadCache`].
    pub skill_load_cache: Option<Arc<dyn SkillLoadCache>>,
    /// Host rollout budget charged by compaction and branch-summary
    /// summarizer calls.
    pub summarizer_budget: Option<Arc<RolloutBudget>>,
    /// Host callbacks when the runtime switches or resets the session log id.
    pub session_switch_hook: Option<Arc<dyn SessionSwitchHook>>,
    /// Custom [`RequestProjector`] overriding the default runtime projector.
    /// Supply `Arc::new(loom_core::IdentityRequestProjector)` to disable
    /// runtime microcompaction, media capping, and epoch tracking.
    pub request_projector: Option<Arc<dyn RequestProjector>>,
    /// Optional observer notified with a [`crate::ContextReport`] on every
    /// model request projected by the default runtime projector.
    pub context_report_observer: Option<Arc<dyn ContextReportObserver>>,
    /// Optional fail-open observer notified with normalized HTTP response
    /// metadata after each provider request.
    pub response_observer: Option<Arc<dyn loom_providers::ProviderResponseObserver>>,
    /// Ephemeral S3 tail budget policy applied before provider requests.
    /// Defaults to [`S3BudgetConfig::default`] (2,000 total tokens, 600
    /// retrieval tokens, enabled).
    pub s3_budget: S3BudgetConfig,
    /// Optional provenance envelope formatter applied to surviving S3 messages
    /// after [`crate::S3BudgetGate`]. Defaults to
    /// `Some(Arc::new(DefaultProvenanceFormatter))`; set to `None` via
    /// [`Self::without_provenance_formatter`] to disable.
    pub provenance_formatter: Option<Arc<dyn ProvenanceFormatter>>,
    /// Tiered error-aware failure-loop guard configuration. Defaults to
    /// [`FailureLoopConfig::default`] (`error_threshold = 2`,
    /// `non_error_threshold = 4`, `window_size = 16`, `max_nudges = 3`,
    /// `escalate_after = 4`, `escalation = NudgeOnly`, enabled).
    pub loop_guard: FailureLoopConfig,
    /// Bounded, provenance-split S3 error evidence contributor configuration.
    pub error_evidence: ErrorEvidenceConfig,
    /// Opt-in configuration for built-in context recovery tools (`context_read`
    /// and deferred `context_search`). Disabled by default in `loom-runtime`.
    pub context_tools: ContextToolsConfig,
    /// Optional custom [`ToolSearchIndex`] injected into runtime `tool_search`.
    pub tool_search_index: Option<Arc<dyn ToolSearchIndex>>,
    /// Optional batch microcompaction configuration for the default
    /// [`crate::RuntimeRequestProjector`].
    pub microcompact_config: Option<MicroCompactionConfig>,
    /// Optional override for the default projector's idle cache TTL trigger.
    /// Defaults to disabled (`None` / `Some(None)`); `Some(Some(d))` opts into
    /// a custom idle TTL.
    pub idle_cache_ttl: Option<Option<Duration>>,
    /// Optional override for the default projector's media hysteresis slack
    /// added above `max_context_images` before batch eviction.
    pub media_hysteresis_slack: Option<usize>,
    /// Optional deterministic monotonic clock injected into the default
    /// [`crate::RuntimeRequestProjector`].
    pub projector_clock: Option<ClockFn>,
    /// Enforce Step-5 fail-closed hard `input_limit` checks at the pre-provider
    /// send boundary when a positive context window is configured. Defaults to
    /// `true`; secondary hosts may disable via [`Self::without_hard_input_limit`].
    pub hard_input_limit: bool,
    /// Post-`model.request` middleware rewrite validation policy (C3).
    /// Defaults to [`ModelRewritePolicy::RuntimeDefault`].
    pub model_rewrite_policy: ModelRewritePolicy,
}

impl Default for RuntimeHooks {
    fn default() -> Self {
        Self {
            base_tools: Vec::new(),
            base_tools_provider: None,
            tool_groups: Vec::new(),
            tool_policy: Arc::new(crate::tools::AllowAllToolPolicy),
            prompt_parts: PromptParts::new(),
            prompt_assembler: None,
            context_files: ContextFilePolicy::default(),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            extra_middlewares: Vec::new(),
            permission_overlay: None,
            permission_overlays: Vec::new(),
            permission_broker: None,
            protected_paths: Vec::new(),
            readonly_shell_classifier: None,
            grant_store: None,
            session_grants: None,
            provider_policy: None,
            default_permission_mode: Some(PermissionMode::DEFAULT.to_string()),
            custom_permission_modes: Vec::new(),
            scope_metadata_provider: None,
            host_ui_descriptors: None,
            host_ui_descriptor_providers: Vec::new(),
            extension_features: Vec::new(),
            command_specs: BTreeMap::new(),
            command_handlers: BTreeMap::new(),
            register_mcp_command: true,
            compaction_handler: None,
            session_compaction: false,
            env_keys: None,
            background_input_hook: None,
            model_config_validator: None,
            extension_load_policy: None,
            rebuild_hooks: Vec::new(),
            shutdown_hook: None,
            shutdown_hooks: Vec::new(),
            async_shutdown_hooks: Vec::new(),
            async_shutdown_timeout: DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT,
            #[cfg(feature = "app-server")]
            approval_recorder_wrappers: Vec::new(),
            session_contributors: Vec::new(),
            interactive: false,
            capability_tools: Vec::new(),
            package_dirs: Vec::new(),
            resource_filters: ResourceFilterSet::default(),
            resource_policy: None,
            skills_metadata_max_bytes: None,
            skills_config: SkillsRuntimeConfig::enabled(),
            skill_index_renderer: None,
            skill_body_reader: None,
            skill_load_cache: None,
            summarizer_budget: None,
            session_switch_hook: None,
            request_projector: None,
            context_report_observer: None,
            response_observer: None,
            s3_budget: S3BudgetConfig::default(),
            provenance_formatter: Some(Arc::new(DefaultProvenanceFormatter)),
            loop_guard: FailureLoopConfig::default(),
            error_evidence: ErrorEvidenceConfig::default(),
            context_tools: ContextToolsConfig::disabled(),
            tool_search_index: None,
            microcompact_config: None,
            idle_cache_ttl: None,
            media_hysteresis_slack: None,
            projector_clock: None,
            hard_input_limit: true,
            model_rewrite_policy: ModelRewritePolicy::RuntimeDefault,
        }
    }
}

impl RuntimeHooks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_base_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.base_tools = tools.into_iter().collect();
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.base_tools.push(tool);
        self
    }

    pub fn with_base_tools_provider<F>(mut self, provider: F) -> Self
    where
        F: Fn(&ToolBuildContext<'_>) -> Vec<Arc<dyn Tool>> + Send + Sync + 'static,
    {
        self.base_tools_provider = Some(Arc::new(provider));
        self
    }

    pub fn with_tool_groups(mut self, groups: impl IntoIterator<Item = ToolGroup>) -> Self {
        self.tool_groups = groups.into_iter().collect();
        self
    }

    pub fn with_tool_policy(mut self, policy: Arc<dyn ToolOverlayPolicy>) -> Self {
        self.tool_policy = policy;
        self
    }

    pub fn with_prompt_parts(mut self, parts: PromptParts) -> Self {
        self.prompt_parts = parts;
        self
    }

    pub fn with_prompt_assembler<F>(mut self, assembler: F) -> Self
    where
        F: Fn(&PromptContext<'_>) -> PromptParts + Send + Sync + 'static,
    {
        self.prompt_assembler = Some(Arc::new(assembler));
        self
    }

    pub fn with_context_files(mut self, policy: ContextFilePolicy) -> Self {
        self.context_files = policy;
        self
    }

    pub fn with_hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.add(hook);
        self
    }

    pub fn with_middlewares(mut self, middlewares: Vec<MiddlewareLayer>) -> Self {
        self.middlewares = middlewares;
        self
    }

    pub fn with_middleware(mut self, layer: MiddlewareLayer) -> Self {
        self.middlewares.push(layer);
        self
    }

    pub fn with_extra_middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.extra_middlewares.push(middleware);
        self
    }

    pub fn with_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.permission_overlay = Some(overlay);
        self
    }

    /// Appends a [`PermissionOverlay`] evaluated after
    /// [`Self::permission_overlay`] and previously added overlays. Once any
    /// overlay returns a denial, subsequent overlays are skipped.
    pub fn add_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.permission_overlays.push(overlay);
        self
    }

    /// Returns the composed permission overlay (host built-in first, then
    /// additive overlays in registration order).
    pub fn effective_permission_overlay(&self) -> Option<Arc<dyn PermissionOverlay>> {
        crate::permission::PermissionOverlayChain::from_host_and_extras(
            self.permission_overlay.as_ref(),
            &self.permission_overlays,
        )
    }

    pub fn with_permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permission_broker = Some(broker);
        self
    }

    pub fn with_protected_paths(
        mut self,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.protected_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Enable the opt-in fail-closed read-only shell classifier.
    pub fn with_readonly_shell_classifier(
        mut self,
        policy: loom_policy::ReadOnlyShellPolicy,
    ) -> Self {
        self.readonly_shell_classifier = Some(policy);
        self
    }

    /// Disable the read-only shell classifier.
    pub fn without_readonly_shell_classifier(mut self) -> Self {
        self.readonly_shell_classifier = None;
        self
    }

    /// Attach a persistent monotonic [`crate::permission_grants::GrantStore`].
    pub fn with_grant_store(
        mut self,
        store: Arc<dyn crate::permission_grants::GrantStore>,
    ) -> Self {
        self.grant_store = Some(store);
        self
    }

    /// Share an existing [`crate::permission_grants::SessionGrantCache`] with
    /// this session.
    pub fn with_session_grants(
        mut self,
        cache: crate::permission_grants::SessionGrantCache,
    ) -> Self {
        self.session_grants = Some(cache);
        self
    }

    pub fn with_provider_policy(mut self, policy: ProviderPolicy) -> Self {
        self.provider_policy = Some(policy);
        self
    }

    pub fn with_default_permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.default_permission_mode = Some(mode.into());
        self
    }

    /// Register host-specific custom permission mode names accepted alongside
    /// `PermissionMode::BUILTIN_MODES`.
    pub fn with_custom_permission_modes(mut self, modes: Vec<String>) -> Self {
        self.custom_permission_modes = modes;
        self
    }

    /// Supply host-owned metadata merged into [`loom_ext::abi::AbiExecutionScope::host`].
    pub fn with_scope_metadata_provider<F>(mut self, provider: F) -> Self
    where
        F: Fn() -> BTreeMap<String, serde_json::Value> + Send + Sync + 'static,
    {
        self.scope_metadata_provider = Some(Arc::new(provider));
        self
    }

    /// Supply host-owned UI descriptors merged with extension descriptors.
    pub fn with_host_ui_descriptors(mut self, provider: HostUiDescriptorsProvider) -> Self {
        self.host_ui_descriptors = Some(provider);
        self
    }

    /// Appends an additive host UI descriptor provider merged after
    /// [`Self::host_ui_descriptors`] and previously added providers.
    pub fn add_host_ui_descriptors(mut self, provider: HostUiDescriptorsProvider) -> Self {
        self.host_ui_descriptor_providers.push(provider);
        self
    }

    /// Collects and merges UI descriptors from [`Self::host_ui_descriptors`]
    /// followed by all additive providers in registration order.
    pub fn collect_host_ui_descriptors(
        &self,
    ) -> (
        Vec<loom_ui_contract::UiDescriptor>,
        Vec<loom_ui_contract::UiRenderDescriptor>,
    ) {
        let (mut descriptors, mut renders) = self
            .host_ui_descriptors
            .as_ref()
            .map(|provider| provider())
            .unwrap_or_default();
        for provider in &self.host_ui_descriptor_providers {
            let (extra_descriptors, extra_renders) = provider();
            descriptors.extend(extra_descriptors);
            renders.extend(extra_renders);
        }
        (descriptors, renders)
    }

    /// Advertise host-provided extension feature names as `feature:<name>` in
    /// host capabilities.
    pub fn with_extension_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extension_features = features.into_iter().map(Into::into).collect();
        self
    }

    /// Add one host-provided extension feature name.
    pub fn with_extension_feature(mut self, feature: impl Into<String>) -> Self {
        self.extension_features.push(feature.into());
        self
    }

    pub fn with_command_handler(
        mut self,
        name: impl Into<String>,
        handler: Arc<dyn CommandHandler>,
    ) -> Self {
        self.command_handlers.insert(name.into(), handler);
        self
    }

    /// Register one rich [`CommandSpec`] (stateful handler or frontend-only
    /// action descriptor).
    pub fn with_command_spec(mut self, spec: CommandSpec) -> Self {
        self.command_specs
            .insert(spec.descriptor.name.clone(), spec);
        self
    }

    /// Register multiple [`CommandSpec`] entries.
    pub fn with_command_specs(mut self, specs: impl IntoIterator<Item = CommandSpec>) -> Self {
        for spec in specs {
            self.command_specs
                .insert(spec.descriptor.name.clone(), spec);
        }
        self
    }

    /// Appends a [`CommandSpec`] only when no existing spec matches its name
    /// case-insensitively.
    pub fn add_command_spec(mut self, spec: CommandSpec) -> Self {
        let exists = self
            .command_specs
            .keys()
            .any(|key| key.eq_ignore_ascii_case(&spec.descriptor.name));
        if !exists {
            self.command_specs
                .insert(spec.descriptor.name.clone(), spec);
        }
        self
    }

    /// Appends multiple [`CommandSpec`] entries without overwriting existing
    /// specs.
    pub fn add_command_specs(mut self, specs: impl IntoIterator<Item = CommandSpec>) -> Self {
        for spec in specs {
            self = self.add_command_spec(spec);
        }
        self
    }

    /// Register a frontend-only UI action command descriptor.
    pub fn with_action_command(self, descriptor: CommandInfo) -> Self {
        self.with_command_spec(CommandSpec::action_only(descriptor))
    }

    /// Enable or disable automatic registration of the runtime's default `/mcp`
    /// command when MCP is configured.
    pub fn with_mcp_command(mut self, enabled: bool) -> Self {
        self.register_mcp_command = enabled;
        self
    }

    pub fn with_compaction_handler(mut self, handler: Arc<dyn CompactionHandler>) -> Self {
        self.compaction_handler = Some(handler);
        self
    }

    pub fn with_session_compaction(mut self, enabled: bool) -> Self {
        self.session_compaction = enabled;
        self
    }

    pub fn with_env_keys(mut self, keys: EnvKeys) -> Self {
        self.env_keys = Some(keys);
        self
    }

    pub fn with_background_input_hook(mut self, hook: Arc<dyn BackgroundInputHook>) -> Self {
        self.background_input_hook = Some(hook);
        self
    }

    pub fn with_model_config_validator(mut self, validator: Arc<dyn ModelConfigValidator>) -> Self {
        self.model_config_validator = Some(validator);
        self
    }

    pub fn with_extension_load_policy(mut self, policy: Arc<dyn ExtensionLoadPolicy>) -> Self {
        self.extension_load_policy = Some(policy);
        self
    }

    pub fn with_rebuild_hook(mut self, hook: Arc<dyn RebuildHook>) -> Self {
        self.rebuild_hooks.push(hook);
        self
    }

    pub fn with_rebuild_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RebuildHook>>,
    ) -> Self {
        self.rebuild_hooks.extend(hooks);
        self
    }

    pub fn with_shutdown_hook(mut self, hook: Arc<dyn ShutdownHook>) -> Self {
        self.shutdown_hook = Some(hook);
        self
    }

    pub fn with_shutdown_fn<F>(mut self, hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.shutdown_hook = Some(Arc::new(super::seams::ShutdownHookFn::new(hook)));
        self
    }

    /// Appends a synchronous shutdown hook executed in reverse registration
    /// order before [`Self::shutdown_hook`].
    pub fn add_shutdown_hook(mut self, hook: Arc<dyn ShutdownHook>) -> Self {
        self.shutdown_hooks.push(hook);
        self
    }

    /// Appends a closure as a synchronous shutdown hook.
    pub fn add_shutdown_fn<F>(mut self, hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.shutdown_hooks
            .push(Arc::new(super::seams::ShutdownHookFn::new(hook)));
        self
    }

    /// Appends an async shutdown hook executed in reverse registration order
    /// under [`Self::async_shutdown_timeout`] before sync shutdown hooks.
    pub fn add_async_shutdown_hook(mut self, hook: Arc<dyn AsyncShutdownHook>) -> Self {
        self.async_shutdown_hooks.push(hook);
        self
    }

    /// Overrides the per-hook timeout applied to [`Self::async_shutdown_hooks`].
    pub fn with_async_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.async_shutdown_timeout = timeout;
        self
    }

    /// Appends a wrapper applied in registration order around the base/host
    /// [`loom_app_server::ApprovalRecorder`].
    #[cfg(feature = "app-server")]
    pub fn add_approval_recorder_wrapper(mut self, wrapper: ApprovalRecorderWrapper) -> Self {
        self.approval_recorder_wrappers.push(wrapper);
        self
    }

    /// Appends an async [`SessionContributor`] attached during
    /// `RuntimeSession::new_async` / `resume_async`.
    pub fn add_session_contributor(mut self, contributor: Arc<dyn SessionContributor>) -> Self {
        self.session_contributors.push(contributor);
        self
    }

    /// Marks whether the session is attached to an interactive frontend.
    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    pub fn with_capability_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.capability_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_capability_tool(mut self, tool: impl Into<String>) -> Self {
        self.capability_tools.push(tool.into());
        self
    }

    pub fn with_package_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.package_dirs = dirs.into_iter().collect();
        self
    }

    pub fn with_package_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.package_dirs.push(dir.into());
        self
    }

    pub fn with_resource_filters(mut self, filters: ResourceFilterSet) -> Self {
        self.resource_filters = filters;
        self
    }

    pub fn with_resource_policy(mut self, policy: ResourcePolicyFn) -> Self {
        self.resource_policy = Some(policy);
        self
    }

    /// Override the byte cap used for skill metadata truncation diagnostics.
    /// `None` disables truncation; `Some(n)` caps rendered metadata at `n` bytes.
    pub fn with_skills_metadata_max_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.skills_metadata_max_bytes = Some(max_bytes);
        self
    }

    /// Configure skills runtime behavior (discovery, `SkillTool` registration,
    /// S0 `# Skills` prompt injection, body paging, and deduplication).
    pub fn with_skills_config(mut self, config: SkillsRuntimeConfig) -> Self {
        self.skills_config = config;
        self
    }

    /// Completely disable skills for this session.
    pub fn without_skills(mut self) -> Self {
        self.skills_config = SkillsRuntimeConfig::disabled();
        self
    }

    /// Replace the default S0 [`SkillIndexRenderer`] strategy.
    pub fn with_skill_index_renderer(mut self, renderer: Arc<dyn SkillIndexRenderer>) -> Self {
        self.skill_index_renderer = Some(renderer);
        self
    }

    /// Replace the default [`SkillBodyReader`] strategy used by `SkillTool`
    /// and `/skill:<name>` expansion.
    pub fn with_skill_body_reader(mut self, reader: Arc<dyn SkillBodyReader>) -> Self {
        self.skill_body_reader = Some(reader);
        self
    }

    /// Replace the default session [`SkillLoadCache`] strategy.
    pub fn with_skill_load_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.skill_load_cache = Some(cache);
        self
    }

    /// Shared rollout budget charged by summarizer calls.
    pub fn with_summarizer_budget(mut self, budget: Option<Arc<RolloutBudget>>) -> Self {
        self.summarizer_budget = budget;
        self
    }

    pub fn with_session_switch_hook(mut self, hook: Arc<dyn SessionSwitchHook>) -> Self {
        self.session_switch_hook = Some(hook);
        self
    }

    /// Replace the default [`crate::RuntimeRequestProjector`] with a custom
    /// [`RequestProjector`] (or [`loom_core::IdentityRequestProjector`] to
    /// disable runtime projection).
    pub fn with_request_projector(mut self, projector: Arc<dyn RequestProjector>) -> Self {
        self.request_projector = Some(projector);
        self
    }

    /// Register an observer for [`crate::ContextReport`] emissions from the
    /// default runtime projector.
    pub fn with_context_report_observer(
        mut self,
        observer: Arc<dyn ContextReportObserver>,
    ) -> Self {
        self.context_report_observer = Some(observer);
        self
    }

    /// Install or replace the fail-open [`loom_providers::ProviderResponseObserver`]
    /// attached to constructed HTTP providers.
    pub fn with_response_observer(
        mut self,
        observer: Arc<dyn loom_providers::ProviderResponseObserver>,
    ) -> Self {
        self.response_observer = Some(observer);
        self
    }

    /// Disable hook-level provider HTTP response observation.
    pub fn without_response_observer(mut self) -> Self {
        self.response_observer = None;
        self
    }

    /// Configure the [`S3BudgetConfig`] enforced on ephemeral S3 context items
    /// (`ModelRequest.ephemeral_tail`) before provider dispatch.
    pub fn with_s3_budget(mut self, config: S3BudgetConfig) -> Self {
        self.s3_budget = config;
        self
    }

    /// Disable runtime S3 budget enforcement on `ModelRequest.ephemeral_tail`.
    pub fn without_s3_budget(mut self) -> Self {
        self.s3_budget = S3BudgetConfig::disabled();
        self
    }

    /// Replace the [`ProvenanceFormatter`] applied to surviving S3 messages
    /// (`ModelRequest.ephemeral_tail`) after [`crate::S3BudgetGate`].
    pub fn with_provenance_formatter(mut self, formatter: Arc<dyn ProvenanceFormatter>) -> Self {
        self.provenance_formatter = Some(formatter);
        self
    }

    /// Disable provenance envelope formatting on `ModelRequest.ephemeral_tail`.
    pub fn without_provenance_formatter(mut self) -> Self {
        self.provenance_formatter = None;
        self
    }

    /// Configure the tiered error-aware failure-loop guard.
    pub fn with_loop_guard(mut self, config: FailureLoopConfig) -> Self {
        self.loop_guard = config;
        self
    }

    /// Disable the tiered error-aware failure-loop guard.
    pub fn without_loop_guard(mut self) -> Self {
        self.loop_guard = FailureLoopConfig::disabled();
        self
    }

    /// Configure the bounded S3 error evidence contributor.
    pub fn with_error_evidence(mut self, config: ErrorEvidenceConfig) -> Self {
        self.error_evidence = config;
        self
    }

    /// Disable the bounded S3 error evidence contributor.
    pub fn without_error_evidence(mut self) -> Self {
        self.error_evidence = ErrorEvidenceConfig::disabled();
        self
    }

    /// Configure opt-in built-in context recovery tools (`context_read` and
    /// deferred `context_search`).
    pub fn with_context_tools(mut self, config: ContextToolsConfig) -> Self {
        self.context_tools = config;
        self
    }

    /// Enable or disable the built-in `context_read` tool.
    pub fn with_context_read(mut self, enabled: bool) -> Self {
        self.context_tools.enable_context_read = enabled;
        self
    }

    /// Enable or disable the built-in deferred `context_search` tool.
    pub fn with_context_search(mut self, enabled: bool) -> Self {
        self.context_tools.enable_context_search = enabled;
        self
    }

    /// Attach a [`HandleAccessPolicy`] allowlist to the built-in `context_read`
    /// tool.
    pub fn with_handle_access_policy(mut self, policy: HandleAccessPolicy) -> Self {
        self.context_tools.handle_access_policy = Some(policy);
        self
    }

    /// Swap the [`ToolSearchIndex`] used by runtime-injected `tool_search`.
    pub fn with_tool_search_index(mut self, index: Arc<dyn ToolSearchIndex>) -> Self {
        self.tool_search_index = Some(index);
        self
    }

    /// Override batch microcompaction settings on the default runtime projector.
    pub fn with_microcompact_config(mut self, config: MicroCompactionConfig) -> Self {
        self.microcompact_config = Some(config);
        self
    }

    /// Override the idle cache TTL trigger on the default runtime projector
    /// (`None` disables the idle-TTL trigger).
    pub fn with_idle_cache_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.idle_cache_ttl = Some(ttl);
        self
    }

    /// Override the media hysteresis slack added above `max_context_images`
    /// before batch-evicting older images.
    pub fn with_media_hysteresis_slack(mut self, slack: usize) -> Self {
        self.media_hysteresis_slack = Some(slack);
        self
    }

    /// Inject a deterministic monotonic clock into the default runtime projector.
    pub fn with_projector_clock(mut self, clock: ClockFn) -> Self {
        self.projector_clock = Some(clock);
        self
    }

    /// Enable or disable Step-5 fail-closed hard `input_limit` enforcement at
    /// the pre-provider send boundary.
    pub fn with_hard_input_limit(mut self, enabled: bool) -> Self {
        self.hard_input_limit = enabled;
        self
    }

    /// Disable Step-5 fail-closed hard `input_limit` enforcement.
    pub fn without_hard_input_limit(mut self) -> Self {
        self.hard_input_limit = false;
        self
    }

    /// Configure the post-`model.request` middleware rewrite validation policy.
    pub fn with_model_rewrite_policy(mut self, policy: ModelRewritePolicy) -> Self {
        self.model_rewrite_policy = policy;
        self
    }

    /// Chain a custom host validator after the built-in runtime rewrite
    /// validator.
    pub fn with_model_rewrite_validator(
        mut self,
        validator: loom_core::ModelCallRewriteValidator,
    ) -> Self {
        self.model_rewrite_policy = ModelRewritePolicy::Extend(validator);
        self
    }

    /// Disable runtime rewrite validation (`loom-core` still unconditionally
    /// enforces frozen execution identity).
    pub fn without_model_rewrite_validator(mut self) -> Self {
        self.model_rewrite_policy = ModelRewritePolicy::Disabled;
        self
    }
}
