//! Coding-agent host assembly over [`loom_runtime::RuntimeSession`].
//!
//! Builds a fully configured runtime session with the coding agent's builtin
//! tools, prompt assembly, permission/plan policy, compaction/budget/media
//! middleware, MCP paths, extension host factory, subagent notifications, and
//! extension load policy. The existing [`crate::CodingSession`] still owns the
//! parallel stack; this module is the additive convergence slice the next
//! change wraps.

mod approval;
pub(crate) mod commands;
pub mod contributors;
mod extension_policy;
mod hooks;
mod pinned_store;
mod rebuild;
pub(crate) mod setup_command;
mod shell_command;
mod skills_command;
mod skills_watcher;
mod state;
mod state_support;
mod task_authorizer;
mod trust_command;

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_app_server::{ApprovalRecorder, SessionBackend};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, ModelProvider,
    PermissionBroker,
};
use loom_mcp::OAuthTokenStore;
use loom_providers::ModelCatalog;
use loom_runtime::mcp::{FileOAuthTokenStore, McpConfig};
use loom_runtime::session::RuntimeHooks;
use loom_runtime::{
    ResolvedModel, RuntimeConfig, RuntimeSession, RuntimeSessionBackend,
    SessionOptions as RuntimeSessionOptions, SessionPaths,
};
use loom_session::{EntryKind, SessionStore};
use loom_subagent::{RolloutBudget, SubagentDefinition};

use pinned_store::PinnedSessionStore;

pub use approval::CodingApprovalRecorder;
pub use contributors::{
    ExecutionAttachContext, ExecutionBackends, ExecutionContributor, HostContributor,
};
pub use extension_policy::CodingExtensionLoadPolicy;
pub use hooks::CodingSubagentValidator;
pub use rebuild::CodingRebuildHook;
pub use state::CodingHostState;

use crate::config::Config;
use crate::session::services::{
    catalog_for_options, options_api_key_store as coding_options_api_key_store,
};
use crate::session::{
    ExtensionHostOption, SessionOptions as CodingSessionOptions, SessionServices,
};
use crate::subagent::{
    ADVISORY_WAKE_TURN_LIMIT, SubagentContext, SubagentHost, SubagentNotifications,
};
use hooks::build_runtime_hooks;
use state::{CodingHostStateInit, disabled_runtime_names};
pub(crate) use state_support::{hydrate_plan_state_from_store, persist_plan_state_to_store};

pub use loom_runtime::services::UserInputSlot;

/// Optional explicit MCP config file paths overriding the coding defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpConfigPaths {
    pub user: Option<PathBuf>,
    pub project: Option<PathBuf>,
}

/// Coding host options layered over the existing coding session options.
#[derive(Clone, Default)]
pub struct CodingHostOptions {
    pub session: CodingSessionOptions,
    /// Shared slot so builtin `ask_user` and runtime/backend brokers share one
    /// broker handle.
    pub user_input_slot: Option<UserInputSlot>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
    pub mcp_paths: Option<McpConfigPaths>,
}

impl From<CodingSessionOptions> for CodingHostOptions {
    fn from(session: CodingSessionOptions) -> Self {
        Self {
            session,
            ..Self::default()
        }
    }
}

impl CodingHostOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_session(session: CodingSessionOptions) -> Self {
        Self::from(session)
    }

    pub fn with_user_input_slot(mut self, slot: UserInputSlot) -> Self {
        self.user_input_slot = Some(slot);
        self
    }

    pub fn with_permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permission_broker = Some(broker);
        self
    }

    pub fn with_mcp_paths(mut self, user: Option<PathBuf>, project: Option<PathBuf>) -> Self {
        self.mcp_paths = Some(McpConfigPaths { user, project });
        self
    }

    pub fn with_tools_config(mut self, config: loom_tools::BaseToolsConfig) -> Self {
        self.session.tools_config = Some(config);
        self
    }

    pub fn with_task_backend(mut self, backend: Arc<dyn loom_tasks::TaskBackend>) -> Self {
        self.session.task_backend = Some(backend);
        self
    }
}

pub(crate) struct ResumeSpec {
    pub(crate) session_id: String,
    pub(crate) honor_persisted_model: bool,
}

/// Prepared runtime session inputs plus the coding host state handle.
pub struct PreparedCodingHost {
    pub paths: SessionPaths,
    pub runtime_config: RuntimeConfig,
    pub resolved: ResolvedModel,
    pub provider: Option<Arc<dyn ModelProvider>>,
    pub options: RuntimeSessionOptions,
    pub hooks: RuntimeHooks,
    pub state: CodingHostState,
    pub session_id: String,
    pub(crate) resume: bool,
}

impl PreparedCodingHost {
    /// Construct the runtime session and bind the coding host state to it.
    pub fn start(self) -> Result<CodingHostSession, LoomError> {
        let PreparedCodingHost {
            paths,
            runtime_config,
            resolved,
            provider,
            options,
            hooks,
            state,
            session_id,
            resume,
        } = self;
        if resume {
            let session = RuntimeSession::resume(
                paths,
                runtime_config,
                resolved,
                session_id,
                provider,
                options,
                hooks,
            )?;
            state.bind_runtime_session(&session)?;
            return Ok(start_host_session(session, state));
        }
        match RuntimeSession::new(paths, runtime_config, resolved, provider, options, hooks) {
            Ok(session) => {
                if let Err(error) = state.bind_runtime_session(&session) {
                    let _ = state.store().delete(&session_id);
                    return Err(error);
                }
                Ok(start_host_session(session, state))
            }
            Err(error) => {
                let _ = state.store().delete(&session_id);
                Err(error)
            }
        }
    }
}

/// Entry point producing a [`PreparedCodingHost`] from coding config,
/// resolved model, optional explicit provider, and session options.
pub struct CodingHostAssembly {
    workspace: PathBuf,
    config: Config,
    catalog: ModelCatalog,
    resolved: ResolvedModel,
    provider: Option<Arc<dyn ModelProvider>>,
    options: CodingHostOptions,
}

impl CodingHostAssembly {
    pub fn new(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        options: impl Into<CodingHostOptions>,
    ) -> Self {
        let options = options.into();
        let catalog = catalog_for_options(&config, &options.session);
        Self {
            workspace: workspace.into(),
            config,
            catalog,
            resolved,
            provider,
            options,
        }
    }

    pub fn prepare(self) -> Result<PreparedCodingHost, LoomError> {
        prepare_coding_host(
            self.workspace,
            self.config,
            self.catalog,
            self.resolved,
            self.provider,
            self.options,
            None,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_coding_host(
    workspace: PathBuf,
    mut config: Config,
    catalog: ModelCatalog,
    mut resolved: ResolvedModel,
    provider: Option<Arc<dyn ModelProvider>>,
    options: CodingHostOptions,
    resume: Option<ResumeSpec>,
) -> Result<PreparedCodingHost, LoomError> {
    let permission_mode = crate::config::resolved_permission_mode(&config)?;
    resolved.params.thinking = crate::config::resolved_thinking(&config)?;
    let services = SessionServices::new(workspace.clone(), options.session.clone());
    let config_dir = services.config_dir().to_path_buf();
    let underlying_store = services.session_store();
    if let Some(spec) = &resume {
        let loaded = underlying_store.load(&spec.session_id)?;
        // A persisted model change is session state and wins over the
        // configured default, unless an environment override selects the model
        // or the recorded model cannot be resolved any more.
        let api_key_store = services.api_key_store();
        let env_model_override = api_key_store
            .get("LOOM_MODEL")
            .is_some_and(|value| !value.trim().is_empty());
        if spec.honor_persisted_model && !env_model_override {
            let persisted = loaded
                .current_path()?
                .into_iter()
                .rev()
                .find_map(|entry| match &entry.kind {
                    EntryKind::ModelChange { model, provider } => {
                        Some((model.clone(), provider.clone()))
                    }
                    _ => None,
                });
            if let Some((model, provider)) = persisted
                && !model.trim().is_empty()
            {
                let mut temp_config = config.clone();
                temp_config.model = Some(model);
                if let Some(provider) = provider {
                    temp_config.provider = Some(provider);
                }
                if let Ok(persisted_resolved) =
                    crate::config::resolve_model_with_env(&temp_config, &catalog, &|key| {
                        api_key_store.get(key)
                    })
                {
                    resolved = persisted_resolved;
                    config.model = Some(resolved.model.clone());
                    // Keep the config provider in sync so later model switches
                    // resolve from the persisted provider rather than a stale one.
                    config.provider = Some(resolved.provider.clone());
                    // Preserve top-level thinking overrides and budget clamping
                    // when the persisted resolved model replaces the pre-resume one.
                    resolved.params.thinking = crate::config::resolved_thinking(&config)?;
                }
            }
        }
    }
    crate::config::validate_subagent_config(&config, &catalog, &resolved.provider)?;
    let extension_host_spec = services.extension_host_spec_for(&config);
    let bundled_goal = services.use_bundled_goal_for(&config);
    let base_resources = services.load_base_resources_for_config(&config);
    let (permission_rules, user_config_path, default_input_slot) =
        crate::session_build::resolve_session_settings(&config, &workspace, &services)?;
    let user_input_slot = options
        .user_input_slot
        .clone()
        .unwrap_or(default_input_slot);
    let budget_config = config.subagent.resolved_budget();
    if let Some(spec) = &resume {
        let _ = loom_subagent::reconcile_orphan_running_children(
            underlying_store.as_ref(),
            &spec.session_id,
        )?;
        let _ = loom_tasks::reconcile_orphan_running_tasks(
            underlying_store.as_ref(),
            &spec.session_id,
        )?;
    }
    let budget: Option<Arc<RolloutBudget>> = match (&budget_config, &resume) {
        (Some(settings), Some(spec)) => {
            Some(loom_subagent::reconstruct_rollout_budget_from_sessions(
                underlying_store.as_ref(),
                &spec.session_id,
                settings.clone(),
            )?)
        }
        (Some(settings), None) => Some(RolloutBudget::new(settings.clone())?),
        (None, _) => None,
    };

    let created_new = resume.is_none();
    let (pinned_store, session_id): (Arc<dyn SessionStore>, String) = match resume {
        Some(spec) => (underlying_store, spec.session_id),
        None => {
            let created = underlying_store.create()?;
            let session_id = created.id.clone();
            (
                Arc::new(PinnedSessionStore::new(underlying_store, created)),
                session_id,
            )
        }
    };

    let built = (|| -> Result<PreparedCodingHost, LoomError> {
        let notifications = SubagentNotifications::new(Arc::clone(&pinned_store));
        if budget_config
            .as_ref()
            .is_some_and(|settings| !settings.enforce_limit)
        {
            notifications.set_wake_turn_limit(Some(ADVISORY_WAKE_TURN_LIMIT));
        }
        let plan = crate::permission::PlanModeState::new(&workspace, &session_id);
        if !created_new {
            hydrate_plan_state_from_store(pinned_store.as_ref(), &session_id, &plan);
        }
        let disabled = config.disabled_builtins();
        let context_hook = if disabled.is_hook("context") {
            None
        } else {
            Some(Arc::new(
                crate::context_files::ContextPromptHook::new(&workspace, &config_dir)
                    .with_trust_project(config.trust_project),
            ))
        };
        let (package_subagents, package_diagnostics): (Vec<SubagentDefinition>, Vec<String>) =
            if extension_host_spec.is_some() && config.extensions_host_enabled() {
                let layout =
                    crate::config::workspace_layout_with_config_dir(&workspace, &config_dir);
                let layer = crate::packages::discover_package_layer_with_base_and_bundled(
                    &layout,
                    &config,
                    &base_resources,
                    bundled_goal,
                );
                (
                    layer.subagents,
                    layer
                        .resources
                        .errors
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                )
            } else {
                (Vec::new(), Vec::new())
            };
        let initial_provider = provider
            .clone()
            .unwrap_or_else(|| crate::host::state::deferred_provider());
        let subagent = SubagentHost::new(SubagentContext {
            workspace: workspace.clone(),
            services: Some(services.clone()),
            store: Arc::clone(&pinned_store),
            provider: initial_provider,
            provider_name: resolved.provider.clone(),
            model: resolved.model.clone(),
            params: resolved.params.clone(),
            config: config.clone(),
            session_id: session_id.clone(),
            permission_snapshot: crate::permission::CodingPermissionSnapshot::new(
                permission_mode.clone(),
                permission_rules.clone(),
                plan.clone(),
            )
            .with_workspace_root(workspace.clone())
            .with_protected_paths(crate::permission::coding_protected_paths(Some(&config_dir))),
            resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(
                Arc::new(base_resources.clone()),
            ),
            skills_config: config.skills_runtime_config(),
            skill_allowlist: None,
            skill_tool_excluded: false,
            toolkit: loom_core::Toolkit::new(Vec::new(), Vec::new()),
            hooks: loom_core::HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook,
            provider_resolver: None,
            notifications: Some(notifications.clone()),
            budget: budget.clone(),
            extension_definitions: package_subagents.clone(),
            model_info: Some(resolved.info.clone()),
            builtin_tool_names: HashSet::new(),
            extension_hooks: loom_core::HookRegistry::new(),
            extension_set: None,
            mcp_servers_snapshot: None,
            user_mcp_servers: None,
            parent_prompt_sections: None,
            resolved_rules: Vec::new(),
        })?;
        let runtime_config = {
            let mut runtime = config.runtime_config();
            // Default coding-agent tool output budgeting to 32 KiB when
            // omitted; explicit `0` preserves `Some(0)` so budgeting stays
            // disabled across runtime and subagent derivations.
            runtime.output_budget_chars = Some(
                config
                    .output_budget_chars
                    .unwrap_or(crate::config::DEFAULT_OUTPUT_BUDGET_CHARS),
            );
            let (tools, middlewares) = disabled_runtime_names(&disabled);
            runtime.disabled_tools = tools;
            runtime.disabled_middlewares = middlewares;
            runtime
        };
        let media_capabilities = resolved.info.effective_capabilities().clone();
        let pending_approval_rules = Arc::new(Mutex::new(Vec::new()));
        let plan_for_ext = plan.clone();
        let task_notifications = loom_tasks::TaskNotifications::new(Arc::clone(&pinned_store))
            .with_blob_store(services.blob_store());
        task_notifications.set_owner(session_id.clone());
        let initial_task_authorizer =
            Arc::new(task_authorizer::CodingTaskControlAuthorizer::initial(
                session_id.clone(),
                workspace.clone(),
                crate::permission::coding_protected_paths(Some(&config_dir)),
                plan.clone(),
                permission_mode.clone(),
                permission_rules.clone(),
            ));
        let initial_tools_config = services.tools_config().cloned().unwrap_or_else(|| {
            loom_tools::BaseToolsConfig::new()
                .with_image_config(crate::tools::image_config_from_media(&config.media))
        });
        let initial_task_backend: Arc<dyn loom_tasks::TaskBackend> = services
            .task_backend()
            .unwrap_or_else(|| Arc::new(crate::tasks::ShellTaskBackend::new(workspace.clone())));
        let execution_backends = Arc::new(Mutex::new(ExecutionBackends {
            tools: initial_tools_config,
            task_backend: Some(Arc::clone(&initial_task_backend)),
        }));
        let task_slot = (!options.session.execution_contributors.is_empty()).then(|| {
            Arc::new(contributors::LateBoundTaskBackend::new(Some(Arc::clone(
                &initial_task_backend,
            ))))
        });
        let registry_backend: Arc<dyn loom_tasks::TaskBackend> = match &task_slot {
            Some(slot) => Arc::clone(slot) as Arc<dyn loom_tasks::TaskBackend>,
            None => initial_task_backend,
        };
        let task_registry = Arc::new(
            loom_tasks::TaskRegistry::new(registry_backend)
                .with_notifications(task_notifications)
                .with_authorizer(initial_task_authorizer),
        );
        let state = CodingHostState::new(CodingHostStateInit {
            workspace: workspace.clone(),
            config: config.clone(),
            runtime_config: runtime_config.clone(),
            catalog: catalog.clone(),
            resolved: resolved.clone(),
            provider: provider.clone(),
            provider_override: provider.clone(),
            services: services.clone(),
            store: Arc::clone(&pinned_store),
            session_id: session_id.clone(),
            plan,
            budget: budget.clone(),
            notifications,
            subagent,
            task_registry: Arc::clone(&task_registry),
            execution_backends: Arc::clone(&execution_backends),
            pending_approval_rules,
            user_input_slot: user_input_slot.clone(),
            user_config_path: user_config_path.clone(),
            bundled_goal,
            package_subagents,
            package_diagnostics,
            permission_mode,
            permission_rules,
            media_capabilities,
        });
        let mut hooks = build_runtime_hooks(
            &state,
            &config,
            options.permission_broker.clone(),
            &base_resources,
            &options.session,
        )?;
        let ordered = options.session.ordered_contributors();
        contributors::wire_contributors_into_hooks(
            &ordered,
            &execution_backends,
            task_slot.as_ref(),
            &mut hooks,
        );
        state.task_registry().set_hooks(hooks.hooks.clone());
        let default_mcp_paths = McpConfigPaths {
            user: Some(crate::mcp::user_mcp_config_path(&config_dir)),
            project: Some(crate::mcp::project_mcp_config_path(&workspace)),
        };
        let mcp_paths = options.mcp_paths.clone().unwrap_or(default_mcp_paths);
        let oauth_store: Option<Arc<dyn OAuthTokenStore>> =
            options.session.mcp_oauth_store.clone().or_else(|| {
                Some(Arc::new(FileOAuthTokenStore::for_config_dir(&config_dir))
                    as Arc<dyn OAuthTokenStore>)
            });
        let extension_features = if cfg!(feature = "scripting") {
            vec!["scripting".to_string()]
        } else {
            Vec::new()
        };
        let extensions_disabled = !config.extensions_host_enabled()
            || matches!(
                &options.session.extension_host,
                ExtensionHostOption::Disabled
            );
        let plan_ext_enabled = !extensions_disabled
            && config.extension_enabled(
                crate::builtins::PLAN_EXTENSION_ID,
                crate::builtins::PLAN_EXTENSION_ID,
            );
        let (builtin_adapter, plan_ext) = crate::builtins::coding_builtin_adapter_with_plan(
            plan_ext_enabled.then(|| (plan_for_ext, disabled.clone())),
        );
        if let Some(ext) = &plan_ext {
            state.set_plan_ext_shared(Some(ext.shared().clone()));
        }
        let extension_host = if extensions_disabled {
            None
        } else {
            let builtin_specs = plan_ext
                .as_ref()
                .map(|_| builtin_adapter.extension_specs())
                .unwrap_or_default();
            let builtin_ids: std::collections::BTreeSet<String> = builtin_adapter
                .extension_specs()
                .into_iter()
                .map(|s| s.id)
                .collect();
            let builtin_adapter: Arc<dyn loom_ext::abi::RuntimeAdapter> = Arc::new(builtin_adapter);
            extension_host_spec.clone().map(|mut spec| {
                let native_kind = loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
                let mut existing_native: Option<Arc<dyn loom_ext::abi::RuntimeAdapter>> = None;
                let mut other_adapters = Vec::with_capacity(spec.adapters.len());
                for adapter in spec.adapters.drain(..) {
                    if adapter.runtime_kind() == native_kind {
                        existing_native = Some(adapter);
                    } else {
                        other_adapters.push(adapter);
                    }
                }
                let native_adapter = match existing_native {
                    Some(existing) => Arc::new(loom_ext_host::PartitionedRuntimeAdapter::new(
                        builtin_ids,
                        builtin_adapter,
                        existing,
                    ))
                        as Arc<dyn loom_ext::abi::RuntimeAdapter>,
                    None => builtin_adapter,
                };
                other_adapters.push(native_adapter);
                spec.adapters = other_adapters;
                if !builtin_specs.is_empty() {
                    spec = spec.with_source(Arc::new(PlanBuiltinSource {
                        specs: builtin_specs,
                    }));
                }
                if plan_ext_enabled {
                    spec = spec.with_capability("mode:plan");
                }
                spec
            })
        };
        let runtime_options = RuntimeSessionOptions {
            session_store: Some(pinned_store.clone()),
            blob_store: options.session.blob_store.clone(),
            summarizer: options.session.summarizer.clone(),
            api_key_store: Some(services.api_key_store()),
            mcp_oauth_store: oauth_store,
            mcp_config: Some(McpConfig::paths(
                mcp_paths.user.clone(),
                mcp_paths.project.clone(),
                config.trust_project,
            )),
            mcp_connect_policy: loom_runtime::McpConnectPolicy::OnDemand,
            config_dir: None,
            clock: options.session.clock.clone(),
            provider_factory: options.session.provider_factory.clone(),
            model_catalog: options.session.model_catalog.clone(),
            resource_loader: options
                .session
                .resource_loader
                .clone()
                .or_else(|| Some(services.resource_loader_for_config(&config))),
            event_sink: options.session.event_sink.clone(),
            context_report_observer: None,
            grant_store: Some(crate::permission_modes::project_grant_store(
                &workspace,
                &config_dir,
            )),
            extension_host,
            extensions_disabled,
            extension_features,
            custom_permission_modes: Vec::new(),
            package_validator: crate::packages::package_validator(),
            user_input_slot: Some(user_input_slot.clone()),
            task_registry: Some(task_registry),
            allow_unconfigured_provider: options.session.allow_unconfigured_provider,
            unconfigured_provider_message: options.session.allow_unconfigured_provider.then(|| {
                "no model provider is configured; run `/setup` or `loom setup`, or set ANTHROPIC_API_KEY / OPENAI_API_KEY".to_string()
            }),
            ..Default::default()
        };
        let paths = SessionPaths::new(workspace.clone(), crate::config::DEFAULT_STATE_DIR_NAME)
            .with_config_dir(config_dir.clone())
            .with_state_dir(crate::config::project_state_dir(&workspace, &config_dir));
        Ok(PreparedCodingHost {
            paths,
            runtime_config,
            resolved,
            provider,
            options: runtime_options,
            hooks,
            state,
            session_id: session_id.clone(),
            resume: !created_new,
        })
    })();

    if built.is_err() && created_new {
        let _ = pinned_store.delete(&session_id);
    }
    built
}

pub(crate) fn start_host_session(
    session: RuntimeSession,
    state: CodingHostState,
) -> CodingHostSession {
    state.task_registry().set_authorizer(Some(Arc::new(
        task_authorizer::CodingTaskControlAuthorizer::from_session(&session, &state),
    )));
    let config = state.config();
    let skills_watcher = if config.resolved_skills_enabled() && config.skills_watcher_enabled() {
        let options = state.services().resource_load_options_for_config(&config);
        let roots = skills_watcher::watched_skill_paths(
            state.services().layout(),
            &options,
            config.trust_project,
        );
        let cancel = CancellationToken::new();
        let watcher = skills_watcher::try_spawn_skills_watcher(
            roots,
            session.resources_dirty_handle(),
            cancel.clone(),
            skills_watcher::DEFAULT_SKILLS_WATCHER_INTERVAL,
        );
        if watcher.is_some() {
            state.set_skills_watcher_cancel(cancel);
        }
        watcher
    } else {
        None
    };
    // Keep the runtime's default live-policy approval recorder: it derives
    // scoped approval suggestions, updates the shared SessionGrantCache/live
    // rules immediately, and persists `Persistent` grants through the
    // project-scoped GrantStore wired in build_runtime_hooks.
    let backend = RuntimeSessionBackend::new(session);
    CodingHostSession {
        backend,
        state,
        _skills_watcher: skills_watcher,
    }
}

/// Runtime session assembled with coding-agent host state.
pub struct CodingHostSession {
    backend: RuntimeSessionBackend,
    state: CodingHostState,
    _skills_watcher: Option<skills_watcher::SkillsWatcherHandle>,
}

impl CodingHostSession {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = crate::config::build_catalog(&config);
        let resolved = crate::config::resolve_model(&config, &catalog)?;
        let options = CodingHostOptions::default();
        let catalog = catalog_for_options(&config, &options.session);
        Self::from_assembly(workspace, config, resolved, None, options, catalog)
    }

    pub fn new_with_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
        options: impl Into<CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let env_store = coding_options_api_key_store(&options.session);
        let catalog = catalog_for_options(&config, &options.session);
        let resolved =
            crate::session::resolve_explicit_model_with_env(&config, &catalog, &|key| {
                env_store.get(key)
            })?;
        Self::from_assembly(
            workspace,
            config,
            resolved,
            Some(provider),
            options,
            catalog,
        )
    }

    pub fn new_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = crate::config::build_catalog(&config);
        let resolved =
            crate::session::resolve_explicit_model_with_env(&config, &catalog, &|key| {
                std::env::var(key).ok()
            })?;
        let options = CodingHostOptions::default();
        Self::from_assembly(
            workspace,
            config,
            resolved,
            Some(provider),
            options,
            catalog,
        )
    }

    pub fn new_with_provider_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        Self::new_with_provider_and_resolved_and_options(
            workspace,
            config,
            resolved,
            provider,
            CodingHostOptions::default(),
        )
    }

    pub fn new_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        options: impl Into<CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = catalog_for_options(&config, &options.session);
        Self::from_assembly(
            workspace,
            config,
            resolved,
            Some(provider),
            options,
            catalog,
        )
    }

    pub fn new_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        options: impl Into<CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = catalog_for_options(&config, &options.session);
        Self::from_assembly(workspace, config, resolved, None, options, catalog)
    }

    fn from_assembly(
        workspace: PathBuf,
        config: Config,
        resolved: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        options: CodingHostOptions,
        catalog: ModelCatalog,
    ) -> Result<Self, LoomError> {
        let parts = prepare_coding_host(
            workspace, config, catalog, resolved, provider, options, None,
        )?;
        parts.start()
    }

    /// Resume an existing persisted session with resolved model inputs and an
    /// optional explicit provider override.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_with_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        honor_persisted_model: bool,
        options: impl Into<CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = catalog_for_options(&config, &options.session);
        let parts = prepare_coding_host(
            workspace,
            config,
            catalog,
            resolved,
            provider,
            options,
            Some(ResumeSpec {
                session_id: session_id.to_string(),
                honor_persisted_model,
            }),
        )?;
        parts.start()
    }

    pub fn session(&self) -> &RuntimeSession {
        self.backend.session()
    }

    pub fn session_mut(&mut self) -> &mut RuntimeSession {
        self.backend.session_mut()
    }

    pub(crate) fn backend(&self) -> &RuntimeSessionBackend {
        &self.backend
    }

    pub(crate) fn backend_mut(&mut self) -> &mut RuntimeSessionBackend {
        &mut self.backend
    }

    pub fn state(&self) -> &CodingHostState {
        &self.state
    }

    pub fn into_session(self) -> RuntimeSession {
        self.backend.into_session()
    }

    pub fn into_parts(self) -> (RuntimeSession, CodingHostState) {
        (self.backend.into_session(), self.state)
    }

    pub fn approval_recorder(&self) -> Arc<dyn ApprovalRecorder> {
        self.backend.approval_recorder().unwrap_or_else(|| {
            Arc::new(
                CodingApprovalRecorder::with_shared_path(
                    self.state.user_config_path_shared(),
                    self.state.pending_approval_rules(),
                )
                .with_workspace_root(self.backend.session().workspace().to_path_buf())
                .with_protected_paths(crate::permission::coding_protected_paths(
                    self.backend.session().services().config_dir(),
                )),
            )
        })
    }

    /// Drain always-allow rules recorded by the approval recorder into the
    /// runtime session's permission policy, rebuilding only when new rules
    /// were added.
    pub fn apply_pending_approval_rules(&mut self) -> Result<usize, LoomError> {
        let pending_slot = self.state.pending_approval_rules();
        let rules: Vec<_> = {
            let mut pending = pending_slot
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *pending)
        };
        if rules.is_empty() {
            return Ok(0);
        }
        match self
            .backend
            .session_mut()
            .add_permission_rules(rules.clone())
        {
            Ok(added) => Ok(added),
            Err(error) => {
                let pending_slot = self.state.pending_approval_rules();
                let mut pending = pending_slot
                    .lock()
                    .unwrap_or_else(|inner| inner.into_inner());
                for rule in rules {
                    if !pending.contains(&rule) {
                        pending.push(rule);
                    }
                }
                Err(error)
            }
        }
    }

    /// Append a permission rule to the user config and runtime policy.
    pub fn add_permission_rule(
        &mut self,
        rule: loom_policy::PermissionRule,
    ) -> Result<(), LoomError> {
        if self.backend.session().permission_rules().contains(&rule) {
            return Ok(());
        }
        crate::config::append_permission_rule(&self.state.user_config_path(), &rule)?;
        self.backend.session_mut().add_permission_rule(rule)?;
        Ok(())
    }

    pub fn set_wake_notifier(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.session().set_wake_notifier(notifier);
    }

    pub fn set_child_event_sink(
        &self,
        sink: Arc<dyn Fn(String, loom_core::AgentEvent) + Send + Sync>,
    ) {
        self.session().set_child_event_sink(sink.clone());
        self.state.notifications().set_child_event_sink(sink);
    }

    pub fn set_child_event_serializer(
        &self,
        serializer: Arc<dyn loom_app_server::ChildEventSerializer>,
    ) {
        self.session()
            .set_child_event_serializer(serializer.clone());
        self.state
            .notifications()
            .set_child_event_serializer(serializer);
    }

    /// Drive one user turn after applying always-allow approvals queued by the
    /// approval recorder, matching the coding session turn lifecycle.
    pub async fn run_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        self.apply_pending_approval_rules()?;
        let session = self.backend.session_mut();
        session.run_turn(input, cancel, on_event).await
    }

    /// Drive one wake turn after applying queued approval rules.
    pub async fn run_wake_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        self.apply_pending_approval_rules()?;
        let session = self.backend.session_mut();
        session.run_wake_turn(input, cancel, on_event).await
    }

    /// Run a command through the unified runtime [`loom_runtime::CommandRegistry`],
    /// returning the full [`loom_protocol::results::CommandRunResult`].
    pub async fn run_command_outcome(
        &mut self,
        name: &str,
        args: &str,
    ) -> Result<loom_protocol::results::CommandRunResult, LoomError> {
        self.backend
            .session_mut()
            .run_command_outcome(name, args)
            .await
    }

    /// Run a command like [`Self::run_command_outcome`], propagating `cancel`
    /// into the command context.
    pub async fn run_command_outcome_with_cancel(
        &mut self,
        name: &str,
        args: &str,
        cancel: CancellationToken,
    ) -> Result<loom_protocol::results::CommandRunResult, LoomError> {
        self.backend
            .session_mut()
            .run_command_outcome_with_cancel(name, args, cancel)
            .await
    }

    /// Run a command through the unified runtime [`loom_runtime::CommandRegistry`]
    /// and return its output text.
    pub async fn run_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        self.run_command_outcome(name, args)
            .await
            .map(|result| result.output)
    }

    /// Look up a command descriptor by canonical name or registered alias.
    pub fn resolve_command_info(&self, name: &str) -> Option<loom_protocol::results::CommandInfo> {
        self.backend.session().resolve_command_info(name)
    }

    /// Protocol command listing for extensions, coding built-ins, skills, and
    /// templates.
    pub fn command_infos(&self) -> Vec<loom_protocol::results::CommandInfo> {
        self.backend.session().command_infos()
    }

    /// Loaded built-in and extension metadata and generation.
    pub fn extension_infos(&self) -> (u64, Vec<loom_protocol::results::ExtensionInfo>) {
        commands::host_extension_infos(self.backend.session())
    }

    pub fn workspace(&self) -> &Path {
        self.backend.session().workspace()
    }

    pub fn config(&self) -> Config {
        self.state.config()
    }
}

impl Deref for CodingHostSession {
    type Target = RuntimeSession;

    fn deref(&self) -> &Self::Target {
        self.backend.session()
    }
}

impl DerefMut for CodingHostSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.backend.session_mut()
    }
}

struct PlanBuiltinSource {
    specs: Vec<loom_ext::abi::ExtensionLoadSpec>,
}

#[async_trait::async_trait]
impl loom_runtime::RuntimeExtensionSource for PlanBuiltinSource {
    async fn discover(
        &self,
        _ctx: &loom_runtime::ExtensionSourceContext,
    ) -> Result<loom_runtime::ExtensionSourceOutput, LoomError> {
        let plan_specs = self
            .specs
            .iter()
            .filter(|spec| spec.manifest.id == crate::builtins::PLAN_EXTENSION_ID)
            .cloned()
            .collect();
        Ok(loom_runtime::ExtensionSourceOutput::new(plan_specs))
    }
}
