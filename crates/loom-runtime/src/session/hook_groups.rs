//! Composable sub-struct groups backing [`RuntimeHooks`](super::RuntimeHooks).
//!
//! Each domain concern owns its fields in one place with no single-vs-Vec
//! duplication and no cross-struct overlap with [`SessionOptions`](crate::SessionOptions).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use loom_compaction::CompactionHandler;
use loom_core::{PermissionBroker, PermissionMode, RequestProjector, Tool, ToolGroup};
use loom_resources::{ResourceFilterSet, SkillBodyReader, SkillIndexRenderer, SkillLoadCache};
use loom_session::MicroCompactionConfig;
use loom_subagent::RolloutBudget;

use crate::catalog::EnvKeys;
use crate::context::{
    ClockFn, DefaultProvenanceFormatter, ErrorEvidenceConfig, FailureLoopConfig,
    ProvenanceFormatter, S3BudgetConfig,
};
use crate::context_files::ContextFilePolicy;
use crate::extensions::ResourcePolicyFn;
use crate::model_rewrite::ModelRewritePolicy;
use crate::permission::PermissionOverlay;
use crate::prompt::PromptParts;
use crate::tools::{ContextToolsConfig, ToolOverlayPolicy, ToolSearchIndex};

use super::commands::CommandSpec;
#[cfg(feature = "app-server")]
use super::contributors::ApprovalRecorderWrapper;
use super::contributors::{
    AsyncShutdownHook, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT, SessionContributor,
};
use super::hooks::{
    BaseToolsProvider, HostUiDescriptorsProvider, PromptAssembler, ProviderPolicy,
    ScopeMetadataProvider,
};
use super::seams::{
    BackgroundInputHook, ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, SessionSwitchHook,
    ShutdownHook,
};
use super::skills::SkillsRuntimeConfig;

/// Tool registration, policy, search index, and built-in context recovery tools.
#[derive(Clone)]
pub struct ToolHooks {
    pub base_tools: Vec<Arc<dyn Tool>>,
    /// Host callback producing base tools from the current merged session
    /// resources, evaluated on every agent rebuild.
    pub base_tools_provider: Option<BaseToolsProvider>,
    pub groups: Vec<ToolGroup>,
    pub policy: Arc<dyn ToolOverlayPolicy>,
    /// Optional custom [`ToolSearchIndex`] injected into runtime `tool_search`.
    pub search_index: Option<Arc<dyn ToolSearchIndex>>,
    /// Opt-in configuration for built-in context recovery tools (`context_read`
    /// and deferred `context_search`). Disabled by default in `loom-runtime`.
    pub context_tools: ContextToolsConfig,
    /// Extra capability tool names advertised to extension packages in
    /// addition to host base tools.
    pub capability_tools: Vec<String>,
}

impl Default for ToolHooks {
    fn default() -> Self {
        Self {
            base_tools: Vec::new(),
            base_tools_provider: None,
            groups: Vec::new(),
            policy: Arc::new(crate::tools::AllowAllToolPolicy),
            search_index: None,
            context_tools: ContextToolsConfig::disabled(),
            capability_tools: Vec::new(),
        }
    }
}

/// Prompt assembly, context files, resource filtering, and skills hooks.
#[derive(Clone)]
pub struct PromptAndSkillsHooks {
    pub prompt_parts: PromptParts,
    pub prompt_assembler: Option<PromptAssembler>,
    pub context_files: ContextFilePolicy,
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
    /// Optional custom S0 skill metadata index renderer.
    pub skill_index_renderer: Option<Arc<dyn SkillIndexRenderer>>,
    /// Optional custom skill body reader.
    pub skill_body_reader: Option<Arc<dyn SkillBodyReader>>,
    /// Optional custom or shared session skill load deduplication cache.
    pub skill_load_cache: Option<Arc<dyn SkillLoadCache>>,
}

impl Default for PromptAndSkillsHooks {
    fn default() -> Self {
        Self {
            prompt_parts: PromptParts::new(),
            prompt_assembler: None,
            context_files: ContextFilePolicy::default(),
            resource_filters: ResourceFilterSet::default(),
            resource_policy: None,
            skills_metadata_max_bytes: None,
            skills_config: SkillsRuntimeConfig::enabled(),
            skill_index_renderer: None,
            skill_body_reader: None,
            skill_load_cache: None,
        }
    }
}

/// Permission overlays, broker, protected paths, and session grant cache.
///
/// Persistent `grant_store` and `custom_permission_modes` live exclusively on
/// [`SessionOptions`](crate::SessionOptions).
#[derive(Clone)]
pub struct PermissionHooks {
    /// Ordered permission overlays; evaluated sequentially and any denial
    /// short-circuits subsequent overlays.
    pub overlays: Vec<Arc<dyn PermissionOverlay>>,
    pub broker: Option<Arc<dyn PermissionBroker>>,
    /// Host-supplied protected authority-bearing path glob patterns passed to
    /// [`loom_policy::PolicyEngine::with_protected_paths`].
    pub protected_paths: Vec<String>,
    /// Opt-in fail-closed read-only shell classifier (disabled by default).
    pub readonly_shell_classifier: Option<loom_policy::ReadOnlyShellPolicy>,
    /// Optional shared [`crate::permission_grants::SessionGrantCache`] (for
    /// sharing live session grants with subagents or secondary hosts).
    pub session_grants: Option<crate::permission_grants::SessionGrantCache>,
    pub default_mode: Option<String>,
}

impl Default for PermissionHooks {
    fn default() -> Self {
        Self {
            overlays: Vec::new(),
            broker: None,
            protected_paths: Vec::new(),
            readonly_shell_classifier: None,
            session_grants: None,
            default_mode: Some(PermissionMode::DEFAULT.to_string()),
        }
    }
}

/// Compaction, request projection, S3 budget, provenance, loop guard, and error evidence.
///
/// `context_report_observer` lives exclusively on
/// [`SessionOptions`](crate::SessionOptions).
#[derive(Clone)]
pub struct ContextHooks {
    /// Explicit compaction handler; wins over generic session compaction.
    pub compaction_handler: Option<Arc<dyn CompactionHandler>>,
    /// Install the generic session-backed compaction middleware using
    /// `ProviderSummarizer` and the configured compaction thresholds.
    pub session_compaction: bool,
    /// Host rollout budget charged by compaction and branch-summary calls.
    pub summarizer_budget: Option<Arc<RolloutBudget>>,
    /// Custom [`RequestProjector`] overriding the default runtime projector.
    pub request_projector: Option<Arc<dyn RequestProjector>>,
    /// Ephemeral S3 tail budget policy applied before provider requests.
    pub s3_budget: S3BudgetConfig,
    /// Optional provenance envelope formatter applied to surviving S3 messages.
    pub provenance_formatter: Option<Arc<dyn ProvenanceFormatter>>,
    /// Tiered error-aware failure-loop guard configuration.
    pub loop_guard: FailureLoopConfig,
    /// Bounded, provenance-split S3 error evidence contributor configuration.
    pub error_evidence: ErrorEvidenceConfig,
    /// Optional batch microcompaction configuration for the default projector.
    pub microcompact_config: Option<MicroCompactionConfig>,
    /// Optional override for the default projector's idle cache TTL trigger.
    pub idle_cache_ttl: Option<Option<Duration>>,
    /// Optional override for the default projector's media hysteresis slack.
    pub media_hysteresis_slack: Option<usize>,
    /// Optional deterministic monotonic clock injected into the default projector.
    pub projector_clock: Option<ClockFn>,
    /// Enforce Step-5 fail-closed hard `input_limit` checks before dispatch.
    pub hard_input_limit: bool,
}

impl Default for ContextHooks {
    fn default() -> Self {
        Self {
            compaction_handler: None,
            session_compaction: false,
            summarizer_budget: None,
            request_projector: None,
            s3_budget: S3BudgetConfig::default(),
            provenance_formatter: Some(Arc::new(DefaultProvenanceFormatter)),
            loop_guard: FailureLoopConfig::default(),
            error_evidence: ErrorEvidenceConfig::default(),
            microcompact_config: None,
            idle_cache_ttl: None,
            media_hysteresis_slack: None,
            projector_clock: None,
            hard_input_limit: true,
        }
    }
}

/// Provider policy, validation, extension loading, rebuild, shutdown, and contributors.
///
/// `response_observer` and `extension_features` live exclusively on
/// [`SessionOptions`](crate::SessionOptions).
#[derive(Clone)]
pub struct LifecycleHooks {
    /// Host policy checked before building a config-configured provider.
    pub provider_policy: Option<ProviderPolicy>,
    /// Host env key names used for provider/model resolution on switches.
    pub env_keys: Option<EnvKeys>,
    /// Host coordination seam for background wake inputs and steered messages.
    pub background_input_hook: Option<Arc<dyn BackgroundInputHook>>,
    /// Host validation of candidate model/config state before commit.
    pub model_config_validator: Option<Arc<dyn ModelConfigValidator>>,
    /// Post-`model.request` middleware rewrite validation policy (C3).
    pub model_rewrite_policy: ModelRewritePolicy,
    /// Host policy for extension package roots, preview validation, and
    /// post-reload provider selection.
    pub extension_load_policy: Option<Arc<dyn ExtensionLoadPolicy>>,
    /// Extra host package directories scanned during extension loading/reload.
    pub package_dirs: Vec<PathBuf>,
    /// Host callbacks around runtime agent rebuilds.
    pub rebuild_hooks: Vec<Arc<dyn RebuildHook>>,
    /// Synchronous shutdown hooks executed in reverse registration order
    /// (last-added runs first; host built-in hook should be placed first via
    /// [`RuntimeHooks::with_shutdown_hook`](super::RuntimeHooks::with_shutdown_hook)).
    pub shutdown_hooks: Vec<Arc<dyn ShutdownHook>>,
    /// Async shutdown hooks executed in reverse registration order under
    /// [`Self::async_shutdown_timeout`] before sync shutdown hooks.
    pub async_shutdown_hooks: Vec<Arc<dyn AsyncShutdownHook>>,
    /// Per-hook timeout applied to [`Self::async_shutdown_hooks`].
    pub async_shutdown_timeout: Duration,
    /// Wrappers applied in registration order around the base/host
    /// [`loom_app_server::ApprovalRecorder`].
    #[cfg(feature = "app-server")]
    pub approval_recorder_wrappers: Vec<ApprovalRecorderWrapper>,
    /// Async session contributors attached before session construction returns.
    pub session_contributors: Vec<Arc<dyn SessionContributor>>,
    /// Host callback when the runtime switches or resets the session log id.
    pub session_switch_hook: Option<Arc<dyn SessionSwitchHook>>,
    /// Whether this session is attached to an interactive frontend.
    pub interactive: bool,
}

impl Default for LifecycleHooks {
    fn default() -> Self {
        Self {
            provider_policy: None,
            env_keys: None,
            background_input_hook: None,
            model_config_validator: None,
            model_rewrite_policy: ModelRewritePolicy::RuntimeDefault,
            extension_load_policy: None,
            package_dirs: Vec::new(),
            rebuild_hooks: Vec::new(),
            shutdown_hooks: Vec::new(),
            async_shutdown_hooks: Vec::new(),
            async_shutdown_timeout: DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT,
            #[cfg(feature = "app-server")]
            approval_recorder_wrappers: Vec::new(),
            session_contributors: Vec::new(),
            session_switch_hook: None,
            interactive: false,
        }
    }
}

/// Host scope metadata, UI descriptor providers, and command registrations.
#[derive(Clone)]
pub struct UiAndCommandHooks {
    /// Optional callback supplying host-owned metadata merged into
    /// [`loom_ext::abi::AbiExecutionScope::host`].
    pub scope_metadata_provider: Option<ScopeMetadataProvider>,
    /// Ordered host UI descriptor providers merged with extension-owned UI
    /// descriptors for `ui_descriptor_state`.
    pub host_ui_descriptors: Vec<HostUiDescriptorsProvider>,
    /// Command registrations (`RuntimeCommandHandler`, `StatelessCommandAdapter`,
    /// or `ActionOnly`) resolved through [`crate::CommandRegistry`].
    pub command_specs: BTreeMap<String, CommandSpec>,
    /// Whether the runtime automatically registers the built-in `/mcp` command
    /// when MCP is configured.
    pub register_mcp_command: bool,
}

impl Default for UiAndCommandHooks {
    fn default() -> Self {
        Self {
            scope_metadata_provider: None,
            host_ui_descriptors: Vec::new(),
            command_specs: BTreeMap::new(),
            register_mcp_command: true,
        }
    }
}
