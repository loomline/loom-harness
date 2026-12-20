use super::services::{catalog_for_options, options_api_key_store};
use super::*;

impl CodingSession {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        Self::create_with(
            workspace,
            config,
            catalog,
            resolved,
            None,
            None,
            SessionOptions::default(),
        )
    }

    /// Builds a session backed by explicit or default services. The provider
    /// is caller-supplied so embedded hosts can avoid environment lookups.
    pub fn new_with_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::create_with(
            workspace,
            config,
            catalog,
            resolved,
            Some(provider.clone()),
            Some(provider),
            options,
        )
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
            SessionOptions::default(),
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
        Self::new_with_provider_and_resolved_and_options(
            workspace,
            config,
            resolved,
            provider,
            SessionOptions::default(),
        )
    }

    /// Resolved-provider variant with injected session services.
    pub fn new_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let catalog = catalog_for_options(&config, &options);
        Self::create_with(
            workspace.into(),
            config,
            catalog,
            resolved,
            Some(provider.clone()),
            Some(provider),
            options,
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
        Self::resume_with_provider_and_resolved_and_options(
            workspace,
            config,
            session_id,
            resolved,
            provider,
            honor_persisted_model,
            SessionOptions::default(),
        )
    }

    /// Resumes with an already resolved model, explicit provider, and session
    /// services.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        honor_persisted_model: bool,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let catalog = catalog_for_options(&config, &options);
        Self::resume_with(
            workspace.into(),
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
            honor_persisted_model,
            options,
        )
    }

    /// Builds a session from an already loaded config and a resolved model,
    /// preserving the extension-aware provider selection used by the REPL.
    pub fn new_with_config_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        Self::new_with_config_and_resolved_and_options(
            workspace,
            config,
            resolved,
            SessionOptions::default(),
        )
    }

    /// Resolved-model variant with injected session services.
    pub fn new_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = catalog_for_options(&config, &options);
        Self::create_with(workspace, config, catalog, resolved, None, None, options)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_with(
        workspace: PathBuf,
        mut config: Config,
        catalog: ModelCatalog,
        mut resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        resolved.params.thinking = config::resolved_thinking(&config)?;
        let permission_mode = config::resolved_permission_mode(&config)?;
        let budget_config = config.subagent.resolved_budget();
        let budget = budget_config
            .as_ref()
            .map(|settings| RolloutBudget::new(settings.clone()))
            .transpose()?;
        let services = SessionServices::new(workspace.clone(), options);
        let api_key_store = services.api_key_store();
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace, &services)?;
        let store = services.session_store();
        let notifications = SubagentNotifications::new(store.clone());
        if budget_config.is_some_and(|settings| !settings.enforce_limit) {
            notifications.set_wake_turn_limit(Some(ADVISORY_WAKE_TURN_LIMIT));
        }
        let session = store.create()?;
        let session_id = session.id;
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        let extension_ui_slot = extension_ui_slot();
        let user_config_dir = services.config_dir().to_path_buf();
        let base_resources = Arc::new(services.load_base_resources(config.trust_project));
        let mcp = Arc::new(AsyncMutex::new(McpManager::new_with_oauth_store(
            &workspace,
            &user_config_dir,
            config.trust_project,
            services.mcp_oauth_store(),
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
        let extension_host_factory = services.extension_host_factory_for(&config);
        let loaded = match load_session_extensions(
            &workspace,
            &config,
            &user_config_dir,
            store.clone(),
            session_id_shared.clone(),
            extension_runtime.clone(),
            &base_resources,
            extension_ui_slot.clone(),
            &main_scope,
            &catalog,
            extension_host_factory.as_ref(),
            services.use_bundled_goal_for(&config),
        ) {
            Ok(loaded) => loaded,
            Err(error) => {
                let _ = store.delete(&session_id);
                return Err(error);
            }
        };
        let extensions = loaded.extensions;
        let resources = loaded.resources;
        let package_dirs = loaded.package_dirs;
        let package_subagents = loaded.package_subagents;
        let initial_hooks = extension_only_hooks(&extensions, &main_scope);
        services.set_header_hooks(&initial_hooks);
        let selection_trigger = Some(extension_runtime.last_trigger());
        if let Err(error) = config::apply_selection_hooks_sync(
            &initial_hooks,
            &catalog,
            &mut config,
            &mut resolved,
            selection_trigger,
            &|key| api_key_store.get(key),
        ) {
            let _ = store.delete(&session_id);
            return Err(error);
        }
        let main_scope = initial_main_scope(
            &session_id,
            &resolved.model,
            &permission_mode,
            plan.is_active(),
            &extension_runtime.last_trigger(),
        );
        if let Err(error) = config::validate_subagent_config(&config, &catalog, &resolved.provider)
        {
            let _ = store.delete(&session_id);
            return Err(error);
        }
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => match select_provider_lua(
                &extensions,
                &config,
                &resolved,
                api_key_store.as_ref(),
                Some(services.header_hook()),
            ) {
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
            services: Some(services.clone()),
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
            extension_definitions: merged_subagent_definitions(&extensions, &package_subagents),
            model_info: Some(resolved.info.clone()),
            builtin_tool_names: HashSet::new(),
            extension_hooks: extension_only_hooks(&extensions, &main_scope),
            extension_set: extensions.clone(),
        })?;
        subagent.set_nested_runtime(extension_runtime.clone());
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
            &services,
        );
        let AssembledTools {
            tools,
            tool_origins,
            builtin_tool_names,
        } = assemble_tools(
            &workspace,
            extension_tools(&builtins, &extensions, &main_scope),
            &config,
        );
        let hooks = extension_hooks(&builtins, &extensions, &main_scope);
        services.set_header_hooks(&hooks);
        let builtin_middlewares = builtins.middlewares();
        let extension_middlewares = extension_middlewares(&extensions, &main_scope);
        let prompt_capture = PromptCapture::new();
        let blob_store = services.blob_store();
        let (agent, toolkit, system_prompt, middlewares) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            tools: &tools,
            tool_origins: &tool_origins,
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
            blob_store: &blob_store,
            config_dir: services.config_dir(),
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
            services,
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
            package_subagents,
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
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            None,
            None,
            true,
            SessionOptions::default(),
        )
    }

    /// Resumes a session with injected services, resolving the model from the
    /// supplied config and environment.
    pub fn resume_with_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            config::resolve_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, None, None, true, options,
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
            SessionOptions::default(),
        )
    }

    /// Resumes a session with an explicit provider and injected services.
    pub fn resume_with_provider_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::resume_with(
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
            true,
            options,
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
            SessionOptions::default(),
        )
    }

    /// Resumes a session pinned to a caller-selected model with injected
    /// session services.
    pub fn resume_with_provider_explicit_model_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::resume_with(
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
            false,
            options,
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
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            None,
            None,
            true,
            SessionOptions::default(),
        )
    }

    /// Resolves-model variant with injected round-trip services.
    pub fn resume_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = catalog_for_options(&config, &options);
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, None, None, true, options,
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
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            None,
            None,
            false,
            SessionOptions::default(),
        )
    }

    /// Resumes a session from a caller-selected resolved model with injected
    /// session services.
    pub fn resume_with_config_and_resolved_explicit_model_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = catalog_for_options(&config, &options);
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, None, None, false, options,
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
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        resolved.params.thinking = config::resolved_thinking(&config)?;
        let permission_mode = config::resolved_permission_mode(&config)?;
        let services = SessionServices::new(workspace.clone(), options);
        let api_key_store = services.api_key_store();
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace, &services)?;
        let store = services.session_store();
        let notifications = SubagentNotifications::new(store.clone());
        let loaded_session = store.load(session_id)?;
        // A persisted model change is session state and wins over the
        // configured default, unless an environment override selects the
        // model or the recorded model cannot be resolved any more.
        let env_model_override = api_key_store
            .get("LOOM_MODEL")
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
                    resolved.params.thinking = config::resolved_thinking(&config)?;
                }
            }
        }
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
        let user_config_dir = services.config_dir().to_path_buf();
        let base_resources = Arc::new(services.load_base_resources(config.trust_project));
        let mcp = Arc::new(AsyncMutex::new(McpManager::new_with_oauth_store(
            &workspace,
            &user_config_dir,
            config.trust_project,
            services.mcp_oauth_store(),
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
        let extension_host_factory = services.extension_host_factory_for(&config);
        let loaded = load_session_extensions(
            &workspace,
            &config,
            &user_config_dir,
            store.clone(),
            session_id_shared.clone(),
            extension_runtime.clone(),
            &base_resources,
            extension_ui_slot.clone(),
            &main_scope,
            &catalog,
            extension_host_factory.as_ref(),
            services.use_bundled_goal_for(&config),
        )?;
        let extensions = loaded.extensions;
        let resources = loaded.resources;
        let package_dirs = loaded.package_dirs;
        let package_subagents = loaded.package_subagents;
        let initial_hooks = extension_only_hooks(&extensions, &main_scope);
        services.set_header_hooks(&initial_hooks);
        config::apply_selection_hooks_sync(
            &initial_hooks,
            &catalog,
            &mut config,
            &mut resolved,
            Some(extension_runtime.last_trigger()),
            &|key| api_key_store.get(key),
        )?;
        let main_scope = initial_main_scope(
            session_id,
            &resolved.model,
            &permission_mode,
            plan.is_active(),
            &extension_runtime.last_trigger(),
        );
        config::validate_subagent_config(&config, &catalog, &resolved.provider)?;
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => select_provider_lua(
                &extensions,
                &config,
                &resolved,
                api_key_store.as_ref(),
                Some(services.header_hook()),
            )?,
        };
        let subagent = SubagentHost::new(SubagentContext {
            workspace: workspace.clone(),
            services: Some(services.clone()),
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
            extension_definitions: merged_subagent_definitions(&extensions, &package_subagents),
            model_info: Some(resolved.info.clone()),
            builtin_tool_names: HashSet::new(),
            extension_hooks: extension_only_hooks(&extensions, &main_scope),
            extension_set: extensions.clone(),
        })?;
        subagent.set_nested_runtime(extension_runtime.clone());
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
            &services,
        );
        let AssembledTools {
            tools,
            tool_origins,
            builtin_tool_names,
        } = assemble_tools(
            &workspace,
            extension_tools(&builtins, &extensions, &main_scope),
            &config,
        );
        let hooks = extension_hooks(&builtins, &extensions, &main_scope);
        services.set_header_hooks(&hooks);
        let builtin_middlewares = builtins.middlewares();
        let extension_middlewares = extension_middlewares(&extensions, &main_scope);
        let prompt_capture = PromptCapture::new();
        let blob_store = services.blob_store();
        let (agent, toolkit, _system_prompt, middlewares) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            tools: &tools,
            tool_origins: &tool_origins,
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
            blob_store: &blob_store,
            config_dir: services.config_dir(),
        });
        let session = Self {
            workspace,
            config,
            catalog,
            store,
            services,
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
            package_subagents,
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
}
