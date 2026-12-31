//! Coding-agent host assembly over [`loom_runtime::RuntimeSession`].
//!
//! Builds a fully configured runtime session with the coding agent's builtin
//! tools, prompt assembly, permission/plan policy, compaction/budget/media
//! middleware, MCP paths, extension host factory, subagent notifications, and
//! extension load policy.

mod approval;
mod assembly;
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

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::{ApprovalRecorder, SessionBackend};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, ModelProvider,
    PermissionBroker,
};
use loom_providers::ModelCatalog;
use loom_runtime::{ResolvedModel, RuntimeSession, RuntimeSessionBackend};

pub use approval::CodingApprovalRecorder;
pub use assembly::{CodingHostAssembly, PreparedCodingHost};
pub(crate) use assembly::{PrepareCodingHostParams, prepare_coding_host, start_host_session};
pub use contributors::{
    ExecutionAttachContext, ExecutionBackends, ExecutionContributor, HostContributor,
};
pub use extension_policy::CodingExtensionLoadPolicy;
pub use hooks::CodingSubagentValidator;
pub use loom_runtime::services::UserInputSlot;
pub use rebuild::CodingRebuildHook;
pub use state::CodingHostState;
pub(crate) use state_support::persist_plan_state_to_store;

use crate::config::Config;
use crate::session::SessionOptions as CodingSessionOptions;
use crate::session::services::{
    catalog_for_options, options_api_key_store as coding_options_api_key_store,
};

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

/// Identifies an existing session to resume and whether a persisted
/// `ModelChange` entry overrides the configured default model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeSpec {
    pub(crate) session_id: String,
    pub(crate) honor_persisted_model: bool,
}

impl ResumeSpec {
    pub fn honor_persisted(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            honor_persisted_model: true,
        }
    }

    pub fn explicit_model(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            honor_persisted_model: false,
        }
    }

    pub fn with_honor_persisted_model(mut self, honor: bool) -> Self {
        self.honor_persisted_model = honor;
        self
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
        let parts = prepare_coding_host(PrepareCodingHostParams {
            workspace,
            config,
            catalog,
            resolved,
            provider,
            options,
            resume: None,
        })?;
        parts.start()
    }

    /// Resume an existing persisted session with resolved model inputs and an
    /// optional explicit provider override.
    pub fn resume_with_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resume: ResumeSpec,
        resolved: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        options: impl Into<CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = catalog_for_options(&config, &options.session);
        let parts = prepare_coding_host(PrepareCodingHostParams {
            workspace,
            config,
            catalog,
            resolved,
            provider,
            options,
            resume: Some(resume),
        })?;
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
