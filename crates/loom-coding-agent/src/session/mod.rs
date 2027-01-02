use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::{ChildEventSerializer, WakeInput};
use loom_artifacts::BlobStore;
use loom_core::{
    Agent, AgentEvent, LoomError, PermissionBroker, PermissionMode, ThinkingConfig, Tool,
    ToolDefinition, Toolkit, UserInputBroker,
};
use loom_policy::PermissionRule;
use loom_providers::ModelCatalog;
use loom_resources::ResourceSet;
use loom_session::{Session, SessionStore, SessionSummary};
use loom_subagent::RolloutBudget;

use crate::approval::{
    ApprovalRequest, ChannelPermissionBroker, ChannelUserInputBroker, UserInputRequest,
};
use crate::config::{self, Config, ResolvedModel};
use crate::cost::{CostReport, cost_report_for_provider};
use crate::host::CodingHostSession;
use crate::mcp::McpServerStatus;
use crate::subagent::SubagentNotifications;

pub use crate::compaction::{ProviderSummarizer, render_transcript};
pub use crate::host::{
    ExecutionAttachContext, ExecutionBackends, ExecutionContributor, HostContributor,
};
pub use crate::prompt::{build_system_prompt, build_system_prompt_sections};
pub use crate::session_build::{SESSIONS_SUBDIR, config_dir, sessions_dir};
pub use construct::CodingSessionBuilder;
pub use loom_runtime::session::SteerHandle;
pub use services::{
    Clock, ExtensionHostOption, SessionEventSink, SessionOptions, SessionServices, SystemClock,
    session_services,
};

mod construct;
mod lifecycle;
mod metadata;
mod runtime;
pub mod services;
mod turn;

/// Coding host session wrapper: generic runtime persistence, turns, and
/// extension lifecycle with coding-agent tools, prompt, permissions, and
/// subagent/background policy supplied through runtime hooks.
pub struct CodingSession {
    host: CodingHostSession,
    /// Mirror of the coding config for the `&Config` accessor; refreshed
    /// after every mutating host call that can rebuild runtime state.
    config: Config,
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
    let mut runtime = config.runtime_config();
    let resolved = loom_runtime::resolve_requested_model(
        &mut runtime,
        catalog,
        &loom_runtime::EnvKeys::new("LOOM_MODEL", "LOOM_PROVIDER", "LOOM_BASE_URL"),
        crate::config::DEFAULT_MODEL,
        requested_model,
        env,
    )?;
    config.model = runtime.model;
    if runtime.provider != config.provider {
        config.provider = runtime.provider;
    }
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
    pub(super) fn from_host(host: CodingHostSession) -> Self {
        let config = host.state().config();
        Self { host, config }
    }

    /// Refresh the config accessor mirror from the shared host state after a
    /// runtime rebuild or extension/model mutation.
    pub(crate) fn sync_config(&mut self) {
        self.config = self.host.state().config();
    }

    pub(crate) fn runtime_backend(&self) -> &loom_runtime::RuntimeSessionBackend {
        self.host.backend()
    }

    pub(crate) fn runtime_backend_mut(&mut self) -> &mut loom_runtime::RuntimeSessionBackend {
        self.host.backend_mut()
    }

    /// Apply always-allow rules queued by the approval recorder, returning an
    /// error when the runtime rebuild rejects them.
    pub(crate) fn apply_pending_approvals_checked(&mut self) -> Result<(), LoomError> {
        let result = self.host.apply_pending_approval_rules();
        self.sync_config();
        result.map(|_| ())
    }

    pub fn workspace(&self) -> &Path {
        self.host.session().workspace()
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn package_manager(&self) -> Result<loom_packages::PackageManager, LoomError> {
        let state = self.host.state();
        let config = state.config();
        let base = state.services().load_base_resources_for_config(&config);
        crate::packages::build_package_manager_for_workspace_with_base(
            self.workspace(),
            &config,
            state.services().config_dir(),
            &base,
        )
    }

    pub fn session_id(&self) -> &str {
        self.host.session().session_id()
    }

    pub fn subagent_host(&self) -> &crate::subagent::SubagentHost {
        self.host.state().subagent()
    }

    pub fn task_registry(&self) -> &Arc<loom_tasks::TaskRegistry> {
        self.host.state().task_registry()
    }

    /// Runs async and sync shutdown hooks in reverse registration order under
    /// the configured per-hook timeout. Idempotent and safe to combine with
    /// `Drop`.
    pub async fn shutdown_async(&self) {
        self.host.shutdown_async().await;
    }

    pub fn profile(&self) -> Option<loom_subagent::SubagentDefinition> {
        self.host.state().profile()
    }

    /// Apply a resolved main-agent profile definition (prompt, tools,
    /// disallowed_tools, read_only, thought_level, narrowing-only
    /// permission_mode, model, and color metadata) to this live session.
    pub fn apply_profile(
        &mut self,
        profile: &loom_subagent::SubagentDefinition,
        override_model: bool,
    ) -> Result<(), LoomError> {
        self.host.state().set_profile(Some(profile.clone()));
        if override_model && let Some(model_spec) = profile.model.as_deref() {
            let runtime = self.config.runtime_config();
            let catalog = self.model_catalog();
            let (prefixed_provider, bare_model) =
                loom_runtime::split_model_reference(&runtime, catalog, model_spec);
            let exists = match prefixed_provider.as_deref() {
                Some(provider) => loom_runtime::lookup_model_for_provider(
                    &runtime,
                    catalog,
                    provider,
                    &bare_model,
                )
                .is_some(),
                None => catalog.get(&bare_model).is_some(),
            };
            if exists {
                self.host.session_mut().switch_model(model_spec)?;
            }
        }
        if let Some(level) = profile.thought_level.as_deref() {
            self.host.session_mut().set_thinking_level(level)?;
        }
        if let Some(requested_mode) = &profile.permission_mode {
            let current = self.permission_mode();
            if crate::permission::mode_restrictiveness(requested_mode)
                > crate::permission::mode_restrictiveness(current)
            {
                self.host
                    .session_mut()
                    .set_permission_mode(requested_mode.clone())?;
            }
        }
        self.host.session_mut().rebuild_agent()?;
        self.sync_config();
        Ok(())
    }

    pub(crate) fn model_switch_slot(&self) -> loom_core::ModelSwitchSlot {
        self.host.session().model_switch_slot()
    }

    pub(crate) fn provider_override(&self) -> Option<Arc<dyn loom_core::ModelProvider>> {
        self.host.state().provider_override()
    }

    /// Shared session store backing this session (used by hosts such as the
    /// app-server to persist interactions and read transcripts).
    pub fn store(&self) -> Arc<dyn SessionStore> {
        self.host.session().store()
    }

    /// Content-addressed blob store rooted at the workspace layout blob directory.
    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        self.host.state().services().blob_store()
    }

    /// Resolved services backing this session (including injected stores).
    pub fn services(&self) -> &SessionServices {
        self.host.state().services()
    }

    pub fn model(&self) -> &str {
        self.host.session().model()
    }

    pub fn provider_name(&self) -> &str {
        self.host.session().provider_name()
    }

    /// Name reported by the currently bound [`ModelProvider`] implementation
    /// (for example `"unconfigured"` when running without credentials).
    pub fn active_provider_name(&self) -> &str {
        self.host.session().active_provider_name()
    }

    pub fn info(&self) -> &loom_providers::ModelInfo {
        self.host.session().info()
    }

    /// Configured thinking level name, if one was set through config or
    /// [`Self::set_thinking_level`].
    pub fn thinking_level(&self) -> Option<&str> {
        self.host.session().thinking_level()
    }

    /// Effective thinking configuration sent on model requests.
    pub fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.host.session().thinking_config()
    }

    /// Switch the session's thinking level, validating the level name and
    /// rebuilding the agent with the resolved (clamped) thinking budget.
    pub fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let result = self.host.session_mut().set_thinking_level(level);
        self.sync_config();
        result
    }

    /// Per-model token totals and estimated cost for the current session path.
    pub fn cost_report(&self) -> Result<CostReport, LoomError> {
        let session = self.load_session()?;
        cost_report_for_provider(
            self.host.session().model_catalog(),
            Some(self.host.session().provider_name()),
            &session,
        )
    }

    pub fn permission_mode(&self) -> &PermissionMode {
        self.host.session().permission_mode()
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<(), LoomError> {
        if !PermissionMode::BUILTIN_MODES.contains(&mode.as_str()) {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                format!("unknown permission mode: {mode}"),
            ));
        }
        let result = self.host.session_mut().set_permission_mode(mode);
        self.sync_config();
        result
    }

    pub fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        if let Err(error) = self.host.session_mut().set_permission_broker(broker) {
            tracing::warn!(error = %error, "failed to apply permission broker");
        }
        self.sync_config();
    }

    pub fn permission_rules(&self) -> Vec<PermissionRule> {
        self.host.session().permission_rules()
    }

    pub(crate) fn plan_state(&self) -> crate::permission::PlanModeState {
        self.host.state().plan()
    }

    pub(crate) fn protected_paths(&self) -> Vec<String> {
        crate::permission::coding_protected_paths(Some(self.services().config_dir()))
    }

    pub(crate) fn live_permission_source(&self) -> Option<loom_runtime::LivePermissionSource> {
        self.host.state().live_permission_source()
    }

    pub fn set_user_config_path(&mut self, path: PathBuf) {
        self.host.state().set_user_config_path(path);
    }

    /// Point MCP config loading at an explicit user config directory and
    /// reload the manager (used by embedded hosts and tests to avoid env vars).
    pub fn set_user_config_dir(&mut self, dir: PathBuf) -> Result<(), LoomError> {
        let path = crate::mcp::user_mcp_config_path(&dir);
        let result = self.host.session_mut().set_mcp_user_config_path(Some(path));
        self.sync_config();
        result.map(|_| ())
    }

    pub fn mcp_statuses(&self) -> Vec<McpServerStatus> {
        self.host.session().mcp_statuses()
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
        let result = self.host.add_permission_rule(rule);
        self.sync_config();
        result
    }

    /// Drains rules recorded by the app-server's always-allow approval
    /// recorder into the in-memory permission policy, rebuilding the agent
    /// when any new rule was added.
    pub fn apply_pending_approval_rules(&mut self) -> usize {
        let added = match self.host.apply_pending_approval_rules() {
            Ok(added) => added,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "failed to apply pending approval rules"
                );
                0
            }
        };
        self.sync_config();
        added
    }

    #[cfg(test)]
    pub(crate) fn pending_approval_rules(&self) -> Arc<std::sync::Mutex<Vec<PermissionRule>>> {
        self.host.state().pending_approval_rules()
    }

    /// Install a channel-backed broker for interactive approval prompts and
    /// return the receiver the UI answers on.
    pub fn install_interactive_broker(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<ApprovalRequest> {
        let (broker, rx) = ChannelPermissionBroker::new(
            self.host.session().store(),
            self.host.session().session_id_shared(),
        );
        self.set_permission_broker(Some(Arc::new(broker)));
        rx
    }

    pub fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.host.session_mut().set_user_input_broker(broker);
    }

    /// Install the host broker used by extension custom UI. The extension
    /// adapter reads this slot at call time, so installing or clearing it
    /// affects existing extension contexts immediately.
    pub fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        self.host.session_mut().set_extension_ui_broker(broker);
    }

    /// Install a channel-backed broker for `ask_user` prompts and return the
    /// receiver the UI answers on.
    pub fn install_interactive_user_input(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<UserInputRequest> {
        let (broker, rx) = ChannelUserInputBroker::new(
            self.host.session().store(),
            self.host.session().session_id_shared(),
        );
        self.set_user_input_broker(Some(Arc::new(broker)));
        rx
    }

    pub fn model_infos(&self) -> Vec<loom_providers::ModelInfo> {
        self.host.session().model_infos()
    }

    /// Current effective model catalog, including config overlays, virtual
    /// models, declared/effective capabilities, and pricing metadata.
    pub fn model_registry(&self) -> &ModelCatalog {
        self.host.session().model_catalog()
    }

    /// Alias for [`Self::model_registry`] for hosts that resolve models by
    /// catalog name.
    pub fn model_catalog(&self) -> &ModelCatalog {
        self.host.session().model_catalog()
    }

    /// Effective metadata for the currently selected model.
    pub fn model_info(&self) -> &loom_providers::ModelInfo {
        self.host.session().model_info()
    }

    pub fn model_info_for(&self, model: &str) -> Option<&loom_providers::ModelInfo> {
        self.host.session().model_info_for(model)
    }

    pub fn set_plan_mode(&mut self, active: bool) {
        let session_id = self.host.session().session_id().to_string();
        let store = self.host.session().store();
        let plan = self.host.state().plan_ref();
        plan.set_active(active);
        if let Some(composite) = self.host.session().composite_host().cloned()
            && composite
                .metadata()
                .find_rpc_method("ext/plan/toggle")
                .is_some()
        {
            let scope = self.host.session().main_scope();
            let params = serde_json::json!({ "active": active });
            let cancel = loom_core::CancellationToken::new();
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    let res = tokio::task::block_in_place(|| {
                        handle.block_on(composite.invoke_extension_rpc(
                            "ext/plan/toggle",
                            params,
                            scope,
                            cancel,
                        ))
                    });
                    if let Err(err) = res {
                        tracing::debug!(error = %err, "ext/plan/toggle RPC failed during set_plan_mode");
                        crate::host::persist_plan_state_to_store(store.as_ref(), &session_id, plan);
                    }
                }
                Ok(handle) => {
                    crate::host::persist_plan_state_to_store(store.as_ref(), &session_id, plan);
                    // On CurrentThread runtimes, defer UI sync without letting a
                    // stale task mutate plan state after a synchronous session
                    // switch or subsequent `set_plan_mode` call.
                    let expected_plan_path = plan.plan_path().to_path_buf();
                    let live_plan = plan.clone();
                    handle.spawn(async move {
                        if live_plan.plan_path() != expected_plan_path {
                            return;
                        }
                        let live_params = serde_json::json!({ "active": live_plan.is_active() });
                        if let Err(err) = composite
                            .invoke_extension_rpc("ext/plan/toggle", live_params, scope, cancel)
                            .await
                        {
                            tracing::debug!(error = %err, "ext/plan/toggle RPC failed during set_plan_mode");
                        }
                    });
                }
                Err(_) => {
                    let res = futures::executor::block_on(composite.invoke_extension_rpc(
                        "ext/plan/toggle",
                        params,
                        scope,
                        cancel,
                    ));
                    if let Err(err) = res {
                        tracing::debug!(error = %err, "ext/plan/toggle RPC failed during set_plan_mode");
                        crate::host::persist_plan_state_to_store(store.as_ref(), &session_id, plan);
                    }
                }
            }
        } else {
            crate::host::persist_plan_state_to_store(store.as_ref(), &session_id, plan);
        }
        self.sync_config();
    }

    pub fn is_plan_mode(&self) -> bool {
        self.host.state().plan_ref().is_active()
    }

    pub fn plan_path(&self) -> PathBuf {
        self.host.state().plan_ref().plan_path()
    }

    pub fn plan_contents(&self) -> Option<String> {
        self.host.state().plan_ref().plan_contents()
    }

    pub fn agent(&self) -> Agent {
        self.host.session().agent()
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        self.host.session().tools()
    }

    pub fn resources(&self) -> &ResourceSet {
        self.host.session().resources()
    }

    pub fn resource_errors(&self) -> Vec<String> {
        self.host
            .session()
            .resources()
            .errors
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    pub fn toolkit(&self) -> &Toolkit {
        self.host.session().toolkit()
    }

    pub fn active_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.host.session().active_tool_definitions()
    }

    /// Drain extension diagnostics as formatted strings "source: message".
    /// Reports current extension set load errors once per generation, drained
    /// runtime errors, and resource load errors not yet reported.
    pub fn take_extension_errors(&mut self) -> Vec<String> {
        self.host.session_mut().take_extension_errors()
    }

    pub fn steering_handle(&self) -> SteerHandle {
        self.host.session().steering_handle()
    }

    pub fn prepare_turn_steering(&self) -> SteerHandle {
        self.host.session().prepare_turn_steering()
    }

    pub fn load_session(&self) -> Result<Session, LoomError> {
        self.host.session().load_session()
    }

    pub fn project(&self) -> Result<Vec<loom_core::Message>, LoomError> {
        self.host.session().project()
    }

    pub fn sessions(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.host.session().store().list()
    }

    /// Install the callback invoked when a background child notification is
    /// queued as a wake input.
    pub fn set_wake_notifier(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.host.set_wake_notifier(notifier);
    }

    /// Install the sink that receives every AgentEvent emitted by a child run,
    /// paired with the child session id.
    pub fn set_child_event_sink(&self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.host.set_child_event_sink(sink);
    }

    /// Install the serializer that runs child message persistence plus event
    /// emission under the server's child-event lock.
    pub fn set_child_event_serializer(&self, serializer: Arc<dyn ChildEventSerializer>) {
        self.host.set_child_event_serializer(serializer);
    }

    /// Drain queued background-child wake inputs in delivery order.
    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        self.host.session().take_wake_inputs()
    }

    pub fn budget(&self) -> Option<Arc<RolloutBudget>> {
        self.host.state().budget()
    }

    pub fn notifications(&self) -> &SubagentNotifications {
        self.host.state().notifications()
    }
}
