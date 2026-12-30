//! Generic host runtime session built on the foundation crates.
//!
//! A [`RuntimeSession`] owns a `loom-session` JSONL log, a `loom-core::Agent`,
//! and the host-supplied seams in [`RuntimeHooks`]. Hosts inject tools, prompt
//! assembly, permission overlays, compaction policy, providers, and optional
//! extension integration; the runtime owns turn persistence, streaming events,
//! model switching, branching, and session metadata without depending on the
//! reference coding agent or a script host.

pub mod activation;
pub mod build;
pub(crate) mod build_policy;
mod capture;
pub mod commands;
pub mod compaction;
mod context_controls;
mod context_window;
pub mod erasure;
pub mod extensions;
pub(crate) mod extensions_load;
pub mod hooks;
pub mod mutations;
pub mod ops;
pub mod recovery;
pub mod reload;
pub mod resources;
pub mod seams;
pub(crate) mod selection;
pub mod skills;
pub mod steer;
pub(crate) mod tool_control;
pub mod turn;
mod turn_helpers;
mod turn_reconcile;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::{
    Agent, CancellationToken, ErrorKind, HookRegistry, LoomError, Middleware, ModelProvider,
    PermissionBroker, PermissionMode, SystemPrompt, ThinkingConfig, Tool, ToolOrigin, Toolkit,
    Usage,
};
use loom_policy::PermissionRule;
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::{ResourceLoadRequest, ResourceSet, ResourceSnapshot, ResourceSnapshotHandle};
use loom_session::{
    BranchId, DEFAULT_BRANCH_ID, ModelUsageTotals, PromptSnapshotRecord, Session, SessionStore,
    WriterLease, latest_prompt_snapshot, latest_usage, usage_totals,
};

use crate::catalog::{ResolvedModel, resolved_thinking, try_build_catalog_with_base};
use crate::config::RuntimeConfig;
use crate::context::{
    CapabilityHealthSnapshot, ContextReport, ContextReportObserver, EpochSwitchReason,
    ErrorEvidenceStore, FailureLoopConfig, FailureLoopState, ProvenanceFormatter,
    RuntimeRequestProjector, S3BudgetConfig,
};
use crate::execution::{LeasedSessionStore, SharedWriterLease};
#[cfg(feature = "app-server")]
use crate::extension_ui::ExtensionUiSlot;
#[cfg(feature = "extensions")]
use crate::extensions::{ExtensionHostSpec, RuntimeExtensionController};
#[cfg(feature = "mcp")]
use crate::mcp::{McpManager, McpServerStatus};
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices};

use build::{collect_custom_permission_modes, is_allowed_permission_mode, session_scope};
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
pub use erasure::{SecurityErasureReport, SecurityErasureRequest};
pub use hooks::{
    BaseToolsProvider, CommandHandler, CommandHandlerFn, HostUiDescriptorsProvider,
    PromptAssembler, PromptContext, ProviderPolicy, RuntimeHooks, RuntimeHooks as SessionHooks,
    ScopeMetadataProvider, ToolBuildContext,
};
pub use recovery::{
    ContinuationPolicy, ReadSnapshot, RecoveryMode, ResumeReport, SuspensionResumePlan,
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
    pub(crate) resolved: ResolvedModel,
    pub(crate) provider: Arc<dyn ModelProvider>,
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
    pub(crate) user_input_slot: Arc<Mutex<Option<Arc<dyn loom_core::UserInputBroker>>>>,
    pub(crate) child_event_sink: Arc<Mutex<Option<ChildEventSink>>>,
    #[cfg(feature = "app-server")]
    pub(crate) child_event_serializer:
        Arc<Mutex<Option<Arc<dyn loom_app_server::ChildEventSerializer>>>>,
    pub(crate) last_trigger: Mutex<String>,
    pub(crate) package_subagents: Vec<loom_subagent::SubagentDefinition>,
    pub(crate) custom_permission_modes: Vec<String>,
    pub(crate) hook_config: RuntimeHooks,
    pub(crate) request_projector: Arc<RuntimeRequestProjector>,
    pub(crate) s3_budget: Arc<Mutex<S3BudgetConfig>>,
    pub(crate) provenance_formatter: Arc<Mutex<Option<Arc<dyn ProvenanceFormatter>>>>,
    pub(crate) loop_guard: Arc<Mutex<FailureLoopConfig>>,
    pub(crate) loop_guard_state: Arc<Mutex<FailureLoopState>>,
    pub(crate) error_evidence: ErrorEvidenceStore,
    pub(crate) capability_health: Arc<Mutex<CapabilityHealthSnapshot>>,
    pub(crate) compaction_thrash: Arc<Mutex<compaction::CompactionThrashState>>,
    pub(crate) prompt_capture: PromptCapture,
    pub(crate) steer_router: SteerRouter,
    pub(crate) model_switch_slot: loom_core::ModelSwitchSlot,
    pub(crate) active_cancel: Arc<Mutex<Option<CancellationToken>>>,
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
    pub(crate) shutdown_called: bool,
}

impl RuntimeSession {
    /// Create a new session in the store and build its agent.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        let services = SessionServices::new(paths, options);
        let (config, resolved, permission_mode, permission_rules, catalog) =
            prepare_construction(&config, resolved_model, &services, &hooks)?;
        let resource_request = ResourceLoadRequest::new(services.layout(), config.trust_project)
            .with_filters(&hooks.resource_filters)
            .with_load_skills(hooks.skills_config.enabled);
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
        let result = Self::assemble(
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store.clone(),
            lease,
            branch_id,
            services,
            session_id.clone(),
            provider,
            hooks,
            true,
        );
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
    #[allow(clippy::too_many_arguments)]
    pub fn resume(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: impl Into<String>,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        Self::open_existing(
            paths,
            config,
            resolved_model,
            session_id.into(),
            provider,
            options,
            hooks,
            false,
        )
        .map(|(session, _)| session)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble(
        workspace: PathBuf,
        mut config: RuntimeConfig,
        catalog: ModelCatalog,
        mut resolved: ResolvedModel,
        permission_mode: PermissionMode,
        permission_rules: Vec<PermissionRule>,
        resources: Arc<ResourceSet>,
        raw_store: Arc<dyn SessionStore>,
        initial_lease: Option<WriterLease>,
        branch_id: BranchId,
        services: SessionServices,
        session_id: String,
        provider: Option<Arc<dyn ModelProvider>>,
        hooks: RuntimeHooks,
        initial_entries: bool,
    ) -> Result<Self, LoomError> {
        let branch_id = if branch_id.trim().is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            branch_id
        };
        let writer_lease: SharedWriterLease = Arc::new(Mutex::new(initial_lease));
        let store: Arc<dyn SessionStore> = Arc::new(LeasedSessionStore::new(
            Arc::clone(&raw_store),
            Arc::clone(&writer_lease),
        ));
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        #[cfg(feature = "app-server")]
        let extension_ui_slot = crate::extension_ui::extension_ui_slot();
        let initial_trigger = if initial_entries { "user" } else { "resume" };
        let custom_permission_modes = collect_custom_permission_modes(&services, &hooks);
        let initial_scope = {
            let metadata = hooks
                .scope_metadata_provider
                .as_ref()
                .map(|provider| provider())
                .unwrap_or_default();
            session_scope(
                &session_id,
                &workspace,
                services.config_dir(),
                &resolved,
                &permission_mode,
                initial_trigger,
                metadata,
            )
        };
        let loaded = extensions::load_session_extensions(extensions::ExtensionLoadInputs {
            workspace: &workspace,
            config: &config,
            catalog: &catalog,
            services: &services,
            store: store.clone(),
            session_id: session_id.clone(),
            #[cfg(feature = "app-server")]
            extension_ui_slot: &extension_ui_slot,
            resources,
            scope: initial_scope.clone(),
            #[cfg(feature = "extensions")]
            start_reason: if initial_entries {
                loom_ext::abi::SessionStartReason::Initial
            } else {
                loom_ext::abi::SessionStartReason::Resume
            },
            hooks: &hooks,
        })?;
        let resources = loaded.resources;
        let package_subagents = loaded.subagents;
        #[cfg_attr(not(all(feature = "mcp", feature = "extensions")), allow(unused_mut))]
        let mut extension_errors = loaded.extension_errors;
        #[cfg(feature = "extensions")]
        let (extension_controller, composite_host, extension_spec, owns_extension_host) = (
            loaded.controller,
            loaded.composite_host,
            loaded.spec,
            loaded.owns_extension_host,
        );
        #[cfg(feature = "extensions")]
        let mut catalog = catalog;
        #[cfg(feature = "extensions")]
        if let Some(host) = &composite_host {
            let ext_models =
                crate::catalog::extension_catalog_models_from_contributions(&host.contributions());
            if !ext_models.is_empty() {
                catalog = crate::catalog::try_build_catalog_with_extensions(
                    &config,
                    services.base_model_catalog().clone(),
                    &ext_models,
                )?;
                crate::catalog::refresh_resolved_model_info(&config, &catalog, &mut resolved);
            }
            host.set_active_scope(initial_scope.clone());
        }
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut selection_hooks = hooks.hooks.clone();
        #[cfg(feature = "extensions")]
        if let Some(host) = &composite_host {
            for hook in host.contributions().hooks() {
                selection_hooks
                    .add_with_registration(Arc::clone(&hook.hook), hook.registration.clone());
            }
        }
        let api_key_store = services.api_key_store();
        let env = |key: &str| {
            if key.is_empty() {
                None
            } else {
                api_key_store.get(key)
            }
        };
        selection::apply_selection_hooks_sync(
            &selection_hooks,
            &catalog,
            &mut config,
            &mut resolved,
            Some(initial_trigger.to_string()),
            hooks.env_keys.as_ref().map(|keys| keys.base_url.as_str()),
            &env,
        )?;
        #[cfg_attr(not(feature = "extensions"), allow(unused_variables))]
        let selected_scope = {
            let metadata = hooks
                .scope_metadata_provider
                .as_ref()
                .map(|provider| provider())
                .unwrap_or_default();
            session_scope(
                &session_id,
                &workspace,
                services.config_dir(),
                &resolved,
                &permission_mode,
                initial_trigger,
                metadata,
            )
        };
        #[cfg(feature = "extensions")]
        if let Some(host) = &composite_host {
            host.set_active_scope(selected_scope);
        }
        if let Some(validator) = &hooks.model_config_validator {
            validator.validate(&config, &catalog, &resolved)?;
        }
        let _ = config.validated_context_budget(&resolved.info)?;
        let last_extension_fingerprint = hooks
            .extension_load_policy
            .as_ref()
            .and_then(|policy| policy.source_fingerprint());
        let provider_override = provider.clone();
        let provider = match provider {
            Some(provider) => provider,
            None => build::select_provider(
                &services,
                &config,
                &resolved,
                #[cfg(feature = "extensions")]
                composite_host.as_ref(),
                &hooks,
            )?,
        };
        #[cfg(feature = "mcp")]
        let mcp = Self::build_initial_mcp(
            &services,
            &workspace,
            &config,
            #[cfg(feature = "extensions")]
            composite_host.as_ref(),
            #[cfg(feature = "extensions")]
            extension_spec.as_ref(),
            &mut extension_errors,
        )?;
        let agent = Agent::builder(Arc::clone(&provider), resolved.model.clone()).build();
        let provenance_formatter = Arc::new(Mutex::new(hooks.provenance_formatter.clone()));
        let mut projector = RuntimeRequestProjector::new(
            Arc::clone(&store),
            Arc::clone(&session_id_shared),
            config.media.resolved_max_context_images(),
        )
        .with_media_hysteresis_slack(
            hooks
                .media_hysteresis_slack
                .unwrap_or_else(|| config.media.resolved_media_hysteresis_slack()),
        )
        .with_shared_provenance_formatter(Arc::clone(&provenance_formatter));
        if let Some(microcompact) = hooks.microcompact_config.clone() {
            projector = projector.with_microcompact_config(microcompact);
        }
        if let Some(ttl) = hooks.idle_cache_ttl {
            projector = projector.with_idle_cache_ttl(ttl);
        }
        if let Some(clock) = hooks.projector_clock.clone() {
            projector = projector.with_clock(clock);
        }
        let skill_load_cache: Arc<dyn loom_resources::SkillLoadCache> = hooks
            .skill_load_cache
            .clone()
            .unwrap_or_else(|| Arc::new(loom_resources::BoundedSkillLoadCache::new()));
        let skill_index_renderer: Arc<dyn loom_resources::SkillIndexRenderer> = hooks
            .skill_index_renderer
            .clone()
            .unwrap_or_else(|| Arc::new(loom_resources::DefaultSkillIndexRenderer));
        let initial_budget = hooks
            .skills_metadata_max_bytes
            .unwrap_or(resources.metadata_budget_bytes);
        let resource_snapshot =
            ResourceSnapshotHandle::new(Arc::new(ResourceSnapshot::from_resources(
                1,
                1,
                Arc::clone(&resources),
                skill_index_renderer.as_ref(),
                initial_budget,
                hooks.skills_config.enabled,
            )));
        let request_projector = Arc::new(projector);
        context_controls::seed_projector_cache(&request_projector, store.as_ref(), &session_id);
        request_projector.set_staged_commit(true);
        request_projector.set_hard_input_limit(hooks.hard_input_limit);
        if let Some(observer) = services.context_report_observer() {
            request_projector.add_observer(observer);
        }
        if let Some(observer) = &hooks.context_report_observer {
            request_projector.add_observer(Arc::clone(observer));
        }
        let skill_cache_observer = Arc::new(skills::SkillCacheInvalidationObserver::new(
            Arc::clone(&skill_load_cache),
        ));
        request_projector
            .add_observer(Arc::clone(&skill_cache_observer) as Arc<dyn ContextReportObserver>);
        let obs_context_observer_installed = services.observability_sink().is_some();
        if obs_context_observer_installed {
            request_projector.add_observer(Arc::new(
                crate::observability::ObservabilityContextObserver::new(
                    services.observability_sink_slot(),
                ),
            ));
        }
        let s3_budget = Arc::new(Mutex::new(hooks.s3_budget));
        let loop_guard = Arc::new(Mutex::new(hooks.loop_guard));
        let loop_guard_state = Arc::new(Mutex::new(FailureLoopState::new()));
        context_controls::wire_loop_guard_callbacks(&request_projector, &loop_guard_state);
        let error_evidence = ErrorEvidenceStore::new(hooks.error_evidence);
        let capability_health = Arc::new(Mutex::new(CapabilityHealthSnapshot::new()));
        let compaction_thrash = Arc::new(Mutex::new(compaction::CompactionThrashState::default()));
        let permission_broker = hooks.permission_broker.clone();
        let hook_config = hooks;
        let user_input_slot = services.user_input_slot().unwrap_or_default();
        #[cfg(feature = "tasks")]
        let task_registry = services.task_registry();
        let steer_router = SteerRouter::new(None);
        #[cfg(feature = "extensions")]
        if let Some(controller) = &extension_controller {
            steer_router.set_pending_flag(Some(controller.admitter.local_user_pending_flag()));
        }
        let live_state = extensions::LiveSessionState::new(
            &config,
            &catalog,
            &resolved,
            &permission_mode,
            &HookRegistry::new(),
        );
        let live_permissions = build_policy::LivePermissionHandle::new(
            build_policy::LivePermissionPolicyState::new(
                permission_mode.clone(),
                permission_rules.clone(),
                workspace.clone(),
                hook_config.protected_paths.clone(),
                hook_config.readonly_shell_classifier.clone(),
            ),
            hook_config.session_grants.clone().unwrap_or_default(),
            hook_config.permission_overlay.clone(),
            hook_config.grant_store.clone(),
        );
        let mut session = Self {
            workspace,
            config,
            catalog,
            resolved,
            provider,
            provider_override,
            services,
            raw_store,
            store,
            writer_lease,
            branch_id,
            session_id,
            resources,
            resource_snapshot,
            resources_dirty: Arc::new(AtomicBool::new(false)),
            reload_warning_diagnostics: Vec::new(),
            skill_load_cache,
            skill_cache_observer,
            skill_index_renderer,
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            agent,
            system_prompt: SystemPrompt::default(),
            tools: Vec::new(),
            tool_origins: HashMap::new(),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            compaction_middlewares: Arc::new(Mutex::new(Vec::new())),
            permission_mode,
            live_permissions,
            permission_broker,
            #[cfg(feature = "extensions")]
            extension_controller,
            #[cfg(feature = "extensions")]
            composite_host,
            #[cfg(feature = "extensions")]
            live_scoped_contributions: None,
            #[cfg(feature = "extensions")]
            extension_spec,
            #[cfg(feature = "extensions")]
            owns_extension_host,
            session_id_shared,
            live_state,
            #[cfg(all(feature = "extensions", feature = "tasks"))]
            task_observer_guard: None,
            #[cfg(feature = "app-server")]
            extension_ui_slot,
            user_input_slot,
            child_event_sink: Arc::new(Mutex::new(None)),
            #[cfg(feature = "app-server")]
            child_event_serializer: Arc::new(Mutex::new(None)),
            last_trigger: Mutex::new(initial_trigger.to_string()),
            package_subagents,
            custom_permission_modes,
            hook_config,
            request_projector,
            s3_budget,
            provenance_formatter,
            loop_guard,
            loop_guard_state,
            error_evidence,
            capability_health,
            compaction_thrash,
            prompt_capture: PromptCapture::new(),
            steer_router,
            model_switch_slot: loom_core::ModelSwitchSlot::new(),
            active_cancel: Arc::new(Mutex::new(None)),
            extension_errors,
            reported_resource_errors: HashSet::new(),
            activated_groups: Vec::new(),
            activated_tools: Vec::new(),
            #[cfg(feature = "mcp")]
            mcp,
            #[cfg(feature = "tasks")]
            task_registry,
            last_extension_fingerprint,
            last_hook_audit_seq: Arc::new(Mutex::new(0)),
            obs_context_observer_installed,
            commands_changed: false,
            last_command_list: Vec::new(),
            settled_wake_continuations: 0,
            shutdown_called: false,
        };
        if !initial_entries {
            let existing = session.store.load(&session.session_id)?;
            let (groups, tools) = activation::read_persisted_activation(&existing);
            session.activated_groups = groups;
            session.activated_tools = tools;
            session.restore_permission_mode_from_session(&existing);
            session.error_evidence.reload_from_session(&existing);
        }
        session.rebuild_agent()?;
        #[cfg(all(feature = "extensions", feature = "tasks"))]
        session.install_task_lifecycle_bridge();
        session.last_command_list = session.command_infos();
        if initial_entries {
            mutations::append_initial_entries(
                session.store.as_ref(),
                &session.session_id,
                &session.branch_id,
                &session.resolved,
            )?;
        }
        Ok(session)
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
        self.hook_config.permission_overlay.clone()
    }

    pub fn protected_paths(&self) -> &[String] {
        &self.hook_config.protected_paths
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
        if let Some(validator) = &self.hook_config.model_config_validator {
            validator.validate(&new_config, &self.catalog, &new_resolved)?;
        }
        let old_config = self.config.clone();
        let old_resolved = self.resolved.clone();
        self.config = new_config;
        self.resolved = new_resolved;
        if let Err(error) = self.rebuild_agent() {
            self.config = old_config;
            self.resolved = old_resolved;
            self.refresh_extension_scope();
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
        self.provenance_formatter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replace or disable the [`ProvenanceFormatter`] on subsequent model
    /// requests.
    pub fn set_provenance_formatter(&self, formatter: Option<Arc<dyn ProvenanceFormatter>>) {
        *self
            .provenance_formatter
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = formatter;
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
        if self.shutdown_called {
            return;
        }
        self.shutdown_called = true;
        self.skill_load_cache.clear();
        #[cfg(feature = "mcp")]
        if let Some(mcp) = &mut self.mcp {
            mcp.shutdown();
        }
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry {
            registry.shutdown_session(&self.session_id);
        }
        #[cfg(all(feature = "extensions", feature = "tasks"))]
        self.task_observer_guard.take();
        #[cfg(feature = "extensions")]
        {
            self.live_scoped_contributions = None;
            self.shutdown_extensions();
        }
        if let Some(hook) = &self.hook_config.background_input_hook {
            hook.shutdown();
        }
        if let Some(hook) = &self.hook_config.shutdown_hook {
            hook.shutdown();
        }
        self.release_writer_lease();
    }
}

impl Drop for RuntimeSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

type PreparedConstruction = (
    RuntimeConfig,
    ResolvedModel,
    PermissionMode,
    Vec<PermissionRule>,
    ModelCatalog,
);

pub(crate) fn prepare_construction(
    config: &RuntimeConfig,
    mut resolved: ResolvedModel,
    services: &SessionServices,
    hooks: &RuntimeHooks,
) -> Result<PreparedConstruction, LoomError> {
    let catalog = try_build_catalog_with_base(config, services.base_model_catalog().clone())?;
    resolved.params.thinking = resolved_thinking(config)?;
    let custom_modes = collect_custom_permission_modes(services, hooks);
    let default_mode = hooks
        .default_permission_mode
        .as_deref()
        .unwrap_or(PermissionMode::DEFAULT)
        .trim();
    if config.permission_mode.is_none() && !is_allowed_permission_mode(default_mode, &custom_modes)
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown permission mode: {default_mode}"),
        ));
    }
    let permission_mode =
        config.resolved_permission_mode_with_custom(default_mode, &custom_modes)?;
    let mut permission_rules = config.permission_rules()?;
    build_policy::merge_persisted_grant_rules(&mut permission_rules, hooks.grant_store.as_deref())?;
    let _ = config.validated_context_budget(&resolved.info)?;
    Ok((
        config.clone(),
        resolved,
        permission_mode,
        permission_rules,
        catalog,
    ))
}
