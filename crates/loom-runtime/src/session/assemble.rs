//! [`RuntimeSession`] construction preparation and assembly.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use loom_core::{
    Agent, ErrorKind, HookRegistry, LoomError, ModelProvider, PermissionMode, SystemPrompt, Toolkit,
};
use loom_policy::PermissionRule;
use loom_providers::ModelCatalog;
use loom_resources::{ResourceSet, ResourceSnapshot, ResourceSnapshotHandle};
use loom_session::{BranchId, DEFAULT_BRANCH_ID, SessionStore, WriterLease};

use crate::catalog::{ResolvedModel, resolved_thinking, try_build_catalog_with_base};
use crate::config::RuntimeConfig;
use crate::context::{
    CapabilityHealthSnapshot, ContextReportObserver, ErrorEvidenceStore, FailureLoopState,
    RuntimeRequestProjector,
};
use crate::execution::{LeasedSessionStore, SharedWriterLease};
use crate::services::SessionServices;
use crate::slot::SharedSlot;

use super::build::{is_allowed_permission_mode, session_scope};
use super::capture::PromptCapture;
use super::{
    RuntimeHooks, RuntimeSession, SteerRouter, activation, build_policy, compaction,
    context_controls, contributors, extensions, mutations, provider_ops, selection, skills,
};

/// Inputs required to assemble a live [`RuntimeSession`] after construction
/// preparation, lease acquisition, and resource loading complete.
pub(crate) struct SessionAssembly {
    pub(crate) workspace: PathBuf,
    pub(crate) config: RuntimeConfig,
    pub(crate) catalog: ModelCatalog,
    pub(crate) resolved: ResolvedModel,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) permission_rules: Vec<PermissionRule>,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) raw_store: Arc<dyn SessionStore>,
    pub(crate) initial_lease: Option<WriterLease>,
    pub(crate) branch_id: BranchId,
    pub(crate) services: SessionServices,
    pub(crate) session_id: String,
    pub(crate) provider: Option<Arc<dyn ModelProvider>>,
    pub(crate) hooks: RuntimeHooks,
    pub(crate) initial_entries: bool,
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
    let custom_modes = services.custom_permission_modes();
    let default_mode = hooks
        .permissions
        .default_mode
        .as_deref()
        .unwrap_or(PermissionMode::DEFAULT)
        .trim();
    if config.permission_mode.is_none() && !is_allowed_permission_mode(default_mode, custom_modes) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown permission mode: {default_mode}"),
        ));
    }
    let permission_mode =
        config.resolved_permission_mode_with_custom(default_mode, custom_modes)?;
    let mut permission_rules = config.permission_rules()?;
    build_policy::merge_persisted_grant_rules(
        &mut permission_rules,
        services.grant_store().as_deref(),
    )?;
    let _ = config.validated_context_budget(&resolved.info)?;
    Ok((
        config.clone(),
        resolved,
        permission_mode,
        permission_rules,
        catalog,
    ))
}

impl RuntimeSession {
    pub(crate) fn assemble(assembly: SessionAssembly) -> Result<Self, LoomError> {
        let SessionAssembly {
            workspace,
            mut config,
            catalog,
            mut resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store,
            initial_lease,
            branch_id,
            services,
            session_id,
            provider,
            hooks,
            initial_entries,
        } = assembly;
        let branch_id = if branch_id.trim().is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            branch_id
        };
        let writer_lease: SharedWriterLease = match initial_lease {
            Some(lease) => SharedSlot::new(lease),
            None => SharedSlot::empty(),
        };
        let store: Arc<dyn SessionStore> = Arc::new(LeasedSessionStore::new(
            Arc::clone(&raw_store),
            writer_lease.clone(),
        ));
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        #[cfg(feature = "app-server")]
        let extension_ui_slot = crate::extension_ui::extension_ui_slot();
        let initial_trigger = if initial_entries { "user" } else { "resume" };
        let custom_permission_modes = services.custom_permission_modes().to_vec();
        let initial_scope = {
            let metadata = hooks
                .ui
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
                crate::catalog::extension_catalog_models_from_metadata(&host.metadata());
            if !ext_models.is_empty() {
                catalog = crate::catalog::try_build_catalog_with_extensions(
                    &config,
                    services.base_model_catalog().clone(),
                    &ext_models,
                )?;
                crate::catalog::refresh_resolved_model_info(&config, &catalog, &mut resolved);
            }
        }
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut selection_hooks = hooks.hooks.clone();
        #[cfg(feature = "extensions")]
        let _selection_scoped = composite_host
            .as_ref()
            .map(|host| host.scoped_contributions_guarded(initial_scope.clone()));
        #[cfg(feature = "extensions")]
        if let Some(scoped) = &_selection_scoped {
            for hook in scoped.contributions().hooks() {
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
            selection::SelectionContext {
                trigger: Some(initial_trigger.to_string()),
                base_url_env_key: hooks
                    .lifecycle
                    .env_keys
                    .as_ref()
                    .map(|keys| keys.base_url.as_str()),
                env: &env,
            },
        )?;
        #[cfg(feature = "extensions")]
        drop(_selection_scoped);
        if let Some(validator) = &hooks.lifecycle.model_config_validator {
            validator.validate(&config, &catalog, &resolved)?;
        }
        let _ = config.validated_context_budget(&resolved.info)?;
        let last_extension_fingerprint = hooks
            .lifecycle
            .extension_load_policy
            .as_ref()
            .and_then(|policy| policy.source_fingerprint());
        let provider_override = provider.clone();
        let (provider, provider_auth) = match provider {
            Some(provider) => (provider, services.provider_auth()),
            None => provider_ops::select_provider_with_auth(
                &services,
                &config,
                &resolved,
                #[cfg(feature = "extensions")]
                composite_host.as_ref(),
                #[cfg(feature = "extensions")]
                initial_scope.clone(),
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
            &initial_scope,
            #[cfg(feature = "extensions")]
            extension_spec.as_ref(),
            &mut extension_errors,
        )?;
        let agent = Agent::builder(Arc::clone(&provider), resolved.model.clone()).build();
        let provenance_formatter = match hooks.context.provenance_formatter.clone() {
            Some(formatter) => SharedSlot::new(formatter),
            None => SharedSlot::empty(),
        };
        let mut projector = RuntimeRequestProjector::new(
            Arc::clone(&store),
            Arc::clone(&session_id_shared),
            config.media.resolved_max_context_images(),
        )
        .with_media_hysteresis_slack(
            hooks
                .context
                .media_hysteresis_slack
                .unwrap_or_else(|| config.media.resolved_media_hysteresis_slack()),
        )
        .with_shared_provenance_formatter(provenance_formatter.clone());
        if let Some(microcompact) = hooks.context.microcompact_config.clone() {
            projector = projector.with_microcompact_config(microcompact);
        }
        if let Some(ttl) = hooks.context.idle_cache_ttl {
            projector = projector.with_idle_cache_ttl(ttl);
        }
        if let Some(clock) = hooks.context.projector_clock.clone() {
            projector = projector.with_clock(clock);
        }
        let skill_load_cache: Arc<dyn loom_resources::SkillLoadCache> = hooks
            .prompt
            .skill_load_cache
            .clone()
            .unwrap_or_else(|| Arc::new(loom_resources::BoundedSkillLoadCache::new()));
        let skill_index_renderer: Arc<dyn loom_resources::SkillIndexRenderer> = hooks
            .prompt
            .skill_index_renderer
            .clone()
            .unwrap_or_else(|| Arc::new(loom_resources::DefaultSkillIndexRenderer));
        let initial_budget = hooks
            .prompt
            .skills_metadata_max_bytes
            .unwrap_or(resources.metadata_budget_bytes);
        let resource_snapshot =
            ResourceSnapshotHandle::new(Arc::new(ResourceSnapshot::from_resources(
                1,
                1,
                Arc::clone(&resources),
                skill_index_renderer.as_ref(),
                initial_budget,
                hooks.prompt.skills_config.enabled,
            )));
        let request_projector = Arc::new(projector);
        context_controls::seed_projector_cache(&request_projector, store.as_ref(), &session_id);
        request_projector.set_staged_commit(true);
        request_projector.set_hard_input_limit(hooks.context.hard_input_limit);
        if let Some(observer) = services.context_report_observer() {
            request_projector.add_observer(observer);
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
        let s3_budget = Arc::new(Mutex::new(hooks.context.s3_budget));
        let loop_guard = Arc::new(Mutex::new(hooks.context.loop_guard));
        let loop_guard_state = Arc::new(Mutex::new(FailureLoopState::new()));
        context_controls::wire_loop_guard_callbacks(&request_projector, &loop_guard_state);
        let error_evidence = ErrorEvidenceStore::new(hooks.context.error_evidence);
        let capability_health = Arc::new(Mutex::new(CapabilityHealthSnapshot::new()));
        let compaction_thrash = Arc::new(Mutex::new(compaction::CompactionThrashState::default()));
        let permission_broker = hooks.permissions.broker.clone();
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
                hook_config.permissions.protected_paths.clone(),
                hook_config.permissions.readonly_shell_classifier.clone(),
            ),
            hook_config
                .permissions
                .session_grants
                .clone()
                .unwrap_or_default(),
            hook_config.effective_permission_overlay(),
            services.grant_store(),
        );
        let mut session = Self {
            workspace,
            config,
            catalog,
            catalog_cache_state: loom_providers::CatalogCacheState::default(),
            remote_catalog_models: Vec::new(),
            resolved,
            provider,
            provider_auth,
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
            child_event_sink: SharedSlot::empty(),
            #[cfg(feature = "app-server")]
            child_event_serializer: SharedSlot::empty(),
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
            active_cancel: SharedSlot::empty(),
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
            parent_session_id: None,
            shutdown_guard: contributors::ShutdownGuard::default(),
        };
        if !initial_entries {
            let existing = session.store.load(&session.session_id)?;
            let (groups, tools) = activation::read_persisted_activation(&existing);
            session.activated_groups = groups;
            session.activated_tools = tools;
            session.restore_permission_mode_from_session(&existing);
            session.error_evidence.reload_from_session(&existing);
        }
        session.bind_background_store();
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
}
