//! Host-owned state shared by the coding runtime-session seams.
//!
//! The state holds the coding-agent pieces that are not part of a generic
//! [`RuntimeSession`]: the coding config mirror, services, plan state,
//! subagent host and notifications, approval queue, bundled-goal flag, and
//! bindings to the live extension runtime once the session exists. Hooks and
//! command handlers share clones of this handle.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use loom_core::{
    ErrorKind, HookRegistry, LoomError, Middleware, MiddlewareRegistry, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, PermissionMode, ToolOrigin,
};
use loom_ext::abi::ExtensionContributionSet;
use loom_ext_host::CompositeExtensionHost;
use loom_policy::PermissionRule;
use loom_providers::ModelCapabilities;
use loom_runtime::catalog::ResolvedModel;
use loom_runtime::config::RuntimeConfig;
use loom_runtime::session::{RebuildView, SessionSwitchHook};
use loom_runtime::{RuntimeExtensionController, RuntimeSession};
use loom_session::SessionStore;
use loom_subagent::{RolloutBudget, SubagentDefinition};

use crate::builtin_policy::{BuiltinDisableSet, BuiltinKind};
use crate::config::Config;
use crate::context_files::ContextPromptHook;
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::session::SessionServices;
use crate::session_build::BUILTIN_ORIGINS_TRACKED;
use crate::subagent::{ProviderResolver, SubagentContext, SubagentHost, SubagentNotifications};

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
    media_capabilities: Mutex<ModelCapabilities>,
    middlewares: Mutex<Vec<Weak<dyn Middleware>>>,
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
                media_capabilities: Mutex::new(init.media_capabilities),
                middlewares: Mutex::new(Vec::new()),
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
        Arc::clone(&self.inner.user_input_slot)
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

    pub(crate) fn provider_resolver(
        &self,
        composite_host: Option<Arc<CompositeExtensionHost>>,
    ) -> ProviderResolver {
        // The resolver is stored in the subagent context held by the state's
        // subagent host, so it holds a weak reference to break that cycle.
        let weak: Weak<CodingHostInner> = Arc::downgrade(&self.inner);
        let provider_override = self.inner.provider_override.clone();
        Arc::new(move |resolved: &ResolvedModel| match &provider_override {
            Some(provider) => Ok(Arc::clone(provider)),
            None => {
                let Some(inner) = weak.upgrade() else {
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        "coding host state is not available for provider selection",
                    ));
                };
                let state = CodingHostState { inner };
                let config = state.config();
                let extensions: crate::extensions::Extensions = composite_host.clone();
                let services = state.services();
                crate::extensions::select_provider_lua(
                    &extensions,
                    &config,
                    resolved,
                    services.api_key_store().as_ref(),
                    Some(services.header_hook()),
                    services.provider_factory(),
                )
            }
        })
    }

    /// Bind state to the constructed runtime session and refresh the initial
    /// subagent context from its selected provider, resources, and host.
    pub(crate) fn bind_runtime_session(&self, session: &RuntimeSession) -> Result<(), LoomError> {
        let controller = session.extension_controller().cloned();
        let composite_host = session.composite_host().cloned();
        *self
            .inner
            .extension_controller
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = controller.clone();
        *self
            .inner
            .composite_host
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = composite_host;
        self.inner.subagent.set_extension_controller(controller);
        *self
            .inner
            .provider
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(session.provider());
        let store = session.store();
        *self
            .inner
            .store
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = store.clone();
        self.inner.notifications.set_store(store.clone());
        if let Some(task_notifications) = self.inner.task_registry.notifications() {
            task_notifications.set_store(store);
            task_notifications.set_owner(session.session_id().to_string());
        }
        self.sync_mirrors_from_session(session);
        self.capture_startup_mcp_snapshot(session);
        self.inner
            .notifications
            .set_owner(session.session_id().to_string());
        self.refresh_subagent_context_from_session(session)
    }

    fn capture_startup_mcp_snapshot(&self, session: &RuntimeSession) {
        let mut slot = self
            .inner
            .mcp_servers_snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.is_some() {
            return;
        }
        if let Some(manager) = session.mcp_manager() {
            let enabled: std::collections::BTreeMap<String, loom_mcp::McpServerConfig> = manager
                .settings()
                .servers
                .iter()
                .filter(|(_, cfg)| !cfg.disabled)
                .map(|(name, cfg)| (name.clone(), cfg.clone()))
                .collect();
            *slot = Some(enabled);
            if let Some(user_path) = manager.user_config_path()
                && let Ok(Some(user_settings)) = loom_mcp::load_mcp_file(user_path)
            {
                *self
                    .inner
                    .user_mcp_servers
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(user_settings.servers);
            }
        }
    }

    fn mcp_servers_snapshot(
        &self,
    ) -> Option<std::collections::BTreeMap<String, loom_mcp::McpServerConfig>> {
        self.inner
            .mcp_servers_snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn user_mcp_servers(
        &self,
    ) -> Option<std::collections::BTreeMap<String, loom_mcp::McpServerConfig>> {
        self.inner
            .user_mcp_servers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn sync_mirrors_from_session(&self, session: &RuntimeSession) {
        let runtime_config = session.config().clone();
        let coding_config = coding_config_from_runtime(&self.config(), &runtime_config);
        *self
            .inner
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = coding_config;
        *self
            .inner
            .runtime_config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = runtime_config;
        *self
            .inner
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.model_catalog().clone();
        *self
            .inner
            .resolved
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.resolved_model().clone();
        *self
            .inner
            .permission_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.permission_mode().clone();
        *self
            .inner
            .permission_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.permission_rules().to_vec();
        *self
            .inner
            .media_capabilities
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            session.model_info().effective_capabilities().clone();
        *self
            .inner
            .middlewares
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            weak_middlewares_from(session.middlewares());
        *self
            .inner
            .skills_config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.skills_config().clone();
    }

    fn profile_excludes_skill(&self) -> bool {
        self.profile().is_some_and(|profile| {
            profile.disallowed_tools.iter().any(|t| t == "skill")
                || profile
                    .tools
                    .as_ref()
                    .is_some_and(|allowed| !allowed.iter().any(|t| t == "skill"))
        })
    }

    pub(crate) fn refresh_subagent_context_from_session(
        &self,
        session: &RuntimeSession,
    ) -> Result<(), LoomError> {
        let config = self.config();
        let resolved = session.resolved_model().clone();
        let extension_set = session.composite_host().cloned();
        let (extension_hooks, extension_middlewares) = match &extension_set {
            Some(host) => {
                let contributions = host.contributions();
                let mut hooks = HookRegistry::new();
                for hook in contributions.hooks() {
                    hooks.add_with_registration(Arc::clone(&hook.hook), hook.registration.clone());
                }
                let middlewares = contributions
                    .middlewares()
                    .map(|m| Arc::clone(&m.middleware))
                    .collect();
                (hooks, middlewares)
            }
            None => (HookRegistry::new(), Vec::new()),
        };
        let parent_prompt_sections = {
            let definitions: Vec<loom_core::ToolDefinition> = session
                .tools()
                .iter()
                .map(|tool| loom_core::ToolDefinition::from(&tool.spec()))
                .collect();
            let skills_body = if session.skills_config().enabled
                && session.toolkit().origin_of("skill").is_some()
            {
                session.render_skills_metadata().body
            } else {
                None
            };
            let prompt = crate::prompt::system_prompt_for_with_trust_and_config_dir_and_skills_body(
                &self.inner.workspace,
                &definitions,
                config.trust_project,
                self.inner.services.config_dir(),
                skills_body.as_deref(),
            );
            Some(prompt.sections)
        };
        let context = SubagentContext {
            workspace: self.inner.workspace.clone(),
            services: Some(self.inner.services.clone()),
            store: session.store(),
            provider: session.provider(),
            provider_name: resolved.provider.clone(),
            model: resolved.model.clone(),
            params: resolved.params.clone(),
            config,
            session_id: session.session_id().to_string(),
            permission_snapshot: CodingPermissionSnapshot::new(
                session.permission_mode().clone(),
                session.permission_rules().to_vec(),
                self.plan(),
            )
            .with_workspace_root(self.inner.workspace.clone())
            .with_protected_paths(crate::permission::coding_protected_paths(Some(
                self.inner.services.config_dir(),
            ))),
            resources_snapshot: session.resource_snapshot_handle(),
            skills_config: session.skills_config().clone(),
            skill_allowlist: None,
            skill_tool_excluded: self.profile_excludes_skill(),
            toolkit: session.toolkit().clone(),
            hooks: self.builtin_shared_hooks(),
            middlewares: extension_middlewares,
            context_hook: self.context_hook(),
            provider_resolver: Some(self.provider_resolver(extension_set.clone())),
            notifications: Some(self.inner.notifications.clone()),
            budget: self.inner.budget.clone(),
            extension_definitions: self.merged_extension_definitions(extension_set.as_ref()),
            model_info: Some(resolved.info.clone()),
            builtin_tool_names: builtin_tool_names_from_pairs(
                session
                    .tools()
                    .iter()
                    .map(|tool| (tool.name().to_string(), tool_origin(session, tool.name()))),
            ),
            extension_hooks,
            extension_set,
            mcp_servers_snapshot: self.mcp_servers_snapshot(),
            user_mcp_servers: self.user_mcp_servers(),
            parent_prompt_sections,
            resolved_rules: Vec::new(),
        };
        self.inner.subagent.update_context(context)?;
        Ok(())
    }

    /// Candidate subagent context for a runtime rebuild view, used by rebuild
    /// hooks to validate before commit and refresh after commit.
    pub(crate) fn subagent_context_from_view(&self, view: &RebuildView<'_>) -> SubagentContext {
        let config = coding_config_from_runtime(&self.config(), view.config);
        let extension_set = view.composite_host.cloned();
        let owned_live_contributions;
        let effective_contributions = match view.extension_contributions {
            Some(contributions) => Some(contributions),
            None => match &extension_set {
                Some(host) => {
                    owned_live_contributions = host.contributions();
                    Some(&owned_live_contributions)
                }
                None => None,
            },
        };
        let (extension_hooks, extension_middlewares) = match effective_contributions {
            Some(contributions) => {
                let mut hooks = HookRegistry::new();
                for hook in contributions.hooks() {
                    hooks.add_with_registration(Arc::clone(&hook.hook), hook.registration.clone());
                }
                let middlewares = contributions
                    .middlewares()
                    .map(|m| Arc::clone(&m.middleware))
                    .collect();
                (hooks, middlewares)
            }
            None => (HookRegistry::new(), Vec::new()),
        };
        let toolkit = view.toolkit.clone();
        let builtin_tool_names = builtin_tool_names_from_pairs(
            view.tools_with_origins
                .iter()
                .map(|(tool, origin)| (tool.name().to_string(), origin.clone())),
        );
        let skills_config = self
            .inner
            .skills_config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let parent_prompt_sections = {
            let definitions: Vec<loom_core::ToolDefinition> = view
                .tools_with_origins
                .iter()
                .map(|(tool, _)| loom_core::ToolDefinition::from(&tool.spec()))
                .collect();
            let skills_body = if skills_config.enabled && view.toolkit.origin_of("skill").is_some()
            {
                view.resource_snapshot
                    .current()
                    .rendered_model_index
                    .body
                    .clone()
            } else {
                None
            };
            let prompt = crate::prompt::system_prompt_for_with_trust_and_config_dir_and_skills_body(
                &self.inner.workspace,
                &definitions,
                config.trust_project,
                self.inner.services.config_dir(),
                skills_body.as_deref(),
            );
            Some(prompt.sections)
        };
        SubagentContext {
            workspace: self.inner.workspace.clone(),
            services: Some(self.inner.services.clone()),
            store: Arc::clone(view.store),
            provider: Arc::clone(view.provider),
            provider_name: view.resolved.provider.clone(),
            model: view.resolved.model.clone(),
            params: view.resolved.params.clone(),
            config,
            session_id: self.session_id(),
            permission_snapshot: CodingPermissionSnapshot::new(
                view.permission_mode.clone(),
                view.permission_rules.to_vec(),
                self.plan(),
            )
            .with_workspace_root(self.inner.workspace.clone())
            .with_protected_paths(crate::permission::coding_protected_paths(Some(
                self.inner.services.config_dir(),
            ))),
            resources_snapshot: view.resource_snapshot.clone(),
            skills_config,
            skill_allowlist: None,
            skill_tool_excluded: self.profile_excludes_skill(),
            toolkit,
            hooks: self.builtin_shared_hooks(),
            middlewares: extension_middlewares,
            context_hook: self.context_hook(),
            provider_resolver: Some(self.provider_resolver(extension_set.clone())),
            notifications: Some(self.inner.notifications.clone()),
            budget: self.inner.budget.clone(),
            extension_definitions: self.merged_extension_definitions_from(
                view.candidate_package_subagents,
                effective_contributions,
                extension_set.as_ref(),
            ),
            model_info: Some(view.resolved.info.clone()),
            builtin_tool_names,
            extension_hooks,
            extension_set,
            mcp_servers_snapshot: self.mcp_servers_snapshot(),
            user_mcp_servers: self.user_mcp_servers(),
            parent_prompt_sections,
            resolved_rules: Vec::new(),
        }
    }

    pub(crate) fn update_from_view(&self, view: &RebuildView<'_>) {
        let coding_config = coding_config_from_runtime(&self.config(), view.config);
        *self
            .inner
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = coding_config;
        *self
            .inner
            .runtime_config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.config.clone();
        *self
            .inner
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.catalog.clone();
        *self
            .inner
            .resolved
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.resolved.clone();
        *self
            .inner
            .provider
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::clone(view.provider));
        *self
            .inner
            .permission_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.permission_mode.clone();
        *self
            .inner
            .permission_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.permission_rules.to_vec();
        *self
            .inner
            .media_capabilities
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            view.resolved.info.effective_capabilities().clone();
        *self
            .inner
            .middlewares
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = weak_middlewares_from(view.middlewares);
    }
}

fn weak_middlewares_from(middlewares: &[Arc<dyn Middleware>]) -> Vec<Weak<dyn Middleware>> {
    middlewares.iter().map(Arc::downgrade).collect()
}

fn tool_origin(session: &RuntimeSession, name: &str) -> ToolOrigin {
    session
        .tool_origins()
        .get(name)
        .cloned()
        .unwrap_or(ToolOrigin::Builtin)
}

fn builtin_tool_names_from_pairs(
    pairs: impl IntoIterator<Item = (String, ToolOrigin)>,
) -> HashSet<String> {
    let mut names: HashSet<String> = pairs
        .into_iter()
        .filter(|(_, origin)| *origin == ToolOrigin::Builtin)
        .map(|(name, _)| name)
        .collect();
    if names.is_empty() {
        names.insert(BUILTIN_ORIGINS_TRACKED.to_string());
    }
    names
}

/// Convert runtime config fields back onto a coding config base while keeping
/// host-only settings (packages, builtins, resources, UI, subagent schema)
/// that the runtime config does not carry.
pub(crate) fn coding_config_from_runtime(base: &Config, runtime: &RuntimeConfig) -> Config {
    Config {
        model: runtime.model.clone(),
        provider: runtime.provider.clone(),
        base_url: runtime.base_url.clone(),
        params: runtime.params.clone(),
        thinking: runtime.thinking.clone(),
        prompt_cache: runtime.prompt_cache,
        models: runtime.models.clone(),
        providers: runtime.providers.clone(),
        compaction: runtime.compaction.clone(),
        trust_project: runtime.trust_project,
        output_budget_chars: runtime.output_budget_chars,
        max_turns: runtime.max_turns,
        permission_mode: runtime.permission_mode.clone(),
        permissions: runtime.permissions.clone(),
        packages: base.packages.clone(),
        builtins: base.builtins.clone(),
        retry: runtime.retry.clone(),
        tools: runtime.tools.clone(),
        media: runtime.media.clone(),
        subagent: base.subagent.clone(),
        subagents: base.subagents.clone(),
        user_subagents: base.user_subagents.clone(),
        project_subagents: base.project_subagents.clone(),
        subagent_layers_tracked: base.subagent_layers_tracked,
        resources: base.resources.clone(),
        ui: base.ui.clone(),
        extensions: runtime.extensions.clone(),
        extensions_enabled: runtime.extensions_enabled,
        extension_runtime: runtime.extension_runtime.clone(),
    }
}

/// Map disabled coding builtin selectors onto runtime config disabled tool and
/// middleware names so runtime middleware ordering and tool policy agree.
pub(crate) fn disabled_runtime_names(disabled: &BuiltinDisableSet) -> (Vec<String>, Vec<String>) {
    let mut tools = Vec::new();
    let mut middlewares = Vec::new();
    for selector in disabled.selectors() {
        let Ok((kind, name)) = crate::builtin_policy::parse_selector(&selector) else {
            continue;
        };
        match kind {
            BuiltinKind::Tool => tools.push(name.to_string()),
            BuiltinKind::Middleware => middlewares.push(name.to_string()),
            _ => {}
        }
    }
    (tools, middlewares)
}

/// Retargets coding host state when the runtime switches or resets the session
/// log identity.
pub(crate) struct CodingSessionSwitchHook {
    state: CodingHostState,
}

impl CodingSessionSwitchHook {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

impl SessionSwitchHook for CodingSessionSwitchHook {
    fn before_switch(&self, _from_session_id: &str, to_session_id: &str) {
        let previous_active = self.state.plan_ref().is_active();
        *self
            .state
            .inner
            .plan_previous_active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(previous_active);
        self.state.plan_ref().reset_for_session(to_session_id);
        self.state.set_session_id(to_session_id);
        self.state
            .notifications()
            .set_owner(to_session_id.to_string());
        if let Some(task_notifications) = self.state.task_registry().notifications() {
            task_notifications.set_owner(to_session_id.to_string());
        }
    }

    fn on_rollback(&self, restored_session_id: &str) {
        let previous_active = self
            .state
            .inner
            .plan_previous_active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .unwrap_or(false);
        self.state.plan_ref().reset_for_session(restored_session_id);
        self.state.plan_ref().set_active(previous_active);
        self.state.set_session_id(restored_session_id);
        self.state
            .notifications()
            .set_owner(restored_session_id.to_string());
        if let Some(task_notifications) = self.state.task_registry().notifications() {
            task_notifications.set_owner(restored_session_id.to_string());
        }
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
