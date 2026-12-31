//! Generic host runtime session built on the foundation crates.
//!
//! A [`RuntimeSession`] owns a `loom-session` JSONL log, a `loom-core::Agent`,
//! and the host-supplied seams in [`RuntimeHooks`]. Hosts inject tools, prompt
//! assembly, permission overlays, compaction policy, providers, and optional
//! extension integration; the runtime owns turn persistence, streaming events,
//! model switching, branching, and session metadata without depending on the
//! reference coding agent or a script host.

pub mod activation;
mod assemble;
pub mod build;
pub(crate) mod build_policy;
mod capture;
pub mod commands;
pub mod compaction;
mod context_controls;
mod context_window;
pub mod contributors;
pub mod erasure;
pub mod extensions;
pub(crate) mod extensions_load;
pub mod hook_groups;
pub mod hooks;
pub mod mutations;
pub mod ops;
pub(crate) mod provider_ops;
pub mod recovery;
pub mod reload;
pub mod resources;
pub mod seams;
pub(crate) mod selection;
pub mod skills;
pub mod steer;
pub(crate) mod tool_control;
pub(crate) mod transition;
pub mod turn;
mod turn_finalize;
mod turn_helpers;
mod turn_reconcile;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::{
    Agent, CancellationToken, HookRegistry, LoomError, Middleware, ModelProvider, PermissionBroker,
    PermissionMode, SystemPrompt, ThinkingConfig, Tool, ToolOrigin, Toolkit, Usage,
};
use loom_policy::PermissionRule;
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::{ResourceLoadRequest, ResourceSet, ResourceSnapshotHandle};
use loom_session::{
    BranchId, DEFAULT_BRANCH_ID, ModelUsageTotals, PromptSnapshotRecord, Session, SessionStore,
    latest_prompt_snapshot, latest_usage, usage_totals,
};

use crate::catalog::{ResolvedModel, resolved_thinking};
use crate::config::RuntimeConfig;
use crate::context::{
    CapabilityHealthSnapshot, ContextReport, ContextReportObserver, EpochSwitchReason,
    ErrorEvidenceStore, FailureLoopConfig, FailureLoopState, ProvenanceFormatter,
    RuntimeRequestProjector, S3BudgetConfig,
};
use crate::execution::SharedWriterLease;
#[cfg(feature = "app-server")]
use crate::extension_ui::ExtensionUiSlot;
#[cfg(feature = "extensions")]
use crate::extensions::{ExtensionHostSpec, RuntimeExtensionController};
#[cfg(feature = "mcp")]
use crate::mcp::{McpManager, McpServerStatus};
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices, UserInputSlot};
use crate::slot::SharedSlot;

pub(crate) use assemble::{SessionAssembly, prepare_construction};
use build::is_allowed_permission_mode;
use capture::PromptCapture;

pub use activation::{TOOLKIT_ACTIVATION_KEY, TOOLKIT_METADATA_NAMESPACE};
pub use commands::{
    CommandContext, CommandExecution, CommandExecutionOutcome, CommandRegistry, CommandSpec,
    ResolvedCommandCatalog, RuntimeCommandHandler, StatelessCommandAdapter,
    is_reserved_skill_prefix,
};
pub use compaction::{
    CompactionThrashState, DEFAULT_COMPACTION_THRASH_THRESHOLD, RuntimeCompactionHandler,
    latest_relevant_usage, latest_relevant_usage_and_delta, should_compact_for_threshold,
};
#[cfg(feature = "app-server")]
pub use contributors::{ApprovalRecorderWrapper, apply_approval_recorder_wrappers};
pub use contributors::{
    AsyncShutdownHook, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT, SessionAttachContext,
    SessionContribution, SessionContributor, attach_session_contributors,
    attach_session_contributors_with_timeout, cleanup_contributions_reverse,
    merge_contributions_into_hooks,
};
pub use erasure::{SecurityErasureReport, SecurityErasureRequest};
pub use hook_groups::{
    ContextHooks, LifecycleHooks, PermissionHooks, PromptAndSkillsHooks, ToolHooks,
    UiAndCommandHooks,
};
pub use hooks::{
    BaseToolsProvider, CommandHandler, CommandHandlerFn, HostUiDescriptorsProvider,
    PromptAssembler, PromptContext, ProviderPolicy, RuntimeHooks, RuntimeHooks as SessionHooks,
    ScopeMetadataProvider, ToolBuildContext,
};
pub use recovery::{
    ContinuationPolicy, ReadSnapshot, RecoveryMode, ResumeLoadRequest, ResumeReport,
    SuspensionResumePlan,
};
pub use resources::ResourceReloadReport;
pub use seams::{
    BackgroundInputHook, ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, RebuildView,
    SessionSwitchHook, ShutdownHook, ShutdownHookFn,
};
pub use skills::{
    CacheClearingCompactionHandler, ResourceReloadPolicy, SkillsRuntimeConfig, build_skill_tool,
    build_skill_tool_from_handle,
};
pub use steer::{DeliveredSteer, SteerHandle, SteerOrigin, SteerRouter};

/// Point-in-time context usage for the active session path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub prompt_tokens: u64,
    pub context_window: u64,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub session_cache_read_tokens: Option<u64>,
    pub session_prompt_tokens: Option<u64>,
    pub prev_prompt_tokens: Option<u64>,
    pub missed_cache_tokens: Option<u64>,
    pub session_missed_cache_tokens: Option<u64>,
}

/// Model, permission, and context summary for a session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionStatus {
    pub session_id: String,
    pub model: String,
    pub provider: String,
    pub permission_mode: PermissionMode,
    pub context_usage: Option<ContextUsage>,
}

/// Sink receiving `(child_session_id, event)` pairs for child runs.
pub type ChildEventSink = Arc<dyn Fn(String, loom_core::AgentEvent) + Send + Sync>;

/// A live session: persisted JSONL log, model-visible projection, and agent.
pub struct RuntimeSession {
    pub(crate) workspace: PathBuf,
    pub(crate) config: RuntimeConfig,
    pub(crate) catalog: ModelCatalog,
    pub(crate) catalog_cache_state: loom_providers::CatalogCacheState,
    pub(crate) remote_catalog_models: Vec<ModelInfo>,
    pub(crate) resolved: ResolvedModel,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) provider_auth: Option<Arc<dyn loom_providers::AuthProvider>>,
    pub(crate) provider_override: Option<Arc<dyn ModelProvider>>,
    pub(crate) services: SessionServices,
    pub(crate) raw_store: Arc<dyn SessionStore>,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) writer_lease: SharedWriterLease,
    pub(crate) branch_id: BranchId,
    pub(crate) session_id: String,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) resource_snapshot: ResourceSnapshotHandle,
    pub(crate) resources_dirty: Arc<AtomicBool>,
    pub(crate) reload_warning_diagnostics: Vec<loom_resources::ResourceDiagnostic>,
    pub(crate) skill_load_cache: Arc<dyn loom_resources::SkillLoadCache>,
    pub(crate) skill_cache_observer: Arc<skills::SkillCacheInvalidationObserver>,
    pub(crate) skill_index_renderer: Arc<dyn loom_resources::SkillIndexRenderer>,
    pub(crate) toolkit: Toolkit,
    pub(crate) agent: Agent,
    pub(crate) system_prompt: SystemPrompt,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) tool_origins: HashMap<String, ToolOrigin>,
    pub(crate) hooks: HookRegistry,
    pub(crate) middlewares: Vec<Arc<dyn Middleware>>,
    pub(crate) compaction_middlewares: Arc<Mutex<Vec<std::sync::Weak<dyn Middleware>>>>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) live_permissions: build_policy::LivePermissionHandle,
    pub(crate) permission_broker: Option<Arc<dyn PermissionBroker>>,
    #[cfg(feature = "extensions")]
    pub(crate) extension_controller: Option<Arc<RuntimeExtensionController>>,
    #[cfg(feature = "extensions")]
    pub(crate) composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    #[cfg(feature = "extensions")]
    pub(crate) live_scoped_contributions: Option<loom_ext_host::ScopedContributions>,
    #[cfg(feature = "extensions")]
    pub(crate) extension_spec: Option<ExtensionHostSpec>,
    #[cfg(feature = "extensions")]
    pub(crate) owns_extension_host: bool,
    pub(crate) session_id_shared: Arc<Mutex<String>>,
    pub(crate) live_state: extensions::LiveSessionState,
    #[cfg(all(feature = "extensions", feature = "tasks"))]
    pub(crate) task_observer_guard: Option<loom_tasks::TaskObserverGuard>,
    #[cfg(feature = "app-server")]
    pub(crate) extension_ui_slot: ExtensionUiSlot,
    pub(crate) user_input_slot: UserInputSlot,
    pub(crate) child_event_sink: SharedSlot<ChildEventSink>,
    #[cfg(feature = "app-server")]
    pub(crate) child_event_serializer: SharedSlot<Arc<dyn loom_app_server::ChildEventSerializer>>,
    pub(crate) last_trigger: Mutex<String>,
    pub(crate) package_subagents: Vec<loom_subagent::SubagentDefinition>,
    pub(crate) custom_permission_modes: Vec<String>,
    pub(crate) hook_config: RuntimeHooks,
    pub(crate) request_projector: Arc<RuntimeRequestProjector>,
    pub(crate) s3_budget: Arc<Mutex<S3BudgetConfig>>,
    pub(crate) provenance_formatter: SharedSlot<Arc<dyn ProvenanceFormatter>>,
    pub(crate) loop_guard: Arc<Mutex<FailureLoopConfig>>,
    pub(crate) loop_guard_state: Arc<Mutex<FailureLoopState>>,
    pub(crate) error_evidence: ErrorEvidenceStore,
    pub(crate) capability_health: Arc<Mutex<CapabilityHealthSnapshot>>,
    pub(crate) compaction_thrash: Arc<Mutex<compaction::CompactionThrashState>>,
    pub(crate) prompt_capture: PromptCapture,
    pub(crate) steer_router: SteerRouter,
    pub(crate) model_switch_slot: loom_core::ModelSwitchSlot,
    pub(crate) active_cancel: SharedSlot<CancellationToken>,
    pub(crate) extension_errors: Vec<String>,
    pub(crate) reported_resource_errors: HashSet<String>,
    pub(crate) activated_groups: Vec<String>,
    pub(crate) activated_tools: Vec<String>,
    #[cfg(feature = "mcp")]
    pub(crate) mcp: Option<McpManager>,
    #[cfg(feature = "tasks")]
    pub(crate) task_registry: Option<Arc<loom_tasks::TaskRegistry>>,
    #[cfg_attr(not(feature = "extensions"), allow(dead_code))]
    pub(crate) last_extension_fingerprint: Option<u64>,
    pub(crate) last_hook_audit_seq: Arc<Mutex<u64>>,
    pub(crate) obs_context_observer_installed: bool,
    pub(crate) commands_changed: bool,
    pub(crate) last_command_list: Vec<loom_protocol::results::CommandInfo>,
    pub(crate) settled_wake_continuations: usize,
    pub(crate) parent_session_id: Option<String>,
    pub(crate) shutdown_guard: contributors::ShutdownGuard,
}

impl RuntimeSession {
    /// Create a new session in the store and build its agent.
    pub fn new(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        contributors::ensure_no_session_contributors(&hooks)?;
        let services = SessionServices::new(paths, options);
        let (config, resolved, permission_mode, permission_rules, catalog) =
            prepare_construction(&config, resolved_model, &services, &hooks)?;
        let resource_request = ResourceLoadRequest::new(services.layout(), config.trust_project)
            .with_filters(&hooks.prompt.resource_filters)
            .with_load_skills(hooks.prompt.skills_config.enabled);
        let resources = Arc::new(services.load_base_resources_request(&resource_request)?);
        let raw_store = services.session_store();
        let session = raw_store.create()?;
        let session_id = session.id;
        let branch_id = if session.branch_id.is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            session.branch_id
        };
        let lease = match recovery::acquire_session_lease(
            raw_store.as_ref(),
            &session_id,
            services.acquire_writer_lease(),
            false,
        ) {
            Ok(lease) => lease,
            Err(error) => {
                let _ = raw_store.delete(&session_id);
                return Err(error);
            }
        };
        let lease_for_cleanup = lease.clone();
        let workspace = services.workspace().to_path_buf();
        let result = Self::assemble(SessionAssembly {
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store: raw_store.clone(),
            initial_lease: lease,
            branch_id,
            services,
            session_id: session_id.clone(),
            provider,
            hooks,
            initial_entries: true,
        });
        match result {
            Ok(session) => Ok(session),
            Err(error) => {
                if let Some(lease) = lease_for_cleanup {
                    let _ = raw_store.release_writer(&lease);
                }
                let _ = raw_store.delete(&session_id);
                Err(error)
            }
        }
    }

    /// Resume an existing persisted session by id without writing initial
    /// entries or altering its transcript.
    pub fn resume(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: impl Into<String>,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        Self::open_existing(recovery::OpenExistingRequest {
            paths,
            config,
            resolved_model,
            session_id: session_id.into(),
            provider,
            options,
            hooks,
            takeover: false,
        })
        .map(|(session, _)| session)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Shared session id slot updated on session switches and resets, used by
    /// host brokers that persist entries for the current session.
    pub fn session_id_shared(&self) -> Arc<Mutex<String>> {
        Arc::clone(&self.session_id_shared)
    }

    /// Resolved model inputs (model id, provider name, params, info).
    pub fn resolved_model(&self) -> &ResolvedModel {
        &self.resolved
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    pub fn services(&self) -> &SessionServices {
        &self.services
    }

    pub fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store)
    }

    pub fn session_store(&self) -> Arc<dyn SessionStore> {
        self.store()
    }

    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        self.services.blob_store()
    }

    pub fn resources(&self) -> &ResourceSet {
        self.resources.as_ref()
    }

    /// Subagent definitions discovered from accepted packages and extensions.
    pub fn package_subagents(&self) -> &[loom_subagent::SubagentDefinition] {
        &self.package_subagents
    }

    /// Attached extension controller, when configured and enabled.
    #[cfg(feature = "extensions")]
    pub fn extension_controller(&self) -> Option<&Arc<RuntimeExtensionController>> {
        self.extension_controller.as_ref()
    }

    /// Attached composite extension host, when configured and enabled.
    #[cfg(feature = "extensions")]
    pub fn composite_host(&self) -> Option<&Arc<loom_ext_host::CompositeExtensionHost>> {
        self.composite_host.as_ref()
    }

    /// Attached detached background task registry, when configured.
    #[cfg(feature = "tasks")]
    pub fn task_registry(&self) -> Option<&Arc<loom_tasks::TaskRegistry>> {
        self.task_registry.as_ref()
    }

    /// Whether `mode` is a builtin permission mode or registered by the host.
    pub fn is_valid_permission_mode(&self, mode: &str) -> bool {
        is_allowed_permission_mode(mode, &self.custom_permission_modes)
    }

    /// Turn-boundary model switch slot wired into the underlying agent loop.
    pub fn model_switch_slot(&self) -> loom_core::ModelSwitchSlot {
        self.model_switch_slot.clone()
    }

    pub fn model_catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    pub fn model_infos(&self) -> Vec<ModelInfo> {
        self.catalog.iter().cloned().collect()
    }

    pub fn model_info_for(&self, model: &str) -> Option<&ModelInfo> {
        self.model_info_for_provider(model, None)
    }

    pub fn model_info_for_provider(
        &self,
        model: &str,
        explicit_provider: Option<&str>,
    ) -> Option<&ModelInfo> {
        let provider = Some(self.resolved.provider.as_str());
        crate::catalog::resolve_catalog_model_info_with_provider(
            &self.config,
            &self.catalog,
            provider,
            model,
            explicit_provider,
        )
    }

    pub fn model(&self) -> &str {
        &self.resolved.model
    }

    pub fn provider_name(&self) -> &str {
        &self.resolved.provider
    }

    pub fn model_info(&self) -> &ModelInfo {
        &self.resolved.info
    }

    /// Alias matching the reference session surface.
    pub fn info(&self) -> &ModelInfo {
        self.model_info()
    }

    pub fn provider(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.provider)
    }

    pub fn permission_mode(&self) -> &PermissionMode {
        &self.permission_mode
    }

    /// Snapshot of the live rule list (config + grants + session updates).
    pub fn permission_rules(&self) -> Vec<PermissionRule> {
        self.live_permissions.snapshot_state().rules
    }

    pub fn permission_broker(&self) -> Option<Arc<dyn PermissionBroker>> {
        self.permission_broker.clone()
    }

    pub fn permission_overlay(&self) -> Option<Arc<dyn crate::permission::PermissionOverlay>> {
        self.hook_config.effective_permission_overlay()
    }

    pub fn protected_paths(&self) -> &[String] {
        &self.hook_config.permissions.protected_paths
    }

    pub fn thinking_level(&self) -> Option<&str> {
        self.config.thinking.as_deref()
    }

    /// Effective thinking configuration sent on model requests.
    pub fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.resolved.params.thinking.as_ref()
    }

    pub fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let trimmed = level.trim();
        ThinkingConfig::from_level(trimmed)?;
        let mut new_config = self.config.clone();
        let mut new_resolved = self.resolved.clone();
        new_config.thinking = Some(trimmed.to_string());
        new_resolved.params.thinking = resolved_thinking(&new_config)?;
        if let Some(validator) = &self.hook_config.lifecycle.model_config_validator {
            validator.validate(&new_config, &self.catalog, &new_resolved)?;
        }
        let old_config = self.config.clone();
        let old_resolved = self.resolved.clone();
        self.config = new_config;
        self.resolved = new_resolved;
        if let Err(error) = self.rebuild_agent() {
            self.config = old_config;
            self.resolved = old_resolved;
            return Err(error);
        }
        Ok(())
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn tool_origins(&self) -> &HashMap<String, ToolOrigin> {
        &self.tool_origins
    }

    pub fn toolkit(&self) -> &Toolkit {
        &self.toolkit
    }

    pub fn agent(&self) -> Agent {
        self.agent.clone()
    }

    pub fn system_prompt(&self) -> &SystemPrompt {
        &self.system_prompt
    }

    pub fn hooks(&self) -> &HookRegistry {
        &self.hooks
    }

    pub fn middlewares(&self) -> &[Arc<dyn Middleware>] {
        &self.middlewares
    }

    pub fn active_tool_definitions(&self) -> Vec<loom_core::ToolDefinition> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller
                .tool_registry
                .apply_to_toolkit(&self.session_id, &self.toolkit)
                .active_definitions();
        }
        self.toolkit.active_definitions()
    }

    pub fn load_session(&self) -> Result<Session, LoomError> {
        self.store.load(&self.session_id)
    }

    pub fn project(&self) -> Result<Vec<loom_core::Message>, LoomError> {
        self.load_session()?.project()
    }

    pub fn latest_usage(&self) -> Result<Option<Usage>, LoomError> {
        let session = self.load_session()?;
        latest_usage(&session)
    }

    pub fn usage_totals(&self) -> Result<Vec<ModelUsageTotals>, LoomError> {
        let session = self.load_session()?;
        usage_totals(&session)
    }

    pub fn latest_prompt_snapshot(&self) -> Result<Option<PromptSnapshotRecord>, LoomError> {
        let session = self.load_session()?;
        latest_prompt_snapshot(&session)
    }

    /// Most recent [`ContextReport`] emitted by the runtime request projector,
    /// or `None` if no request has been projected yet (or a custom projector
    /// replaced the runtime projector).
    pub fn last_context_report(&self) -> Option<ContextReport> {
        self.request_projector.last_report()
    }

    /// Current context epoch tracked by the runtime request projector.
    pub fn context_epoch(&self) -> u64 {
        self.request_projector.context_epoch()
    }

    /// Runtime request projector backing this session's epoch ledger and
    /// pressure anchor tracking.
    pub fn request_projector(&self) -> &Arc<RuntimeRequestProjector> {
        &self.request_projector
    }

    /// Explicitly start a new context epoch on the runtime request projector.
    pub fn reset_context_epoch(&self, reason: EpochSwitchReason) {
        self.request_projector.reset_epoch(reason);
    }

    /// Replace the [`ContextReportObserver`] attached to the runtime request
    /// projector atomically while preserving the stateful skill-cache and
    /// observability observers.
    pub fn set_context_report_observer(&self, observer: Option<Arc<dyn ContextReportObserver>>) {
        let mut observers: Vec<Arc<dyn ContextReportObserver>> = Vec::with_capacity(3);
        if let Some(observer) = observer {
            observers.push(observer);
        }
        observers.push(Arc::clone(&self.skill_cache_observer) as Arc<dyn ContextReportObserver>);
        if self.obs_context_observer_installed {
            observers.push(Arc::new(
                crate::observability::ObservabilityContextObserver::new(
                    self.services.observability_sink_slot(),
                ),
            ));
        }
        self.request_projector.set_observers(observers);
    }

    /// Current [`S3BudgetConfig`] applied to ephemeral S3 items before
    /// provider dispatch.
    pub fn s3_budget(&self) -> S3BudgetConfig {
        *self.s3_budget.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Update the [`S3BudgetConfig`] enforced on subsequent model requests
    /// (pass [`S3BudgetConfig::disabled`] to disable S3 budgeting).
    pub fn set_s3_budget(&self, config: S3BudgetConfig) {
        *self.s3_budget.lock().unwrap_or_else(|e| e.into_inner()) = config;
    }

    /// Enable or disable Step-5 fail-closed hard `input_limit` enforcement at
    /// the pre-provider send boundary.
    pub fn set_hard_input_limit(&self, enabled: bool) {
        self.request_projector.set_hard_input_limit(enabled);
    }

    /// Current [`ProvenanceFormatter`] applied to surviving S3 items before
    /// provider dispatch, or `None` when disabled.
    pub fn provenance_formatter(&self) -> Option<Arc<dyn ProvenanceFormatter>> {
        self.provenance_formatter.get()
    }

    /// Replace or disable the [`ProvenanceFormatter`] on subsequent model
    /// requests.
    pub fn set_provenance_formatter(&self, formatter: Option<Arc<dyn ProvenanceFormatter>>) {
        self.provenance_formatter.set(formatter);
    }

    pub fn context_usage(&self) -> Result<Option<ContextUsage>, LoomError> {
        let session = self.load_session()?;
        context_controls::build_context_usage(&session, self.effective_context_window())
    }

    /// Last non-empty model identifier reported by the provider after the most
    /// recent model switch on the active session path, if any.
    pub fn latest_response_model(&self) -> Result<Option<String>, LoomError> {
        let session = self.load_session()?;
        loom_session::latest_usage_model(&session)
    }

    pub fn status(&self) -> Result<SessionStatus, LoomError> {
        Ok(SessionStatus {
            session_id: self.session_id.clone(),
            model: self.resolved.model.clone(),
            provider: self.resolved.provider.clone(),
            permission_mode: self.permission_mode.clone(),
            context_usage: self.context_usage()?,
        })
    }

    /// Configured MCP manager, or `None` when the host supplied no MCP config.
    #[cfg(feature = "mcp")]
    pub fn mcp_manager(&self) -> Option<&McpManager> {
        self.mcp.as_ref()
    }

    /// Current MCP server statuses; empty when MCP is not configured.
    #[cfg(feature = "mcp")]
    pub fn mcp_statuses(&self) -> Vec<McpServerStatus> {
        self.mcp
            .as_ref()
            .map(McpManager::statuses)
            .unwrap_or_default()
    }

    /// Cancel in-flight MCP work, close MCP connections, and run host shutdown
    /// hooks. Idempotent and called automatically when the session is dropped.
    pub fn shutdown(&mut self) {
        self.finish_shutdown_sync();
    }
}

impl Drop for RuntimeSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}
