use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use loom_app_server::{ChildEventSerializer, WakeInput};
use loom_artifacts::BlobStore;
use loom_core::{
    Agent, AgentEvent, AgentInput, HookRegistry, LoomError, Message, Middleware, ModelProvider,
    PermissionBroker, PermissionMode, ThinkingConfig, Tool, ToolDefinition, Toolkit,
    UserInputBroker,
};
use loom_policy::PermissionRule;
use loom_providers::ModelCatalog;
use loom_resources::{ResourceSet, load_resources};
use loom_session::{EntryKind, FileSessionStore, Session, SessionStore, SessionSummary};
use loom_subagent::RolloutBudget;

use crate::approval::{
    ApprovalRequest, ChannelPermissionBroker, ChannelUserInputBroker, UserInputRequest,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::artifacts::FileBlobStore;
use crate::builtins::{BuiltinInputs, BuiltinSet, McpBuiltin, build_builtins};
use crate::config::{self, Config, ResolvedModel};
use crate::cost::{CostReport, cost_report_for};
use crate::extension_runtime::ExtensionRuntime;
use crate::extension_ui::{ExtensionUiSlot, extension_ui_slot};
#[cfg(feature = "scripting")]
use crate::extensions::extension_only_hooks;
use crate::extensions::{
    Extensions, extension_hooks, extension_middlewares, extension_subagents, extension_tools,
    initial_main_scope, load_session_extensions, select_provider_lua,
};
use crate::mcp::{McpManager, McpServerStatus};
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::prompt_capture::PromptCapture;
use crate::session_build::{
    AgentBuild, UserInputSlot, append_initial_entries, assemble_tools, rebuild_agent,
    resolve_session_settings, tool_names_from_definitions,
};
use crate::subagent::{
    ADVISORY_WAKE_TURN_LIMIT, SubagentContext, SubagentHost, SubagentNotifications,
};

pub use crate::compaction::{ProviderSummarizer, render_transcript};
pub use crate::prompt::{build_system_prompt, build_system_prompt_sections};

pub use crate::session_build::{SESSIONS_SUBDIR, SteerHandle, config_dir, sessions_dir};

mod control;
mod lifecycle;
mod runtime;
mod turn;

pub struct CodingSession {
    workspace: PathBuf,
    config: Config,
    catalog: ModelCatalog,
    store: Arc<dyn SessionStore>,
    session_id: String,
    session_id_shared: Arc<Mutex<String>>,
    resolved: ResolvedModel,
    provider: Arc<dyn ModelProvider>,
    provider_override: Option<Arc<dyn ModelProvider>>,
    tools: Vec<Arc<dyn Tool>>,
    builtin_tool_names: HashSet<String>,
    resources: Arc<ResourceSet>,
    toolkit: Toolkit,
    agent: Agent,
    hooks: HookRegistry,
    middlewares: Vec<Arc<dyn Middleware>>,
    pending_steering: Arc<Mutex<Vec<AgentInput>>>,
    permission_mode: PermissionMode,
    permission_rules: Vec<PermissionRule>,
    pending_approval_rules: Arc<Mutex<Vec<PermissionRule>>>,
    permission_broker: Option<Arc<dyn PermissionBroker>>,
    user_config_path: PathBuf,
    user_input_slot: UserInputSlot,
    extension_ui_slot: ExtensionUiSlot,
    subagent: SubagentHost,
    notifications: SubagentNotifications,
    plan: PlanModeState,
    builtins: BuiltinSet,
    mcp: Arc<AsyncMutex<McpManager>>,
    mcp_dirty: Arc<AtomicBool>,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extensions: Extensions,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extension_generation_reported: u64,
    package_dirs: Vec<PathBuf>,
    reported_resource_errors: Vec<String>,
    prompt_capture: PromptCapture,
    activated_groups: Vec<String>,
    budget: Option<Arc<RolloutBudget>>,
    extension_runtime: ExtensionRuntime,
}

#[allow(clippy::too_many_arguments)]
fn construct_builtins(
    workspace: &Path,
    config: &Config,
    resources: &Arc<ResourceSet>,
    user_input_slot: &UserInputSlot,
    subagent: &SubagentHost,
    mcp: &Arc<AsyncMutex<McpManager>>,
    mcp_dirty: &Arc<AtomicBool>,
    provider: &Arc<dyn ModelProvider>,
    resolved: &ResolvedModel,
    store: &Arc<dyn SessionStore>,
    session_id: &str,
    plan: &PlanModeState,
    budget: &Option<Arc<RolloutBudget>>,
) -> BuiltinSet {
    let (tools, groups) = {
        let manager = futures::executor::block_on(mcp.lock());
        (manager.tools().to_vec(), manager.groups().to_vec())
    };
    build_builtins(BuiltinInputs {
        workspace: workspace.to_path_buf(),
        config_dir: config_dir(workspace),
        plan: plan.clone(),
        session_id: session_id.to_string(),
        resources: resources.clone(),
        user_input: user_input_slot.clone(),
        subagent: subagent.clone(),
        mcp: McpBuiltin {
            manager: mcp.clone(),
            dirty: mcp_dirty.clone(),
            tools,
            groups,
        },
        provider: provider.clone(),
        resolved: resolved.clone(),
        store: store.clone(),
        config: config.clone(),
        budget: budget.clone(),
    })
}

/// Resolves the model for a frontend request with an injectable environment.
/// An explicit model must exist in the catalog and masks only `LOOM_MODEL`;
/// `LOOM_PROVIDER` and `LOOM_BASE_URL` still override the config. Without an
/// explicit model the full environment precedence applies. In both cases
/// `config.model` is normalized to the resolved model so session metadata and
/// provider construction agree.
pub fn resolve_requested_model_with_env(
    config: &mut Config,
    catalog: &ModelCatalog,
    requested_model: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    if let Some(model) = requested_model {
        if catalog.get(model).is_none() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                format!("unknown model: {model}"),
            ));
        }
        config.model = Some(model.to_string());
        return resolve_explicit_model_with_env(config, catalog, env);
    }
    let resolved = config::resolve_model_with_env(config, catalog, env)?;
    config.model = Some(resolved.model.clone());
    Ok(resolved)
}

/// Resolves the configured model while ignoring only `LOOM_MODEL`; provider
/// and base URL environment overrides still apply.
pub fn resolve_explicit_model_with_env(
    config: &Config,
    catalog: &ModelCatalog,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    config::resolve_model_with_env(config, catalog, &|key| {
        if key == "LOOM_MODEL" { None } else { env(key) }
    })
}

impl CodingSession {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        Self::create_with(workspace, config, catalog, resolved, None, None)
    }

    pub fn new_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| std::env::var(key).ok())?;
        Self::create_with(
            workspace,
            config,
            catalog,
            resolved,
            Some(provider.clone()),
            Some(provider),
        )
    }

    /// Builds a session from an already loaded config, resolved model, and
    /// explicit provider without re-resolving model/provider environment.
    pub fn new_with_provider_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let catalog = config::build_catalog(&config);
        Self::create_with(
            workspace.into(),
            config,
            catalog,
            resolved,
            Some(provider.clone()),
            Some(provider),
        )
    }

    /// Resumes a session with an already resolved model and explicit provider
    /// without re-resolving model/provider environment.
    pub fn resume_with_provider_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        honor_persisted_model: bool,
    ) -> Result<Self, LoomError> {
        let catalog = config::build_catalog(&config);
        Self::resume_with(
            workspace.into(),
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
            honor_persisted_model,
        )
    }

    /// Builds a session from an already loaded config and a resolved model,
    /// preserving the extension-aware provider selection used by the REPL.
    pub fn new_with_config_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        Self::create_with(workspace, config, catalog, resolved, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_with(
        workspace: PathBuf,
        config: Config,
        catalog: ModelCatalog,
        mut resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
    ) -> Result<Self, LoomError> {
        resolved.params.thinking = config::resolved_thinking(&config)?;
        let permission_mode = config::resolved_permission_mode(&config)?;
        config::validate_subagent_config(&config, &catalog, &resolved.provider)?;
        let budget_config = config.subagent.resolved_budget();
        let budget = budget_config
            .as_ref()
            .map(|settings| RolloutBudget::new(settings.clone()))
            .transpose()?;
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace)?;
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let notifications = SubagentNotifications::new(store.clone());
        if budget_config.is_some_and(|settings| !settings.enforce_limit) {
            notifications.set_wake_turn_limit(Some(ADVISORY_WAKE_TURN_LIMIT));
        }
        let session = store.create()?;
        let session_id = session.id;
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        let extension_ui_slot = extension_ui_slot();
        let user_config_dir = config_dir(&workspace);
        let base_resources = Arc::new(load_resources(
            &workspace,
            &user_config_dir,
            config.trust_project,
        ));
        let mcp = Arc::new(AsyncMutex::new(McpManager::new(
            &workspace,
            &user_config_dir,
            config.trust_project,
        )?));
        let mcp_dirty = Arc::new(AtomicBool::new(false));
        let plan = PlanModeState::new(&workspace, &session_id);
        let extension_runtime = ExtensionRuntime::new(
            store.clone(),
            session_id_shared.clone(),
            config.extension_runtime.clone(),
        );
        extension_runtime.set_configs(config.extensions.clone());
        let main_scope = initial_main_scope(
            &session_id,
            &resolved.model,
            &permission_mode,
            plan.is_active(),
            &extension_runtime.last_trigger(),
        );
        let loaded = load_session_extensions(
            &workspace,
            &config,
            store.clone(),
            session_id_shared.clone(),
            extension_runtime.clone(),
            &base_resources,
            extension_ui_slot.clone(),
            &main_scope,
        );
        let extensions = loaded.extensions;
        let resources = loaded.resources;
        let package_dirs = loaded.package_dirs;
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => match select_provider_lua(&extensions, &config, &resolved) {
                Ok(provider) => provider,
                Err(error) => {
                    // Do not leave an empty orphan session when provider
                    // construction fails (for example a missing API key).
                    let _ = store.delete(&session_id);
                    return Err(error);
                }
            },
        };
        let subagent = SubagentHost::new(SubagentContext {
            workspace: workspace.clone(),
            store: store.clone(),
            provider: provider.clone(),
            provider_name: resolved.provider.clone(),
            model: resolved.model.clone(),
            params: resolved.params.clone(),
            config: config.clone(),
            session_id: session_id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                permission_mode.clone(),
                permission_rules.clone(),
                plan.clone(),
            ),
            resources: resources.clone(),
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: Some(notifications.clone()),
            budget: budget.clone(),
            extension_definitions: extension_subagents(&extensions),
            model_info: Some(resolved.info.clone()),
            builtin_tool_names: HashSet::new(),
            #[cfg(feature = "scripting")]
            extension_hooks: extension_only_hooks(&extensions, &main_scope),
            #[cfg(feature = "scripting")]
            extension_set: extensions.as_ref().map(|host| host.current()),
        })?;
        let builtins = construct_builtins(
            &workspace,
            &config,
            &resources,
            &user_input_slot,
            &subagent,
            &mcp,
            &mcp_dirty,
            &provider,
            &resolved,
            &store,
            &session_id,
            &plan,
            &budget,
        );
        let (tools, builtin_tool_names) = assemble_tools(
            &workspace,
            extension_tools(&builtins, &extensions, &main_scope),
            &config,
        );
        let hooks = extension_hooks(&builtins, &extensions, &main_scope);
        let builtin_middlewares = builtins.middlewares();
        let extension_middlewares = extension_middlewares(&extensions, &main_scope);
        let prompt_capture = PromptCapture::new();
        let (agent, toolkit, system_prompt, middlewares) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            tools: &tools,
            extra_groups: builtins.extra_groups(),
            resources: &resources,
            hooks: hooks.clone(),
            builtin_middlewares: &builtin_middlewares,
            extension_middlewares: &extension_middlewares,
            config: &config,
            permission_mode: &permission_mode,
            permission_rules: &permission_rules,
            permission_broker: None,
            plan: &plan,
            prompt_capture: &prompt_capture,
            activated_groups: &[],
            budget: budget.as_ref(),
        });
        append_initial_entries(
            store.as_ref(),
            &session_id,
            &resolved,
            &system_prompt,
            &tool_names_from_definitions(&toolkit.active_definitions()),
        )?;
        let session = Self {
            workspace,
            config,
            catalog,
            store,
            session_id,
            session_id_shared,
            resolved,
            provider,
            provider_override,
            tools,
            builtin_tool_names,
            resources,
            toolkit,
            agent,
            hooks,
            middlewares,
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            permission_mode,
            permission_rules,
            pending_approval_rules: Arc::new(Mutex::new(Vec::new())),
            permission_broker: None,
            user_config_path,
            user_input_slot,
            extension_ui_slot,
            subagent,
            notifications,
            plan,
            builtins,
            mcp,
            mcp_dirty,
            extensions,
            extension_generation_reported: 0,
            package_dirs,
            reported_resource_errors: Vec::new(),
            prompt_capture,
            activated_groups: Vec::new(),
            budget,
            extension_runtime,
        };
        session.sync_extension_runtime_context();
        session.install_extension_event_emitter();
        session.refresh_subagent_context();
        Ok(session)
    }

    pub fn resume(workspace: impl Into<PathBuf>, session_id: &str) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, None, None, true,
        )
    }

    pub fn resume_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| std::env::var(key).ok())?;
        Self::resume_with(
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
            true,
        )
    }

    /// Resumes a session while pinning the caller-selected model (an explicit
    /// CLI `--model` or protocol request model) instead of restoring a
    /// persisted `ModelChange`.
    pub fn resume_with_provider_explicit_model(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| std::env::var(key).ok())?;
        Self::resume_with(
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
            false,
        )
    }

    /// Resumes a session from an already loaded config and a resolved model,
    /// preserving the extension-aware provider selection used by the REPL.
    pub fn resume_with_config_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, None, None, true,
        )
    }

    /// Resumes a session from an already resolved caller-selected model (for
    /// example an explicit CLI `--model`), which overrides a persisted
    /// `ModelChange`.
    pub fn resume_with_config_and_resolved_explicit_model(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, None, None, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_with(
        workspace: PathBuf,
        mut config: Config,
        catalog: ModelCatalog,
        session_id: &str,
        mut resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
        honor_persisted_model: bool,
    ) -> Result<Self, LoomError> {
        resolved.params.thinking = config::resolved_thinking(&config)?;
        let permission_mode = config::resolved_permission_mode(&config)?;
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace)?;
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let notifications = SubagentNotifications::new(store.clone());
        let loaded_session = store.load(session_id)?;
        // A persisted model change is session state and wins over the
        // configured default, unless an environment override selects the
        // model or the recorded model cannot be resolved any more.
        let env_model_override = std::env::var("LOOM_MODEL")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        if honor_persisted_model && !env_model_override {
            let persisted = loaded_session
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
                    config::resolve_model_with_env(&temp_config, &catalog, &|key| {
                        std::env::var(key).ok()
                    })
                {
                    resolved = persisted_resolved;
                    config.model = Some(resolved.model.clone());
                    // Keep the config provider in sync so later model switches
                    // resolve from the persisted provider rather than a stale one.
                    config.provider = Some(resolved.provider.clone());
                    // Preserve top-level thinking overrides and budget clamping
                    // when the persisted resolved model replaces the pre-resume one.
                    resolved.params.thinking = config::resolved_thinking(&config)?;
                }
            }
        }
        config::validate_subagent_config(&config, &catalog, &resolved.provider)?;
        let budget_config = config.subagent.resolved_budget();
        let budget = budget_config
            .as_ref()
            .map(|settings| RolloutBudget::new(settings.clone()))
            .transpose()?;
        if budget_config.is_some_and(|settings| !settings.enforce_limit) {
            notifications.set_wake_turn_limit(Some(ADVISORY_WAKE_TURN_LIMIT));
        }
        let session_id_shared = Arc::new(Mutex::new(session_id.to_string()));
        let extension_ui_slot = extension_ui_slot();
        let user_config_dir = config_dir(&workspace);
        let base_resources = Arc::new(load_resources(
            &workspace,
            &user_config_dir,
            config.trust_project,
        ));
        let mcp = Arc::new(AsyncMutex::new(McpManager::new(
            &workspace,
            &user_config_dir,
            config.trust_project,
        )?));
        let mcp_dirty = Arc::new(AtomicBool::new(false));
        // Resuming starts outside plan mode; an existing plan file still shows up
        // in the system prompt via `PlanModeState::plan_contents`.
        let plan = PlanModeState::new(&workspace, session_id);
        let extension_runtime = ExtensionRuntime::new(
            store.clone(),
            session_id_shared.clone(),
            config.extension_runtime.clone(),
        );
        extension_runtime.set_configs(config.extensions.clone());
        extension_runtime.set_last_trigger("resume");
        let main_scope = initial_main_scope(
            session_id,
            &resolved.model,
            &permission_mode,
            plan.is_active(),
            &extension_runtime.last_trigger(),
        );
        let loaded = load_session_extensions(
            &workspace,
            &config,
            store.clone(),
            session_id_shared.clone(),
            extension_runtime.clone(),
            &base_resources,
            extension_ui_slot.clone(),
            &main_scope,
        );
        let extensions = loaded.extensions;
        let resources = loaded.resources;
        let package_dirs = loaded.package_dirs;
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => select_provider_lua(&extensions, &config, &resolved)?,
        };
        let subagent = SubagentHost::new(SubagentContext {
            workspace: workspace.clone(),
            store: store.clone(),
            provider: provider.clone(),
            provider_name: resolved.provider.clone(),
            model: resolved.model.clone(),
            params: resolved.params.clone(),
            config: config.clone(),
            session_id: session_id.to_string(),
            permission_snapshot: CodingPermissionSnapshot::new(
                permission_mode.clone(),
                permission_rules.clone(),
                plan.clone(),
            ),
            resources: resources.clone(),
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: Some(notifications.clone()),
            budget: budget.clone(),
            extension_definitions: extension_subagents(&extensions),
            model_info: Some(resolved.info.clone()),
            builtin_tool_names: HashSet::new(),
            #[cfg(feature = "scripting")]
            extension_hooks: extension_only_hooks(&extensions, &main_scope),
            #[cfg(feature = "scripting")]
            extension_set: extensions.as_ref().map(|host| host.current()),
        })?;
        let builtins = construct_builtins(
            &workspace,
            &config,
            &resources,
            &user_input_slot,
            &subagent,
            &mcp,
            &mcp_dirty,
            &provider,
            &resolved,
            &store,
            session_id,
            &plan,
            &budget,
        );
        let (tools, builtin_tool_names) = assemble_tools(
            &workspace,
            extension_tools(&builtins, &extensions, &main_scope),
            &config,
        );
        let hooks = extension_hooks(&builtins, &extensions, &main_scope);
        let builtin_middlewares = builtins.middlewares();
        let extension_middlewares = extension_middlewares(&extensions, &main_scope);
        let prompt_capture = PromptCapture::new();
        let (agent, toolkit, _system_prompt, middlewares) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            tools: &tools,
            extra_groups: builtins.extra_groups(),
            resources: &resources,
            hooks: hooks.clone(),
            builtin_middlewares: &builtin_middlewares,
            extension_middlewares: &extension_middlewares,
            config: &config,
            permission_mode: &permission_mode,
            permission_rules: &permission_rules,
            permission_broker: None,
            plan: &plan,
            prompt_capture: &prompt_capture,
            activated_groups: &[],
            budget: budget.as_ref(),
        });
        let session = Self {
            workspace,
            config,
            catalog,
            store,
            session_id: session_id.to_string(),
            session_id_shared,
            resolved,
            provider,
            provider_override,
            tools,
            builtin_tool_names,
            resources,
            toolkit,
            agent,
            hooks,
            middlewares,
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            permission_mode,
            permission_rules,
            pending_approval_rules: Arc::new(Mutex::new(Vec::new())),
            permission_broker: None,
            user_config_path,
            user_input_slot,
            extension_ui_slot,
            subagent,
            notifications,
            plan,
            builtins,
            mcp,
            mcp_dirty,
            extensions,
            extension_generation_reported: 0,
            package_dirs,
            reported_resource_errors: Vec::new(),
            prompt_capture,
            activated_groups: Vec::new(),
            budget,
            extension_runtime,
        };
        session.sync_extension_runtime_context();
        session.install_extension_event_emitter();
        session.refresh_subagent_context();
        Ok(session)
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn package_manager(&self) -> Result<loom_packages::PackageManager, LoomError> {
        crate::packages::build_package_manager_for_workspace(&self.workspace, &self.config)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Shared session store backing this session (used by hosts such as the
    /// app-server to persist interactions and read transcripts).
    pub fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    /// Content-addressed blob store rooted at the workspace `.loom/blobs`.
    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        Arc::new(FileBlobStore::for_workspace(&self.workspace))
    }

    pub fn model(&self) -> &str {
        &self.resolved.model
    }

    pub fn provider_name(&self) -> &str {
        &self.resolved.provider
    }

    pub fn info(&self) -> &loom_providers::ModelInfo {
        &self.resolved.info
    }

    /// Configured thinking level name, if one was set through config or
    /// [`Self::set_thinking_level`].
    pub fn thinking_level(&self) -> Option<&str> {
        self.config.thinking.as_deref()
    }

    /// Effective thinking configuration sent on model requests.
    pub fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.resolved.params.thinking.as_ref()
    }

    /// Switch the session's thinking level, validating the level name and
    /// rebuilding the agent with the resolved (clamped) thinking budget.
    pub fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let trimmed = level.trim();
        ThinkingConfig::from_level(trimmed)?;
        self.config.thinking = Some(trimmed.to_string());
        self.resolved.params.thinking = config::resolved_thinking(&self.config)?;
        self.rebuild_current_agent();
        Ok(())
    }

    /// Per-model token totals and estimated cost for the current session path.
    pub fn cost_report(&self) -> Result<CostReport, LoomError> {
        let session = self.load_session()?;
        cost_report_for(&self.catalog, &session)
    }

    pub fn permission_mode(&self) -> &PermissionMode {
        &self.permission_mode
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<(), LoomError> {
        if !PermissionMode::BUILTIN_MODES.contains(&mode.as_str()) {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                format!("unknown permission mode: {mode}"),
            ));
        }
        self.permission_mode = mode;
        self.rebuild_current_agent();
        Ok(())
    }

    pub fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.permission_broker = broker;
        self.rebuild_current_agent();
    }

    pub fn permission_rules(&self) -> &[PermissionRule] {
        &self.permission_rules
    }

    pub fn set_user_config_path(&mut self, path: PathBuf) {
        self.user_config_path = path;
    }

    /// Point MCP config loading at an explicit user config directory and
    /// reload the manager (used by embedded hosts and tests to avoid env vars).
    pub fn set_user_config_dir(&mut self, dir: PathBuf) -> Result<(), LoomError> {
        {
            let mut manager = futures::executor::block_on(self.mcp.lock());
            manager.set_user_config_dir(dir)?;
        }
        let _ = self.rebuild_current();
        Ok(())
    }

    pub fn mcp_statuses(&self) -> Vec<McpServerStatus> {
        let manager = futures::executor::block_on(self.mcp.lock());
        manager.statuses()
    }

    /// Handle `/mcp` commands through the merged command registry and rebuild
    /// the agent when the tool set changed. A same-named external command
    /// overrides the built-in one.
    pub async fn mcp_command(&mut self, arg: &str) -> Result<String, LoomError> {
        self.run_command("mcp", arg).await
    }

    /// Append one permission rule to the user config and rebuild the policy.
    /// Duplicate rules are a no-op; the in-memory rule list is updated only
    /// after the file write succeeds.
    pub fn add_permission_rule(&mut self, rule: PermissionRule) -> Result<(), LoomError> {
        if self.permission_rules.contains(&rule) {
            return Ok(());
        }
        config::append_permission_rule(&self.user_config_path, &rule)?;
        self.permission_rules.push(rule);
        self.rebuild_current_agent();
        Ok(())
    }

    /// Drains rules recorded by the app-server's always-allow approval
    /// recorder into the in-memory permission policy, rebuilding the agent
    /// when any new rule was added.
    pub fn apply_pending_approval_rules(&mut self) -> usize {
        let rules = {
            let mut pending = self
                .pending_approval_rules
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *pending)
        };
        let mut added = 0;
        for rule in rules {
            if !self.permission_rules.contains(&rule) {
                self.permission_rules.push(rule);
                added += 1;
            }
        }
        if added > 0 {
            self.rebuild_current_agent();
        }
        added
    }

    pub(crate) fn user_config_path(&self) -> &Path {
        &self.user_config_path
    }

    pub(crate) fn pending_approval_rules(&self) -> Arc<Mutex<Vec<PermissionRule>>> {
        self.pending_approval_rules.clone()
    }

    /// Install a channel-backed broker for interactive approval prompts and
    /// return the receiver the UI answers on.
    pub fn install_interactive_broker(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<ApprovalRequest> {
        let (broker, rx) =
            ChannelPermissionBroker::new(self.store.clone(), self.session_id_shared.clone());
        self.set_permission_broker(Some(Arc::new(broker)));
        rx
    }

    pub fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        *self
            .user_input_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = broker;
    }

    /// Install the host broker used by extension custom UI. The extension
    /// adapter reads this slot at call time, so installing or clearing it
    /// affects existing extension contexts immediately.
    pub fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        *self
            .extension_ui_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = broker;
    }

    /// Install a channel-backed broker for `ask_user` prompts and return the
    /// receiver the UI answers on.
    pub fn install_interactive_user_input(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<UserInputRequest> {
        let (broker, rx) =
            ChannelUserInputBroker::new(self.store.clone(), self.session_id_shared.clone());
        self.set_user_input_broker(Some(Arc::new(broker)));
        rx
    }

    pub fn model_infos(&self) -> Vec<loom_providers::ModelInfo> {
        self.catalog.iter().cloned().collect()
    }

    pub fn set_plan_mode(&mut self, active: bool) {
        self.plan.set_active(active);
        self.extension_runtime.set_plan_mode(active);
        self.sync_extension_runtime_context();
        let _ = self.rebuild_current();
    }

    pub fn is_plan_mode(&self) -> bool {
        self.plan.is_active()
    }

    pub fn plan_path(&self) -> &Path {
        self.plan.plan_path()
    }

    pub fn plan_contents(&self) -> Option<String> {
        self.plan.plan_contents()
    }

    pub fn agent(&self) -> Agent {
        self.agent.clone()
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn resources(&self) -> &ResourceSet {
        &self.resources
    }

    pub fn resource_errors(&self) -> Vec<String> {
        self.resources
            .errors
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    pub fn toolkit(&self) -> &Toolkit {
        &self.toolkit
    }

    pub fn active_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.toolkit.active_definitions()
    }

    /// Drain extension diagnostics as formatted strings "source: message".
    /// Reports current extension set load errors once per generation, drained
    /// runtime errors, and resource load errors not yet reported.
    pub fn take_extension_errors(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        #[cfg(feature = "scripting")]
        if let Some(host) = self.extensions.clone() {
            let set = host.current();
            if set.generation() != self.extension_generation_reported {
                for error in set.load_errors() {
                    errors.push(error.to_string());
                }
                self.extension_generation_reported = set.generation();
            }
            for error in set.take_runtime_errors() {
                errors.push(error.to_string());
            }
        }
        for error in &self.resources.errors {
            let formatted = error.to_string();
            if !self.reported_resource_errors.contains(&formatted) {
                self.reported_resource_errors.push(formatted.clone());
                errors.push(formatted);
            }
        }
        errors
    }

    pub fn steering_handle(&self) -> SteerHandle {
        SteerHandle {
            agent: self.agent.clone(),
            pending: self.pending_steering.clone(),
            pending_flag: Some(self.extension_runtime.local_user_pending_flag()),
        }
    }

    pub fn load_session(&self) -> Result<Session, LoomError> {
        self.store.load(&self.session_id)
    }

    pub fn project(&self) -> Result<Vec<Message>, LoomError> {
        self.load_session()?.project()
    }

    pub fn sessions(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.store.list()
    }

    /// Install the callback invoked when a background child notification is
    /// queued as a wake input.
    pub fn set_wake_notifier(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.extension_runtime.set_waker(Some(notifier.clone()));
        self.notifications.set_waker(Some(notifier));
    }

    /// Install the sink that receives every AgentEvent emitted by a child run,
    /// paired with the child session id.
    pub fn set_child_event_sink(&self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.notifications.set_child_event_sink(sink);
    }

    /// Install the serializer that runs child message persistence plus event
    /// emission under the server's child-event lock.
    pub fn set_child_event_serializer(&self, serializer: Arc<dyn ChildEventSerializer>) {
        self.notifications.set_child_event_serializer(serializer);
    }

    /// Drain queued background-child wake inputs in delivery order.
    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        self.take_all_wake_inputs()
    }

    pub fn budget(&self) -> Option<Arc<RolloutBudget>> {
        self.budget.clone()
    }

    pub fn notifications(&self) -> &SubagentNotifications {
        &self.notifications
    }
}

impl Drop for CodingSession {
    fn drop(&mut self) {
        // Dropping the session cancels running background children and model
        // jobs instead of detaching them with no owner.
        self.extension_runtime.set_shutdown();
        self.extension_runtime.cancel_all_jobs();
        self.subagent.shutdown();
    }
}
