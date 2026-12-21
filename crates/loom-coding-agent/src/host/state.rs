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
    ErrorKind, HookRegistry, LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream,
    PermissionMode, ToolOrigin,
};
use loom_ext::ExtensionRuntimeHost;
use loom_ext::extension_session::ExtensionRuntime;
use loom_policy::PermissionRule;
use loom_providers::ModelCapabilities;
use loom_runtime::RuntimeSession;
use loom_runtime::catalog::ResolvedModel;
use loom_runtime::config::RuntimeConfig;
use loom_runtime::session::{RebuildView, SessionSwitchHook};
use loom_session::SessionStore;
use loom_subagent::{RolloutBudget, SubagentDefinition};

use crate::builtin_policy::{BuiltinDisableSet, BuiltinKind};
use crate::config::Config;
use crate::context_files::ContextPromptHook;
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::prompt::PlanPromptHook;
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
    store: Arc<dyn SessionStore>,
    session_id: Mutex<String>,
    plan: PlanModeState,
    plan_previous_active: Mutex<Option<bool>>,
    budget: Option<Arc<RolloutBudget>>,
    notifications: SubagentNotifications,
    subagent: SubagentHost,
    pending_approval_rules: Arc<Mutex<Vec<PermissionRule>>>,
    user_input_slot: UserInputSlot,
    user_config_path: Mutex<PathBuf>,
    bundled_goal: bool,
    package_subagents: Mutex<Vec<SubagentDefinition>>,
    package_diagnostics: Mutex<Vec<String>>,
    extension_runtime: Mutex<Option<ExtensionRuntime>>,
    extension_host: Mutex<Option<Arc<dyn ExtensionRuntimeHost>>>,
    permission_mode: Mutex<PermissionMode>,
    permission_rules: Mutex<Vec<PermissionRule>>,
    media_capabilities: Mutex<ModelCapabilities>,
}

/// Shared coding-agent host state for a [`RuntimeSession`] built by
/// [`super::CodingHostAssembly`].
#[derive(Clone)]
pub struct CodingHostState {
    inner: Arc<CodingHostInner>,
}

impl CodingHostState {
    pub(crate) fn new(init: CodingHostStateInit) -> Self {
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
                store: init.store,
                session_id: Mutex::new(init.session_id),
                plan: init.plan,
                plan_previous_active: Mutex::new(None),
                budget: init.budget,
                notifications: init.notifications,
                subagent: init.subagent,
                pending_approval_rules: init.pending_approval_rules,
                user_input_slot: init.user_input_slot,
                user_config_path: Mutex::new(init.user_config_path),
                bundled_goal: init.bundled_goal,
                package_subagents: Mutex::new(init.package_subagents),
                package_diagnostics: Mutex::new(init.package_diagnostics),
                extension_runtime: Mutex::new(None),
                extension_host: Mutex::new(None),
                permission_mode: Mutex::new(init.permission_mode),
                permission_rules: Mutex::new(init.permission_rules),
                media_capabilities: Mutex::new(init.media_capabilities),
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
        Arc::clone(&self.inner.store)
    }

    pub fn session_id(&self) -> String {
        self.inner
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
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

    pub fn extension_runtime(&self) -> Option<ExtensionRuntime> {
        self.inner
            .extension_runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn extension_host(&self) -> Option<Arc<dyn ExtensionRuntimeHost>> {
        self.inner
            .extension_host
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
        let mut hooks = HookRegistry::new();
        if !self.disabled_builtins().is_hook("plan") {
            hooks.add(Arc::new(PlanPromptHook::new(self.plan())));
        }
        hooks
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
        extension_host: Option<&Arc<dyn ExtensionRuntimeHost>>,
    ) -> Vec<SubagentDefinition> {
        let mut definitions = self.package_subagents();
        if let Some(host) = extension_host {
            definitions.extend(loom_subagent::subagent_definitions(
                host.snapshot().as_ref(),
            ));
        }
        definitions
    }

    pub(crate) fn provider_resolver(
        &self,
        extension_host: Option<Arc<dyn ExtensionRuntimeHost>>,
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
                let extensions: crate::extensions::Extensions = extension_host.clone();
                let services = state.services();
                crate::extensions::select_provider_lua(
                    &extensions,
                    &config,
                    resolved,
                    services.api_key_store().as_ref(),
                    Some(services.header_hook()),
                )
            }
        })
    }

    /// Bind state to the constructed runtime session and refresh the initial
    /// subagent context from its selected provider, resources, and host.
    pub(crate) fn bind_runtime_session(&self, session: &RuntimeSession) -> Result<(), LoomError> {
        let runtime = session.extension_runtime();
        *self
            .inner
            .extension_runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(runtime.clone());
        *self
            .inner
            .extension_host
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.extension_host();
        self.inner.subagent.set_nested_runtime(runtime);
        *self
            .inner
            .provider
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(session.provider());
        self.sync_mirrors_from_session(session);
        self.inner
            .notifications
            .set_owner(session.session_id().to_string());
        self.refresh_subagent_context_from_session(session)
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
    }

    pub(crate) fn refresh_subagent_context_from_session(
        &self,
        session: &RuntimeSession,
    ) -> Result<(), LoomError> {
        let config = self.config();
        let resolved = session.resolved_model().clone();
        let extension_provider = session.extension_provider();
        let extension_hooks = extension_provider
            .as_ref()
            .map(|provider| provider.hooks())
            .unwrap_or_default();
        let extension_middlewares = extension_provider
            .as_ref()
            .map(|provider| provider.middlewares())
            .unwrap_or_default();
        let extension_set = session.extension_host();
        let context = SubagentContext {
            workspace: self.inner.workspace.clone(),
            services: Some(self.inner.services.clone()),
            store: Arc::clone(&self.inner.store),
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
            ),
            resources: Arc::new(session.resources().clone()),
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
        };
        self.inner.subagent.update_context(context)?;
        Ok(())
    }

    /// Candidate subagent context for a runtime rebuild view, used by rebuild
    /// hooks to validate before commit and refresh after commit.
    pub(crate) fn subagent_context_from_view(&self, view: &RebuildView<'_>) -> SubagentContext {
        let config = coding_config_from_runtime(&self.config(), view.config);
        let extension_provider = view.extension_provider;
        let extension_hooks = extension_provider
            .map(|provider| provider.hooks())
            .unwrap_or_default();
        let extension_middlewares = extension_provider
            .map(|provider| provider.middlewares())
            .unwrap_or_default();
        let extension_set = view.extension_host.cloned();
        let toolkit = view.toolkit.clone();
        let builtin_tool_names = builtin_tool_names_from_pairs(
            view.tools_with_origins
                .iter()
                .map(|(tool, origin)| (tool.name().to_string(), origin.clone())),
        );
        SubagentContext {
            workspace: self.inner.workspace.clone(),
            services: Some(self.inner.services.clone()),
            store: Arc::clone(&self.inner.store),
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
            ),
            resources: Arc::new(view.resources.clone()),
            toolkit,
            hooks: self.builtin_shared_hooks(),
            middlewares: extension_middlewares,
            context_hook: self.context_hook(),
            provider_resolver: Some(self.provider_resolver(extension_set.clone())),
            notifications: Some(self.inner.notifications.clone()),
            budget: self.inner.budget.clone(),
            extension_definitions: self.merged_extension_definitions(extension_set.as_ref()),
            model_info: Some(view.resolved.info.clone()),
            builtin_tool_names,
            extension_hooks,
            extension_set,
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
    }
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
/// host-only settings (packages, builtins, resources, UI, subagent limits)
/// that the runtime config does not carry.
pub(crate) fn coding_config_from_runtime(base: &Config, runtime: &RuntimeConfig) -> Config {
    let subagent = subagent_settings_from_runtime(&runtime.subagent, &base.subagent);
    let subagents = runtime
        .subagents
        .iter()
        .map(|(name, definition)| {
            (
                name.clone(),
                loom_subagent::SubagentDefinitionConfig {
                    description: definition.description.clone(),
                    prompt: definition.prompt.clone(),
                    model: definition.model.clone(),
                    tools: definition.tools.clone(),
                    disallowed_tools: definition.disallowed_tools.clone(),
                    permission_mode: definition.permission_mode.clone(),
                    max_turns: definition.max_turns,
                    timeout_ms: definition.timeout_ms,
                },
            )
        })
        .collect();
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
        subagent,
        subagents,
        resources: base.resources.clone(),
        ui: base.ui.clone(),
        extensions: runtime.extensions.clone(),
        extensions_enabled: runtime.extensions_enabled,
        extension_runtime: runtime.extension_runtime.clone(),
    }
}

fn subagent_settings_from_runtime(
    runtime: &loom_runtime::SubagentSettings,
    base: &loom_subagent::SubagentSettings,
) -> loom_subagent::SubagentSettings {
    loom_subagent::SubagentSettings {
        max_concurrent: runtime.max_concurrent,
        max_turns: runtime.max_turns,
        max_depth: runtime.max_depth,
        timeout_ms: runtime.timeout_ms,
        worktree_cleanup: runtime.worktree_cleanup.map(|cleanup| match cleanup {
            loom_runtime::WorktreeCleanup::Keep => loom_subagent::WorktreeCleanup::Keep,
            loom_runtime::WorktreeCleanup::CleanOnSuccess => {
                loom_subagent::WorktreeCleanup::CleanOnSuccess
            }
            loom_runtime::WorktreeCleanup::Clean => loom_subagent::WorktreeCleanup::Clean,
        }),
        child_session_cleanup: runtime.child_session_cleanup.map(|cleanup| match cleanup {
            loom_runtime::ChildSessionCleanup::Keep => loom_subagent::ChildSessionCleanup::Keep,
            loom_runtime::ChildSessionCleanup::DeleteOnFailure => {
                loom_subagent::ChildSessionCleanup::DeleteOnFailure
            }
        }),
        default_background: runtime.default_background,
        max_background_children: base.max_background_children,
        budget: runtime
            .budget
            .as_ref()
            .map(|budget| loom_subagent::SubagentBudgetSettings {
                enabled: budget.enabled,
                enforce_limit: budget.enforce_limit,
                limit_tokens: budget.limit_tokens,
                reminder_at_remaining_tokens: budget.reminder_at_remaining_tokens.clone(),
                sampling_token_weight: budget.sampling_token_weight,
                prefill_token_weight: budget.prefill_token_weight,
            }),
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
    }
}
