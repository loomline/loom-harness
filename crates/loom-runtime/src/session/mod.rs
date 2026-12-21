//! Generic host runtime session built on the foundation crates.
//!
//! A [`RuntimeSession`] owns a `loom-session` JSONL log, a `loom-core::Agent`,
//! and the host-supplied seams in [`RuntimeHooks`]. Hosts inject tools, prompt
//! assembly, permission overlays, compaction policy, providers, and optional
//! extension integration; the runtime owns turn persistence, streaming events,
//! model switching, branching, and session metadata without depending on the
//! reference coding agent or a script host.

pub mod build;
pub mod compaction;
pub mod extension;
pub mod extensions;
pub mod hooks;
pub mod mutations;
pub mod ops;
pub mod reload;
pub mod seams;
mod selection;
pub mod turn;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::{
    Agent, AgentInput, ErrorKind, HookRegistry, LoomError, Middleware, ModelProvider,
    PermissionBroker, PermissionMode, SystemPrompt, ThinkingConfig, Tool, ToolOrigin, Toolkit,
    Usage,
};
use loom_ext::extension_session::ExtensionRuntime;
use loom_policy::PermissionRule;
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::ResourceSet;
use loom_session::{
    EntryKind, ModelUsageTotals, PromptSnapshotRecord, Session, SessionStore,
    latest_prompt_snapshot, latest_usage, record_prompt_snapshot, usage_totals,
};

use crate::catalog::{ResolvedModel, resolved_thinking, try_build_catalog_with_base};
use crate::config::RuntimeConfig;
use crate::extension_ui::ExtensionUiSlot;
use crate::mcp::{McpManager, McpServerStatus};
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices};

use build::{PromptCapture, session_scope, tool_names_from_definitions};

pub use compaction::{RuntimeCompactionHandler, latest_relevant_usage};
pub use extension::{HostExtensionProvider, SessionExtensionProvider};
use hooks::PlanState;
pub use hooks::{
    BaseToolsProvider, CommandHandler, CommandHandlerFn, PlanState as SessionPlanState,
    PromptAssembler, PromptContext, ProviderPolicy, RuntimeHooks, RuntimeHooks as SessionHooks,
    SimplePlanState, ToolBuildContext,
};
pub use seams::{
    BackgroundInputHook, ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, RebuildView,
    SessionSwitchHook, ShutdownHook, ShutdownHookFn,
};
pub use turn::SteerHandle;

/// Point-in-time context usage for the active session path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub prompt_tokens: u64,
    pub context_window: u64,
}

/// Model, permission, plan, and context summary for a session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionStatus {
    pub session_id: String,
    pub model: String,
    pub provider: String,
    pub permission_mode: PermissionMode,
    pub plan_mode: bool,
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
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) session_id: String,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) toolkit: Toolkit,
    pub(crate) agent: Agent,
    pub(crate) system_prompt: SystemPrompt,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) tool_origins: HashMap<String, ToolOrigin>,
    pub(crate) hooks: HookRegistry,
    pub(crate) middlewares: Vec<Arc<dyn Middleware>>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) permission_rules: Vec<PermissionRule>,
    pub(crate) permission_broker: Option<Arc<dyn PermissionBroker>>,
    pub(crate) plan_state: Option<Arc<dyn PlanState>>,
    pub(crate) extension_provider: Option<Arc<dyn SessionExtensionProvider>>,
    pub(crate) extension_host: Option<Arc<dyn loom_ext::ExtensionRuntimeHost>>,
    pub(crate) extensions: Option<crate::extensions::SessionExtensions>,
    pub(crate) session_id_shared: Arc<Mutex<String>>,
    pub(crate) extension_ui_slot: ExtensionUiSlot,
    pub(crate) user_input_slot: Arc<Mutex<Option<Arc<dyn loom_core::UserInputBroker>>>>,
    pub(crate) child_event_sink: Arc<Mutex<Option<ChildEventSink>>>,
    pub(crate) child_event_serializer:
        Arc<Mutex<Option<Arc<dyn loom_app_server::ChildEventSerializer>>>>,
    pub(crate) extension_runtime: ExtensionRuntime,
    pub(crate) hook_config: RuntimeHooks,
    pub(crate) prompt_capture: PromptCapture,
    pub(crate) pending_steering: Arc<Mutex<Vec<AgentInput>>>,
    pub(crate) extension_errors: Vec<String>,
    pub(crate) reported_resource_errors: HashSet<String>,
    pub(crate) activated_groups: Vec<String>,
    pub(crate) mcp: Option<McpManager>,
    pub(crate) last_extension_fingerprint: Option<u64>,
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
        let resources = Arc::new(services.load_base_resources(config.trust_project));
        let store = services.session_store();
        let session = store.create()?;
        let session_id = session.id;
        let workspace = services.workspace().to_path_buf();
        let result = Self::assemble(
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            store.clone(),
            services,
            session_id.clone(),
            provider,
            hooks,
            true,
        );
        match result {
            Ok(session) => Ok(session),
            Err(error) => {
                let _ = store.delete(&session_id);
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
        let services = SessionServices::new(paths, options);
        let (config, resolved, permission_mode, permission_rules, catalog) =
            prepare_construction(&config, resolved_model, &services, &hooks)?;
        let store = services.session_store();
        let session_id = session_id.into();
        let existing = store.load(&session_id)?;
        // Validate the persisted projection before accepting the session.
        existing.project()?;
        let resources = Arc::new(services.load_base_resources(config.trust_project));
        let workspace = services.workspace().to_path_buf();
        Self::assemble(
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            store,
            services,
            session_id,
            provider,
            hooks,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        workspace: PathBuf,
        mut config: RuntimeConfig,
        catalog: ModelCatalog,
        mut resolved: ResolvedModel,
        permission_mode: PermissionMode,
        permission_rules: Vec<PermissionRule>,
        resources: Arc<ResourceSet>,
        store: Arc<dyn SessionStore>,
        services: SessionServices,
        session_id: String,
        provider: Option<Arc<dyn ModelProvider>>,
        hooks: RuntimeHooks,
        initial_entries: bool,
    ) -> Result<Self, LoomError> {
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        let extension_ui_slot = crate::extension_ui::extension_ui_slot();
        let extension_runtime = ExtensionRuntime::new(
            store.clone(),
            session_id_shared.clone(),
            config.extension_runtime.clone(),
        );
        if !initial_entries {
            extension_runtime.set_last_trigger("resume");
        }
        let initial_scope = {
            let mut scope = session_scope(
                &session_id,
                &resolved,
                &permission_mode,
                hooks
                    .plan_state
                    .as_ref()
                    .is_some_and(|plan| plan.is_active()),
            );
            scope.trigger = Some(extension_runtime.last_trigger());
            scope
        };
        let loaded = extensions::load_session_extensions(extensions::ExtensionLoadInputs {
            workspace: &workspace,
            config: &config,
            catalog: &catalog,
            services: &services,
            store: store.clone(),
            session_id: session_id.clone(),
            session_id_shared: session_id_shared.clone(),
            extension_runtime: &extension_runtime,
            extension_ui_slot: &extension_ui_slot,
            resources,
            scope: initial_scope.clone(),
            hooks: &hooks,
        })?;
        let resources = loaded.resources;
        let extension_host = loaded.host;
        let extensions = loaded.extensions;
        let extension_provider = loaded.provider;
        if let Some(extension_provider) = &extension_provider {
            extension_provider.update_scope(&initial_scope);
        }
        let mut selection_hooks = hooks.hooks.clone();
        if let Some(provider) = &extension_provider {
            for hook in provider.hooks().hooks() {
                selection_hooks.add(Arc::clone(hook));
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
            Some(extension_runtime.last_trigger()),
            hooks.env_keys.as_ref().map(|keys| keys.base_url.as_str()),
            &env,
        )?;
        let selected_scope = {
            let mut scope = session_scope(
                &session_id,
                &resolved,
                &permission_mode,
                hooks
                    .plan_state
                    .as_ref()
                    .is_some_and(|plan| plan.is_active()),
            );
            scope.trigger = Some(extension_runtime.last_trigger());
            scope
        };
        if let Some(extension_provider) = &extension_provider {
            extension_provider.update_scope(&selected_scope);
        }
        if let Some(validator) = &hooks.model_config_validator {
            validator.validate(&config, &catalog, &resolved)?;
        }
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
                extension_provider.as_ref(),
                &hooks,
            )?,
        };
        let mcp = match services.mcp_config().filter(|config| config.has_sources()) {
            Some(config) => Some(McpManager::new_with_oauth_store(
                config.clone(),
                services.mcp_oauth_store(),
            )?),
            None => None,
        };
        let agent = Agent::builder(Arc::clone(&provider), resolved.model.clone()).build();
        let permission_broker = hooks.permission_broker.clone();
        let plan_state = hooks.plan_state.clone();
        let hook_config = hooks;
        let user_input_slot = services.user_input_slot().unwrap_or_default();
        let mut session = Self {
            workspace,
            config,
            catalog,
            resolved,
            provider,
            provider_override,
            services,
            store,
            session_id,
            resources,
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            agent,
            system_prompt: SystemPrompt::default(),
            tools: Vec::new(),
            tool_origins: HashMap::new(),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            permission_mode,
            permission_rules,
            permission_broker,
            plan_state,
            extension_provider,
            extension_host,
            extensions,
            session_id_shared,
            extension_ui_slot,
            user_input_slot,
            child_event_sink: Arc::new(Mutex::new(None)),
            child_event_serializer: Arc::new(Mutex::new(None)),
            extension_runtime,
            hook_config,
            prompt_capture: PromptCapture::new(),
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            extension_errors: Vec::new(),
            reported_resource_errors: HashSet::new(),
            activated_groups: Vec::new(),
            mcp,
            last_extension_fingerprint,
            shutdown_called: false,
        };
        session.rebuild_agent()?;
        if initial_entries {
            let definitions = session.toolkit.active_definitions();
            append_initial_entries(
                session.store.as_ref(),
                &session.session_id,
                &session.resolved,
                &session.system_prompt,
                &tool_names_from_definitions(&definitions),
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

    pub fn model_catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    pub fn model_infos(&self) -> Vec<ModelInfo> {
        self.catalog.iter().cloned().collect()
    }

    pub fn model_info_for(&self, model: &str) -> Option<&ModelInfo> {
        self.catalog.get(model)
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

    pub fn permission_rules(&self) -> &[PermissionRule] {
        &self.permission_rules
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

    pub fn extension_provider(&self) -> Option<Arc<dyn SessionExtensionProvider>> {
        self.extension_provider.clone()
    }

    pub fn active_tool_definitions(&self) -> Vec<loom_core::ToolDefinition> {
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

    pub fn context_usage(&self) -> Result<Option<ContextUsage>, LoomError> {
        let session = self.load_session()?;
        let Some(usage) = latest_usage(&session)? else {
            return Ok(None);
        };
        Ok(Some(ContextUsage {
            prompt_tokens: usage.prompt_tokens(),
            context_window: self.resolved.info.effective.context_window as u64,
        }))
    }

    pub fn status(&self) -> Result<SessionStatus, LoomError> {
        Ok(SessionStatus {
            session_id: self.session_id.clone(),
            model: self.resolved.model.clone(),
            provider: self.resolved.provider.clone(),
            permission_mode: self.permission_mode.clone(),
            plan_mode: self
                .plan_state
                .as_ref()
                .is_some_and(|plan| plan.is_active()),
            context_usage: self.context_usage()?,
        })
    }

    /// Configured MCP manager, or `None` when the host supplied no MCP config.
    pub fn mcp_manager(&self) -> Option<&McpManager> {
        self.mcp.as_ref()
    }

    /// Current MCP server statuses; empty when MCP is not configured.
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
        if let Some(mcp) = &mut self.mcp {
            mcp.shutdown();
        }
        if let Some(hook) = &self.hook_config.background_input_hook {
            hook.shutdown();
        }
        if let Some(hook) = &self.hook_config.shutdown_hook {
            hook.shutdown();
        }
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

fn prepare_construction(
    config: &RuntimeConfig,
    mut resolved: ResolvedModel,
    services: &SessionServices,
    hooks: &RuntimeHooks,
) -> Result<PreparedConstruction, LoomError> {
    let catalog = try_build_catalog_with_base(config, services.base_model_catalog().clone())?;
    resolved.params.thinking = resolved_thinking(config)?;
    let default_mode = hooks
        .default_permission_mode
        .as_deref()
        .unwrap_or(PermissionMode::DEFAULT)
        .trim();
    if config.permission_mode.is_none() && !PermissionMode::BUILTIN_MODES.contains(&default_mode) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown permission mode: {default_mode}"),
        ));
    }
    let permission_mode = config.resolved_permission_mode(default_mode)?;
    let permission_rules = config.permission_rules()?;
    Ok((
        config.clone(),
        resolved,
        permission_mode,
        permission_rules,
        catalog,
    ))
}

pub(crate) fn append_initial_entries(
    store: &dyn SessionStore,
    session_id: &str,
    resolved: &ResolvedModel,
    system_prompt: &SystemPrompt,
    tools: &[String],
) -> Result<(), LoomError> {
    store.append(
        session_id,
        EntryKind::ModelChange {
            model: resolved.model.clone(),
            provider: Some(resolved.provider.clone()),
        },
    )?;
    record_prompt_snapshot(
        store,
        session_id,
        &system_prompt.render(),
        &system_prompt.sections,
        tools,
    )?;
    Ok(())
}
