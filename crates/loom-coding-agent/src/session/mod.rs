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
use loom_resources::ResourceSet;
use loom_session::{EntryKind, Session, SessionStore, SessionSummary};
use loom_subagent::{RolloutBudget, SubagentDefinition};

use crate::approval::{
    ApprovalRequest, ChannelPermissionBroker, ChannelUserInputBroker, UserInputRequest,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::builtins::BuiltinSet;
use crate::config::{self, Config, ResolvedModel};
use crate::cost::{CostReport, cost_report_for};
use crate::extension_runtime::ExtensionRuntime;
use crate::extension_ui::{ExtensionUiSlot, extension_ui_slot};
use crate::extensions::extension_only_hooks;
use crate::extensions::{
    Extensions, extension_hooks, extension_middlewares, extension_tools, initial_main_scope,
    load_session_extensions, merged_subagent_definitions, select_provider_lua,
};
use crate::mcp::{McpManager, McpServerStatus};
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::prompt_capture::PromptCapture;
use crate::session_build::{
    AgentBuild, AssembledTools, UserInputSlot, append_initial_entries, assemble_tools,
    rebuild_agent, resolve_session_settings, tool_names_from_definitions,
};
use crate::subagent::{
    ADVISORY_WAKE_TURN_LIMIT, SubagentContext, SubagentHost, SubagentNotifications,
};
use builtins::construct_builtins;

pub use crate::compaction::{ProviderSummarizer, render_transcript};
pub use crate::prompt::{build_system_prompt, build_system_prompt_sections};

pub use crate::session_build::{SESSIONS_SUBDIR, SteerHandle, config_dir, sessions_dir};
pub use services::{
    Clock, SessionEventSink, SessionOptions, SessionServices, SystemClock, session_services,
};

mod builtins;
mod construct;
mod control;
mod lifecycle;
mod metadata;
mod runtime;
pub mod services;
mod turn;

pub struct CodingSession {
    workspace: PathBuf,
    config: Config,
    catalog: ModelCatalog,
    store: Arc<dyn SessionStore>,
    services: SessionServices,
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
    package_subagents: Vec<SubagentDefinition>,
    reported_resource_errors: Vec<String>,
    prompt_capture: PromptCapture,
    activated_groups: Vec<String>,
    budget: Option<Arc<RolloutBudget>>,
    extension_runtime: ExtensionRuntime,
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
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn package_manager(&self) -> Result<loom_packages::PackageManager, LoomError> {
        let base = self.services.load_base_resources(self.config.trust_project);
        crate::packages::build_package_manager_for_workspace_with_base(
            &self.workspace,
            &self.config,
            self.services.config_dir(),
            &base,
        )
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Shared session store backing this session (used by hosts such as the
    /// app-server to persist interactions and read transcripts).
    pub fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    /// Content-addressed blob store rooted at the workspace layout blob directory.
    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        self.services.blob_store()
    }

    /// Resolved services backing this session (including injected stores).
    pub fn services(&self) -> &SessionServices {
        &self.services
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

    /// Current effective model catalog, including config overlays, virtual
    /// models, declared/effective capabilities, and pricing metadata.
    pub fn model_registry(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Alias for [`Self::model_registry`] for hosts that resolve models by
    /// catalog name.
    pub fn model_catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Effective metadata for the currently selected model.
    pub fn model_info(&self) -> &loom_providers::ModelInfo {
        &self.resolved.info
    }

    pub fn model_info_for(&self, model: &str) -> Option<&loom_providers::ModelInfo> {
        self.catalog.get(model)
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
