//! Runtime-session binding, mirror synchronization, and subagent context
//! assembly methods for [`CodingHostState`].

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use loom_core::{ErrorKind, HookRegistry, LoomError, Middleware, ToolOrigin};
use loom_ext_host::CompositeExtensionHost;
use loom_runtime::RuntimeSession;
use loom_runtime::catalog::ResolvedModel;
use loom_runtime::session::RebuildView;

use super::{CodingHostInner, CodingHostState, coding_config_from_runtime};
use crate::permission::CodingPermissionSnapshot;
use crate::session_build::BUILTIN_ORIGINS_TRACKED;
use crate::subagent::{ProviderResolver, SubagentContext};

impl CodingHostState {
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
        self.refresh_mcp_snapshot(session);
        self.inner
            .notifications
            .set_owner(session.session_id().to_string());
        self.refresh_subagent_context_from_session(session)
    }

    pub(crate) fn refresh_mcp_snapshot(&self, session: &RuntimeSession) {
        let mut slot = self
            .inner
            .mcp_servers_snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut user_slot = self
            .inner
            .user_mcp_servers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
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
                *user_slot = Some(user_settings.servers);
            } else {
                *user_slot = None;
            }
        } else {
            *slot = None;
            *user_slot = None;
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
            .live_permissions
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(session.live_permission_source());
        *self
            .inner
            .permission_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.live_permission_mode();
        *self
            .inner
            .permission_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.permission_rules();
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
            .hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session.hooks().clone();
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
                session.live_permission_mode(),
                session.permission_rules(),
                self.plan(),
            )
            .with_workspace_root(self.inner.workspace.clone())
            .with_protected_paths(crate::permission::coding_protected_paths(Some(
                self.inner.services.config_dir(),
            )))
            .with_live_source(session.live_permission_source()),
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
                view.live_permissions.mode(),
                view.permission_rules.to_vec(),
                self.plan(),
            )
            .with_workspace_root(self.inner.workspace.clone())
            .with_protected_paths(crate::permission::coding_protected_paths(Some(
                self.inner.services.config_dir(),
            )))
            .with_live_source(view.live_permissions.clone()),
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
            .live_permissions
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(view.live_permissions.clone());
        *self
            .inner
            .permission_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.live_permissions.mode();
        *self
            .inner
            .permission_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.live_permissions.rules();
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
        *self
            .inner
            .hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = view.hooks.clone();
    }
}

pub(super) fn weak_middlewares_from(
    middlewares: &[Arc<dyn Middleware>],
) -> Vec<Weak<dyn Middleware>> {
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
