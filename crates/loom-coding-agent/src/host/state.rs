//! Host-owned state shared by the coding runtime-session seams.
//!
//! The state holds the coding-agent pieces that are not part of a generic
//! [`RuntimeSession`]: the coding config mirror, services, plan state,
//! subagent host and notifications, approval queue, bundled-goal flag, and
//! bindings to the live extension runtime once the session exists. Hooks and
//! command handlers share clones of this handle.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use loom_core::{
    HookRegistry, LoomError, Middleware, MiddlewareRegistry, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, PermissionMode,
};
use loom_ext::abi::ExtensionContributionSet;
use loom_ext_host::CompositeExtensionHost;
use loom_policy::PermissionRule;
use loom_providers::ModelCapabilities;
use loom_runtime::RuntimeExtensionController;
use loom_runtime::catalog::ResolvedModel;
use loom_runtime::config::RuntimeConfig;
use loom_session::SessionStore;
use loom_subagent::{RolloutBudget, SubagentDefinition};

use crate::builtin_policy::BuiltinDisableSet;
use crate::config::Config;
use crate::context_files::ContextPromptHook;
use crate::permission::PlanModeState;
use crate::session::SessionServices;
use crate::subagent::{SubagentHost, SubagentNotifications};

pub(crate) use super::state_support::{
    CodingSessionSwitchHook, coding_config_from_runtime, disabled_runtime_names,
};

#[path = "state_context.rs"]
mod context;

pub(crate) type UserInputSlot = loom_runtime::UserInputSlot;

/// Provider retained until the runtime selects the real provider during session
/// assembly. Subagent tools are not invoked before the binding replaces it.
struct DeferredProvider;

impl ModelProvider for DeferredProvider {
    fn name(&self) -> &str {
        "deferred"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::once(async {
            ModelEvent::Error(LoomError::new(
                loom_core::ErrorKind::Internal,
                "provider was not bound to the runtime session",
            ))
        }))
    }
}

pub(crate) fn deferred_provider() -> Arc<dyn ModelProvider> {
    Arc::new(DeferredProvider)
}

pub(crate) struct CodingHostStateInit {
    pub(crate) workspace: PathBuf,
    pub(crate) config: Config,
    pub(crate) runtime_config: RuntimeConfig,
    pub(crate) catalog: loom_providers::ModelCatalog,
    pub(crate) resolved: ResolvedModel,
    pub(crate) provider: Option<Arc<dyn ModelProvider>>,
    pub(crate) provider_override: Option<Arc<dyn ModelProvider>>,
    pub(crate) services: SessionServices,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) session_id: String,
    pub(crate) plan: PlanModeState,
    pub(crate) budget: Option<Arc<RolloutBudget>>,
    pub(crate) notifications: SubagentNotifications,
    pub(crate) subagent: SubagentHost,
    pub(crate) task_registry: Arc<loom_tasks::TaskRegistry>,
    pub(crate) execution_backends: Arc<Mutex<super::contributors::ExecutionBackends>>,
    pub(crate) pending_approval_rules: Arc<Mutex<Vec<PermissionRule>>>,
    pub(crate) user_input_slot: UserInputSlot,
    pub(crate) user_config_path: PathBuf,
    pub(crate) bundled_goal: bool,
    pub(crate) package_subagents: Vec<SubagentDefinition>,
    pub(crate) package_diagnostics: Vec<String>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) permission_rules: Vec<PermissionRule>,
    pub(crate) media_capabilities: ModelCapabilities,
}

struct CodingHostInner {
    workspace: PathBuf,
    config: Mutex<Config>,
    runtime_config: Mutex<RuntimeConfig>,
    catalog: Mutex<loom_providers::ModelCatalog>,
    resolved: Mutex<ResolvedModel>,
    provider: Mutex<Option<Arc<dyn ModelProvider>>>,
    provider_override: Option<Arc<dyn ModelProvider>>,
    services: SessionServices,
    store: Mutex<Arc<dyn SessionStore>>,
    session_id: Arc<Mutex<String>>,
    plan: PlanModeState,
    plan_ext_shared: Mutex<Option<crate::builtins::PlanExtShared>>,
    plan_previous_active: Mutex<Option<bool>>,
    budget: Option<Arc<RolloutBudget>>,
    notifications: SubagentNotifications,
    subagent: SubagentHost,
    task_registry: Arc<loom_tasks::TaskRegistry>,
    execution_backends: Arc<Mutex<super::contributors::ExecutionBackends>>,
    pending_approval_rules: Arc<Mutex<Vec<PermissionRule>>>,
    user_input_slot: UserInputSlot,
    user_config_path: Arc<Mutex<PathBuf>>,
    bundled_goal: bool,
    package_subagents: Mutex<Vec<SubagentDefinition>>,
    package_diagnostics: Mutex<Vec<String>>,
    extension_controller: Mutex<Option<Arc<RuntimeExtensionController>>>,
    composite_host: Mutex<Option<Arc<CompositeExtensionHost>>>,
    permission_mode: Mutex<PermissionMode>,
    permission_rules: Mutex<Vec<PermissionRule>>,
    live_permissions: Mutex<Option<loom_runtime::LivePermissionSource>>,
    media_capabilities: Mutex<ModelCapabilities>,
    middlewares: Mutex<Vec<Weak<dyn Middleware>>>,
    hooks: Mutex<HookRegistry>,
    mcp_servers_snapshot:
        Mutex<Option<std::collections::BTreeMap<String, loom_mcp::McpServerConfig>>>,
    user_mcp_servers: Mutex<Option<std::collections::BTreeMap<String, loom_mcp::McpServerConfig>>>,
    profile: Mutex<Option<SubagentDefinition>>,
    skills_config: Mutex<loom_runtime::SkillsRuntimeConfig>,
    skills_watcher_cancel: Mutex<Option<loom_core::CancellationToken>>,
}

/// Shared coding-agent host state for a [`RuntimeSession`] built by
/// [`super::CodingHostAssembly`].
#[derive(Clone)]
pub struct CodingHostState {
    inner: Arc<CodingHostInner>,
}

impl CodingHostState {
    pub(crate) fn new(init: CodingHostStateInit) -> Self {
        let initial_skills_config = init.config.skills_runtime_config();
        Self {
            inner: Arc::new(CodingHostInner {
                workspace: init.workspace,
                config: Mutex::new(init.config),
                runtime_config: Mutex::new(init.runtime_config),
                catalog: Mutex::new(init.catalog),
                resolved: Mutex::new(init.resolved),
                provider: Mutex::new(init.provider),
                provider_override: init.provider_override,
                services: init.services,
                store: Mutex::new(init.store),
                session_id: Arc::new(Mutex::new(init.session_id)),
                plan: init.plan,
                plan_ext_shared: Mutex::new(None),
                plan_previous_active: Mutex::new(None),
                budget: init.budget,
                notifications: init.notifications,
                subagent: init.subagent,
                task_registry: init.task_registry,
                execution_backends: init.execution_backends,
                pending_approval_rules: init.pending_approval_rules,
                user_input_slot: init.user_input_slot,
                user_config_path: Arc::new(Mutex::new(init.user_config_path)),
                bundled_goal: init.bundled_goal,
                package_subagents: Mutex::new(init.package_subagents),
                package_diagnostics: Mutex::new(init.package_diagnostics),
                extension_controller: Mutex::new(None),
                composite_host: Mutex::new(None),
                permission_mode: Mutex::new(init.permission_mode),
                permission_rules: Mutex::new(init.permission_rules),
                live_permissions: Mutex::new(None),
                media_capabilities: Mutex::new(init.media_capabilities),
                middlewares: Mutex::new(Vec::new()),
                hooks: Mutex::new(HookRegistry::new()),
                mcp_servers_snapshot: Mutex::new(None),
                user_mcp_servers: Mutex::new(None),
                profile: Mutex::new(None),
                skills_config: Mutex::new(initial_skills_config),
                skills_watcher_cancel: Mutex::new(None),
            }),
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.inner.workspace
    }

    pub fn config(&self) -> Config {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn swap_config(&self, next: Config) -> Config {
        let mut guard = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::replace(&mut *guard, next)
    }

    pub(crate) fn set_config(&self, next: Config) {
        *self
            .inner
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = next;
    }

    pub fn runtime_config(&self) -> RuntimeConfig {
        self.inner
            .runtime_config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn catalog(&self) -> loom_providers::ModelCatalog {
        self.inner
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn resolved(&self) -> ResolvedModel {
        self.inner
            .resolved
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn provider(&self) -> Option<Arc<dyn ModelProvider>> {
        self.inner
            .provider
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn provider_override(&self) -> Option<Arc<dyn ModelProvider>> {
        self.inner.provider_override.clone()
    }

    pub fn services(&self) -> &SessionServices {
        &self.inner.services
    }

    pub fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(
            &self
                .inner
                .store
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub fn session_id(&self) -> String {
        self.inner
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn session_id_shared(&self) -> Arc<Mutex<String>> {
        Arc::clone(&self.inner.session_id)
    }

    pub fn task_registry(&self) -> &Arc<loom_tasks::TaskRegistry> {
        &self.inner.task_registry
    }

    pub(crate) fn execution_backends(&self) -> super::contributors::ExecutionBackends {
        self.inner
            .execution_backends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn shell_backend(&self) -> Arc<dyn loom_tools::ShellBackend> {
        self.execution_backends()
            .tools
            .shell_backend
            .unwrap_or_else(|| Arc::new(loom_tools::LocalShellBackend::new()))
    }

    pub(crate) fn profile(&self) -> Option<SubagentDefinition> {
        self.inner
            .profile
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn set_profile(&self, profile: Option<SubagentDefinition>) {
        *self
            .inner
            .profile
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = profile;
    }

    pub(crate) fn set_skills_watcher_cancel(&self, cancel: loom_core::CancellationToken) {
        if let Some(prev) = self
            .inner
            .skills_watcher_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(cancel)
        {
            prev.cancel();
        }
    }

    pub(crate) fn cancel_skills_watcher(&self) {
        if let Some(cancel) = self
            .inner
            .skills_watcher_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            cancel.cancel();
        }
    }

    pub(crate) fn set_session_id(&self, session_id: &str) {
        *self
            .inner
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session_id.to_string();
    }

    pub fn config_dir(&self) -> &Path {
        self.inner.services.config_dir()
    }

    pub fn plan(&self) -> PlanModeState {
        self.inner.plan.clone()
    }

    pub(crate) fn plan_ref(&self) -> &PlanModeState {
        &self.inner.plan
    }

    pub(crate) fn set_plan_previous_active(&self, active: Option<bool>) {
        *self
            .inner
            .plan_previous_active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = active;
    }

    pub(crate) fn take_plan_previous_active(&self) -> Option<bool> {
        self.inner
            .plan_previous_active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    pub(crate) fn plan_ext_shared(&self) -> Option<crate::builtins::PlanExtShared> {
        self.inner
            .plan_ext_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn set_plan_ext_shared(&self, shared: Option<crate::builtins::PlanExtShared>) {
        *self
            .inner
            .plan_ext_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = shared;
    }

    pub fn budget(&self) -> Option<Arc<RolloutBudget>> {
        self.inner.budget.clone()
    }

    pub fn notifications(&self) -> &SubagentNotifications {
        &self.inner.notifications
    }

    pub fn subagent(&self) -> &SubagentHost {
        &self.inner.subagent
    }

    pub fn pending_approval_rules(&self) -> Arc<Mutex<Vec<PermissionRule>>> {
        Arc::clone(&self.inner.pending_approval_rules)
    }

    pub fn user_input_slot(&self) -> UserInputSlot {
        self.inner.user_input_slot.clone()
    }

    pub fn user_config_path(&self) -> PathBuf {
        self.inner
            .user_config_path
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn user_config_path_shared(&self) -> Arc<Mutex<PathBuf>> {
        Arc::clone(&self.inner.user_config_path)
    }

    pub fn set_user_config_path(&self, path: PathBuf) {
        *self
            .inner
            .user_config_path
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = path;
    }

    pub fn bundled_goal(&self) -> bool {
        self.inner.bundled_goal
    }

    pub fn package_subagents(&self) -> Vec<SubagentDefinition> {
        self.inner
            .package_subagents
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn package_diagnostics(&self) -> Vec<String> {
        self.inner
            .package_diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn extension_controller(&self) -> Option<Arc<RuntimeExtensionController>> {
        self.inner
            .extension_controller
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn composite_host(&self) -> Option<Arc<CompositeExtensionHost>> {
        self.inner
            .composite_host
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn permission_mode(&self) -> PermissionMode {
        self.inner
            .permission_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn permission_rules(&self) -> Vec<PermissionRule> {
        self.inner
            .permission_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Live parent-session permission source bound after session construction;
    /// overlays read mode/rules directly so lock-free mode switches are never
    /// evaluated against a stale mirror.
    pub(crate) fn live_permission_source(&self) -> Option<loom_runtime::LivePermissionSource> {
        self.inner
            .live_permissions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn disabled_builtins(&self) -> BuiltinDisableSet {
        self.config().disabled_builtins()
    }

    pub(crate) fn provider_or_deferred(&self) -> Arc<dyn ModelProvider> {
        self.provider().unwrap_or_else(deferred_provider)
    }

    pub(crate) fn media_capabilities(&self) -> ModelCapabilities {
        self.inner
            .media_capabilities
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn middleware_registry(&self) -> MiddlewareRegistry {
        let mut registry = MiddlewareRegistry::new();
        let guard = self
            .inner
            .middlewares
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for weak in guard.iter() {
            if let Some(middleware) = weak.upgrade() {
                registry.add(middleware);
            }
        }
        registry
    }

    pub(crate) fn hook_registry(&self) -> HookRegistry {
        self.inner
            .hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn context_hook(&self) -> Option<Arc<ContextPromptHook>> {
        if self.disabled_builtins().is_hook("context") {
            return None;
        }
        let config = self.config();
        Some(Arc::new(
            ContextPromptHook::new(&self.inner.workspace, self.config_dir())
                .with_trust_project(config.trust_project),
        ))
    }

    pub(crate) fn builtin_shared_hooks(&self) -> HookRegistry {
        HookRegistry::new()
    }

    pub(crate) fn set_package_subagents(
        &self,
        subagents: Vec<SubagentDefinition>,
        diagnostics: Vec<String>,
    ) {
        *self
            .inner
            .package_subagents
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = subagents;
        *self
            .inner
            .package_diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = diagnostics;
    }

    pub(crate) fn merged_extension_definitions(
        &self,
        composite_host: Option<&Arc<CompositeExtensionHost>>,
    ) -> Vec<SubagentDefinition> {
        self.merged_extension_definitions_from(None, None, composite_host)
    }

    pub(crate) fn merged_extension_definitions_from(
        &self,
        candidate_package_subagents: Option<&[SubagentDefinition]>,
        contributions: Option<&ExtensionContributionSet>,
        composite_host: Option<&Arc<CompositeExtensionHost>>,
    ) -> Vec<SubagentDefinition> {
        let mut definitions = match candidate_package_subagents {
            Some(subagents) => subagents.to_vec(),
            None => self.package_subagents(),
        };
        if let Some(contributions) = contributions {
            definitions.extend(loom_subagent::subagent_definitions_from_contributions(
                contributions,
            ));
        } else if let Some(host) = composite_host {
            definitions.extend(loom_subagent::subagent_definitions_from_contributions(
                &host.contributions(),
            ));
        }
        definitions
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
