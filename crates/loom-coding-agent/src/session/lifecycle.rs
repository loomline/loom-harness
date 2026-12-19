//! Session lifecycle: extension reload, command dispatch, built-in rebuilds,
//! model switching, and new sessions.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, atomic::Ordering};

use loom_core::{ErrorKind, LoomError, ModelProvider, SystemPrompt};
#[cfg(feature = "scripting")]
use loom_resources::ResourceSet;
use loom_session::EntryKind;

use crate::config::{self, Config, ResolvedModel};
#[cfg(feature = "scripting")]
use crate::extensions::extension_only_hooks;
use crate::extensions::{
    builtin_shared_hooks, extension_command_infos, extension_hooks, extension_infos,
    extension_middlewares, extension_tools, merged_subagent_definitions, reload_session_extensions,
    select_provider, select_provider_lua,
};
#[cfg(feature = "scripting")]
use crate::packages;
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::session_build::{
    AgentBuild, AssembledTools, append_initial_entries, assemble_tools, rebuild_agent,
    tool_names_from_definitions,
};
use crate::subagent::{ProviderResolver, SubagentContext};
use loom_core::Toolkit;

use super::{CodingSession, construct_builtins};

impl CodingSession {
    /// Reload extensions when watched files or installed packages changed,
    /// rebuilding resources, the tool list, hooks, and agent. Invalid
    /// extension definitions are rejected before the live host is mutated and
    /// the error is swallowed for compatibility; use
    /// [`Self::try_reload_extensions`] when the caller must surface it.
    pub fn reload_extensions(&mut self) -> bool {
        self.try_reload_extensions().unwrap_or(false)
    }

    /// Reload extensions, returning a validation error for invalid extension
    /// subagent definitions while keeping the previous extension generation
    /// and subagent registry active.
    pub fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        #[cfg(feature = "scripting")]
        let previous_generation = self
            .extensions
            .as_ref()
            .map(|host| host.current().generation());
        let config_dir = self.services.config_dir().to_path_buf();
        let base_resources = self.services.load_base_resources(self.config.trust_project);
        let fingerprint = crate::session_build::extension_source_fingerprint_with_base(
            &self.workspace,
            &self.config,
            &config_dir,
            &base_resources,
        );
        let source_changed = !self.subagent.extension_sources_match(fingerprint);
        if source_changed {
            // The extension host has no rollback API, so validate a candidate
            // extension generation before reload_session_extensions swaps the
            // live host. Previewed session lifecycle entries go to a discard
            // sink and never reach the session log.
            #[cfg(feature = "scripting")]
            {
                let candidate_definitions = self.preview_extension_definitions(&base_resources);
                let mut candidate = self.subagent_context();
                candidate.extension_definitions = candidate_definitions;
                self.subagent.validate_context(&candidate)?;
            }
            #[cfg(not(feature = "scripting"))]
            let _ = &base_resources;
        }
        let main_scope = self.main_scope();
        let Some((resources, package_subagents)) = reload_session_extensions(
            &self.workspace,
            &self.config,
            &config_dir,
            self.store.clone(),
            self.session_id_shared.clone(),
            self.extension_runtime(),
            &base_resources,
            &self.resources,
            &mut self.extensions,
            &mut self.package_dirs,
            self.extension_ui_slot.clone(),
            &main_scope,
            &self.catalog,
        ) else {
            return Ok(false);
        };
        // Extension jobs are bound to a generation; only an actual host reload
        // invalidates them. A no-op reload check must leave in-flight verifier
        // and auxiliary model jobs running.
        #[cfg(feature = "scripting")]
        {
            let next_generation = self
                .extensions
                .as_ref()
                .map(|host| host.current().generation());
            if next_generation != previous_generation {
                self.extension_runtime.cancel_all_jobs();
                match next_generation {
                    Some(generation) => {
                        self.extension_runtime
                            .clear_stale_ui_descriptors(generation.into());
                    }
                    None => self.extension_runtime.clear_ui_descriptors(),
                }
            }
        }
        self.resources = resources;
        self.package_subagents = package_subagents;
        // An extension-provided provider may have changed with the reload;
        // only explicit overrides pin the provider across reloads.
        let api_key_store = self.services.api_key_store();
        if self.provider_override.is_none()
            && let Ok(provider) = select_provider_lua(
                &self.extensions,
                &self.config,
                &self.resolved,
                api_key_store.as_ref(),
                Some(self.services.header_hook()),
            )
        {
            self.provider = provider;
        }
        self.rebuild_current()?;
        self.subagent.record_extension_sources(fingerprint);
        Ok(true)
    }

    #[cfg(feature = "scripting")]
    fn preview_extension_definitions(
        &self,
        base_resources: &ResourceSet,
    ) -> Vec<loom_subagent::SubagentDefinition> {
        struct DiscardEntrySink;
        impl loom_script::EntrySink for DiscardEntrySink {
            fn append_entry(
                &self,
                _namespace: &str,
                _data: serde_json::Value,
            ) -> Result<String, LoomError> {
                Ok(String::new())
            }
        }
        let config_dir = self.services.config_dir();
        let layout = config::workspace_layout_with_config_dir(&self.workspace, config_dir);
        let layer =
            packages::discover_package_layer_with_base(&layout, &self.config, base_resources);
        let capability_resources = merge_preview_resources(base_resources, &layer.resources);
        let options = loom_script::ExtensionOptions::default()
            .with_entry_sink(Arc::new(DiscardEntrySink))
            .with_extension_configs(self.config.extensions.clone())
            .with_host_capabilities(packages::host_capabilities(&capability_resources))
            .with_package_dirs(layer.dirs)
            .with_workspace_trusted(self.config.trust_project);
        let preview = loom_script::ExtensionHost::load_with_layout(layout, options);
        let mut definitions = layer.subagents;
        definitions.extend(preview.current().subagents());
        definitions
    }

    /// Reload extensions if changed, then run a registered command through the
    /// merged registry: external Lua/package commands win over built-in ones.
    /// `Ok(None)` if no extension defines `name`.
    pub async fn run_extension_command(
        &mut self,
        name: &str,
        args: &str,
    ) -> Result<Option<String>, LoomError> {
        // A user-issued command is explicit user input: it clears the
        // post-interrupt automatic-input gate and the consecutive extension
        // turn cap before the command runs.
        self.extension_runtime.note_user_prompt();
        self.reload_extensions();
        let result = self.execute_extension_command(name, args).await;
        if let Ok(Some(_)) = &result
            && self.mcp_dirty.swap(false, Ordering::SeqCst)
        {
            let _ = self.rebuild_current();
        }
        self.process_controls_keep_result(result).await
    }

    async fn execute_extension_command(
        &mut self,
        name: &str,
        args: &str,
    ) -> Result<Option<String>, LoomError> {
        #[cfg(feature = "scripting")]
        let main_scope = self.main_scope();
        #[cfg(feature = "scripting")]
        let lua_output = match self.extensions.clone() {
            Some(host) => {
                host.current()
                    .run_command_scoped(name, args, main_scope)
                    .await?
            }
            None => None,
        };
        #[cfg(not(feature = "scripting"))]
        let lua_output: Option<String> = {
            let _ = (name, args);
            None
        };
        if lua_output.is_some() {
            Ok(lua_output)
        } else {
            let snapshot = self.builtins.snapshot().clone();
            snapshot.run_command(name, args).await
        }
    }

    /// Protocol command listing for extension commands, skills, and templates.
    pub fn command_infos(&self) -> Vec<loom_protocol::results::CommandInfo> {
        extension_command_infos(
            &self.builtins,
            &self.extensions,
            &self.resources,
            &self.config,
        )
    }

    /// Loaded extension metadata and generation for `extension/list`.
    pub fn extension_infos(&self) -> (u64, Vec<loom_protocol::results::ExtensionInfo>) {
        extension_infos(&self.builtins, &self.extensions)
    }

    /// Run an extension command or render a prompt template, mapping unknown
    /// names to `ErrorKind::NotFound`.
    pub async fn run_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        // Refresh extensions and bundled package resources before resolving any
        // command so script edits and installed package changes take effect.
        self.reload_extensions();
        let result = self.resolve_command(name, args).await;
        self.process_controls_keep_result(result).await
    }

    async fn resolve_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        if let Some(output) = self.run_extension_command(name, args).await? {
            return Ok(output);
        }
        if let Some(output) = crate::commands::run_builtin_command(self, name, args).await? {
            return Ok(output);
        }
        if let Some(skill) = self.resources.skill(name) {
            return Ok(skill.body.clone());
        }
        if let Some(template) = self.resources.template(name) {
            return Ok(template.render_args(args));
        }
        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown command: {name}"),
        ))
    }

    fn provider_resolver(&self) -> ProviderResolver {
        let builtins = self.builtins.clone();
        let extensions = self.extensions.clone();
        let config = self.config.clone();
        let provider_override = self.provider_override.clone();
        let api_key_store = self.services.api_key_store();
        let header_hook = self.services.header_hook();
        Arc::new(move |resolved: &ResolvedModel| match &provider_override {
            Some(provider) => Ok(provider.clone()),
            None => select_provider(
                &builtins,
                &extensions,
                &config,
                resolved,
                api_key_store.as_ref(),
                Some(header_hook.clone()),
            ),
        })
    }

    fn subagent_context_with(
        &self,
        toolkit: Toolkit,
        builtin_tool_names: HashSet<String>,
    ) -> SubagentContext {
        self.notifications.set_owner(self.session_id.clone());
        SubagentContext {
            workspace: self.workspace.clone(),
            store: self.store.clone(),
            services: Some(self.services.clone()),
            provider: self.provider.clone(),
            provider_name: self.resolved.provider.clone(),
            model: self.resolved.model.clone(),
            params: self.resolved.params.clone(),
            config: self.config.clone(),
            session_id: self.session_id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                self.permission_mode.clone(),
                self.permission_rules.clone(),
                self.plan.clone(),
            ),
            resources: self.resources.clone(),
            toolkit,
            hooks: builtin_shared_hooks(&self.builtins),
            #[cfg(feature = "scripting")]
            extension_hooks: extension_only_hooks(&self.extensions, &self.main_scope()),
            middlewares: extension_middlewares(&self.extensions, &self.main_scope()),
            context_hook: self.builtins.context_hook(),
            provider_resolver: Some(self.provider_resolver()),
            notifications: Some(self.notifications.clone()),
            budget: self.budget.clone(),
            extension_definitions: merged_subagent_definitions(
                &self.extensions,
                &self.package_subagents,
            ),
            model_info: Some(self.resolved.info.clone()),
            builtin_tool_names,
            #[cfg(feature = "scripting")]
            extension_set: self.extensions.as_ref().map(|host| host.current()),
        }
    }

    fn subagent_context(&self) -> SubagentContext {
        self.subagent_context_with(self.toolkit.clone(), self.builtin_tool_names.clone())
    }

    pub(super) fn refresh_subagent_context(&self) {
        let _ = self.subagent.update_context(self.subagent_context());
    }

    /// Reconstruct built-ins for the given session identity and plan mode,
    /// then rebuild merged tools, hooks, middlewares, toolkit, and agent.
    /// Validation of the subagent context happens before any session state is
    /// replaced so an invalid definitions registry fails closed.
    pub(super) fn rebuild_state(
        &mut self,
        session_id: &str,
        plan: &PlanModeState,
    ) -> Result<SystemPrompt, LoomError> {
        let main_scope = self.main_scope();
        // Builtins capture the definition registry when constructed (for the
        // delegate tool description), so refresh the host before building them.
        self.subagent.update_context(self.subagent_context())?;
        let builtins = construct_builtins(
            &self.workspace,
            &self.config,
            &self.resources,
            &self.user_input_slot,
            &self.subagent,
            &self.mcp,
            &self.mcp_dirty,
            &self.provider,
            &self.resolved,
            &self.store,
            session_id,
            plan,
            &self.budget,
            &self.services,
        );
        let AssembledTools {
            tools,
            tool_origins,
            builtin_tool_names,
        } = assemble_tools(
            &self.workspace,
            extension_tools(&builtins, &self.extensions, &main_scope),
            &self.config,
        );
        let hooks = extension_hooks(&builtins, &self.extensions, &main_scope);
        let builtin_middlewares = builtins.middlewares();
        let extension_middlewares = extension_middlewares(&self.extensions, &main_scope);
        let blob_store = self.services.blob_store();
        let (agent, toolkit, system_prompt, middlewares) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            tools: &tools,
            tool_origins: &tool_origins,
            extra_groups: builtins.extra_groups(),
            resources: &self.resources,
            hooks: hooks.clone(),
            builtin_middlewares: &builtin_middlewares,
            extension_middlewares: &extension_middlewares,
            config: &self.config,
            permission_mode: &self.permission_mode,
            permission_rules: &self.permission_rules,
            permission_broker: self.permission_broker.as_ref(),
            plan,
            prompt_capture: &self.prompt_capture,
            activated_groups: &self.activated_groups,
            budget: self.budget.as_ref(),
            blob_store: &blob_store,
            config_dir: self.services.config_dir(),
        });
        let next_context = self.subagent_context_with(toolkit.clone(), builtin_tool_names.clone());
        self.subagent.validate_context(&next_context)?;
        self.services.set_header_hooks(&hooks);
        self.builtins = builtins;
        self.tools = tools;
        self.builtin_tool_names = builtin_tool_names;
        self.toolkit = toolkit;
        self.agent = agent;
        self.hooks = hooks;
        self.middlewares = middlewares;
        self.subagent.update_context(next_context)?;
        self.extension_runtime.set_steer_target(self.agent.clone());
        self.sync_extension_runtime_context();
        Ok(system_prompt)
    }

    pub(super) fn rebuild_current(&mut self) -> Result<SystemPrompt, LoomError> {
        let previous_groups =
            std::mem::replace(&mut self.activated_groups, self.toolkit.active_groups());
        let session_id = self.session_id.clone();
        let plan = self.plan.clone();
        match self.rebuild_state(&session_id, &plan) {
            Ok(system_prompt) => Ok(system_prompt),
            Err(error) => {
                self.activated_groups = previous_groups;
                Err(error)
            }
        }
    }

    pub(super) fn rebuild_current_agent(&mut self) {
        let _ = self.rebuild_current();
    }

    pub(super) fn select_provider_for(
        &self,
        resolved: &ResolvedModel,
    ) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let api_key_store = self.services.api_key_store();
        select_provider(
            &self.builtins,
            &self.extensions,
            &self.config,
            resolved,
            api_key_store.as_ref(),
            Some(self.services.header_hook()),
        )
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        let mut new_config = self.config.clone();
        new_config.model = Some(model.to_string());
        let new_catalog = config::build_catalog_with_base(
            &new_config,
            self.services.base_model_catalog().clone(),
        );
        // Catalog-known models carry their own provider; a configured or
        // persisted provider is only a fallback for ids the catalog lacks.
        if new_catalog.get(model).is_some() {
            new_config.provider = None;
        }
        let api_key_store = self.services.api_key_store();
        // An explicit `/model <id>` switch must not be shadowed by LOOM_MODEL.
        let mut new_resolved = config::resolve_model_with_env(&new_config, &new_catalog, &|key| {
            if key == "LOOM_MODEL" {
                None
            } else {
                api_key_store.get(key)
            }
        })?;
        let mut new_config = Config {
            model: Some(new_resolved.model.clone()),
            provider: Some(new_resolved.provider.clone()),
            ..new_config
        };
        new_resolved.params.thinking = config::resolved_thinking(&new_config)?;
        config::apply_selection_hooks_sync(
            &self.hooks,
            &new_catalog,
            &mut new_config,
            &mut new_resolved,
            Some("switch_model".to_string()),
            &|key| api_key_store.get(key),
        )?;
        // Bare subagent model ids resolve against the parent provider; fail
        // the switch instead of keeping stale definitions that only fail later
        // at delegation time.
        config::validate_subagent_config(&new_config, &new_catalog, &new_resolved.provider)?;
        let new_provider = match &self.provider_override {
            Some(provider) => provider.clone(),
            None => self.select_provider_for(&new_resolved)?,
        };
        let target_changed = new_resolved.model != self.resolved.model
            || new_resolved.provider != self.resolved.provider;
        if target_changed {
            self.store.append(
                &self.session_id,
                EntryKind::ModelChange {
                    model: new_resolved.model.clone(),
                    provider: Some(new_resolved.provider.clone()),
                },
            )?;
        }
        self.config = new_config;
        self.catalog = new_catalog;
        self.resolved = new_resolved;
        self.provider = new_provider;
        self.rebuild_current_agent();
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        self.extension_runtime.mark_local_user_pending(false);
        Ok(())
    }

    pub fn new_session(&mut self) -> Result<String, LoomError> {
        let session = self.store.create()?;
        let new_id = session.id;
        let old_id = self.session_id.clone();
        let old_plan = self.plan.clone();
        let old_groups = std::mem::take(&mut self.activated_groups);
        let old_pending = self.pending_steering.clone();
        let plan = PlanModeState::new(&self.workspace, &new_id);
        // Publish the new identity before rebuilding so built-ins and the
        // subagent context are constructed for the new session.
        self.session_id = new_id.clone();
        self.plan = plan.clone();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = new_id.clone();
        let system_prompt = match self.rebuild_state(&new_id, &plan) {
            Ok(system_prompt) => system_prompt,
            Err(error) => {
                self.session_id = old_id.clone();
                self.plan = old_plan;
                self.activated_groups = old_groups;
                self.pending_steering = old_pending;
                *self
                    .session_id_shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = old_id;
                let _ = self.store.delete(&new_id);
                return Err(error);
            }
        };
        if let Err(error) = append_initial_entries(
            self.store.as_ref(),
            &new_id,
            &self.resolved,
            &system_prompt,
            &tool_names_from_definitions(&self.toolkit.active_definitions()),
        ) {
            self.session_id = old_id.clone();
            self.plan = old_plan.clone();
            self.activated_groups = old_groups;
            self.pending_steering = old_pending;
            *self
                .session_id_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = old_id.clone();
            let _ = self.store.delete(&new_id);
            let _ = self.rebuild_state(&old_id, &old_plan);
            return Err(error);
        }
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        self.extension_runtime.reset_for_session();
        self.extension_runtime.set_last_trigger("user");
        self.sync_extension_runtime_context();
        self.reset_session_extension_state();
        Ok(new_id)
    }
}

#[cfg(feature = "scripting")]
fn merge_preview_resources(base: &ResourceSet, bundled: &ResourceSet) -> ResourceSet {
    let mut merged = base.clone();
    for skill in &bundled.skills {
        if let Some(existing) = merged
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill.clone();
        } else {
            merged.skills.push(skill.clone());
        }
    }
    for template in &bundled.templates {
        if let Some(existing) = merged
            .templates
            .iter_mut()
            .find(|existing| existing.name == template.name)
        {
            *existing = template.clone();
        } else {
            merged.templates.push(template.clone());
        }
    }
    merged.errors.extend(bundled.errors.iter().cloned());
    merged.skills.sort_by(|a, b| a.name.cmp(&b.name));
    merged.templates.sort_by(|a, b| a.name.cmp(&b.name));
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_build::sessions_dir;
    use loom_session::{
        EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    };
    use loom_testing::ScriptedProvider;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailSecondAppendStore {
        inner: FileSessionStore,
        appends: AtomicUsize,
    }

    impl FailSecondAppendStore {
        fn new(root: impl Into<PathBuf>) -> Self {
            Self {
                inner: FileSessionStore::new(root),
                appends: AtomicUsize::new(0),
            }
        }
    }

    impl SessionStore for FailSecondAppendStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }

        fn load(&self, id: &str) -> Result<Session, LoomError> {
            self.inner.load(id)
        }

        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }

        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            if self.appends.fetch_add(1, Ordering::SeqCst) == 1 {
                return Err(LoomError::session("injected append failure"));
            }
            self.inner.append(id, kind)
        }

        fn append_from(
            &self,
            id: &str,
            parent_id: &EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }

        fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }

        fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }

        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
    }

    #[tokio::test]
    async fn new_session_failure_restores_previous_identity_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut session =
            CodingSession::new_with_provider(&workspace, Config::default(), provider).unwrap();
        let old_id = session.session_id.clone();
        let old_plan_path = session.plan.plan_path().to_path_buf();
        let shared = session.session_id_shared.clone();
        let store = Arc::new(FailSecondAppendStore::new(sessions_dir(&workspace)));
        session.store = store.clone();

        let error = session.new_session().unwrap_err();
        assert!(error.message.contains("injected append failure"), "{error}");
        assert_eq!(session.session_id, old_id);
        assert_eq!(session.plan.plan_path(), old_plan_path);
        assert_eq!(*shared.lock().unwrap(), old_id);
        assert_eq!(
            session.subagent.snapshot().unwrap().session_id,
            old_id,
            "subagent context must still point at the surviving session"
        );
        let remaining = store.inner.list().unwrap();
        assert_eq!(remaining.len(), 1, "failed new session must be cleaned up");
        assert_eq!(remaining[0].id, old_id);
    }
}
