//! Session operations: model switching, commands, reload, branching,
//! compaction, and metadata.

use std::collections::HashSet;
use std::sync::Arc;

use loom_compaction::CompactionHandler;
use loom_core::{
    CancellationToken, CompactionTrigger, ErrorKind, LoomError, PermissionBroker, PermissionMode,
};
#[cfg(feature = "extensions")]
use loom_ext::abi::{CommandContext, LifecycleEvent, SessionMutation};
use loom_protocol::results::CommandInfo;
use loom_session::{
    EntryId, EntryKind, SessionEntry, SessionTree, add_session_label, clear_session_name,
    fork_with_summary_with_budget, remove_session_label, remove_session_metadata, session_labels,
    session_metadata, session_name, session_tree, set_session_metadata, set_session_name,
    switch_leaf, switch_leaf_with_summary_with_budget,
};
use serde_json::Value;

use crate::catalog::{EnvKeys, resolve_explicit_model, resolved_thinking};
use crate::context::EpochSwitchReason;

use super::RuntimeSession;
use super::build::{compaction_middleware_resolver, select_provider};
use super::compaction::{RuntimeCompactionHandler, latest_relevant_usage_and_delta};
use super::selection;

impl RuntimeSession {
    /// Switch the active model, rebuild the agent, and persist a
    /// `ModelChange` entry when the resolved model or provider changed.
    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        let mut new_config = self.config.clone();
        new_config.model = Some(model.to_string());
        #[cfg(feature = "extensions")]
        let ext_models = self
            .composite_host
            .as_ref()
            .map(|host| {
                crate::catalog::extension_catalog_models_from_contributions(&host.contributions())
            })
            .unwrap_or_default();
        #[cfg(not(feature = "extensions"))]
        let ext_models: Vec<loom_providers::ModelInfo> = Vec::new();
        let new_catalog = crate::catalog::try_build_catalog_with_extensions(
            &new_config,
            self.services.base_model_catalog().clone(),
            &ext_models,
        )?;
        // Catalog-known models carry their own provider; a configured or
        // persisted provider is only a fallback for ids the catalog lacks.
        if new_catalog.get(model).is_some() {
            new_config.provider = None;
        }
        let env_keys = self
            .hook_config
            .env_keys
            .clone()
            .unwrap_or_else(|| EnvKeys::new("", "", ""));
        let api_key_store = self.services.api_key_store();
        let env = |key: &str| {
            if key.is_empty() {
                None
            } else {
                api_key_store.get(key)
            }
        };
        let mut new_resolved =
            resolve_explicit_model(&new_config, &new_catalog, &env_keys, model, &env)?;
        let mut new_config = crate::config::RuntimeConfig {
            model: Some(new_resolved.model.clone()),
            provider: Some(new_resolved.provider.clone()),
            ..new_config
        };
        new_resolved.params.thinking = resolved_thinking(&new_config)?;
        selection::apply_selection_hooks_sync(
            &self.hooks,
            &new_catalog,
            &mut new_config,
            &mut new_resolved,
            Some("switch_model".to_string()),
            self.hook_config
                .env_keys
                .as_ref()
                .map(|keys| keys.base_url.as_str()),
            &env,
        )?;
        if let Some(validator) = &self.hook_config.model_config_validator {
            validator.validate(&new_config, &new_catalog, &new_resolved)?;
        }
        let new_provider = match &self.provider_override {
            Some(provider) => Arc::clone(provider),
            None => select_provider(
                &self.services,
                &new_config,
                &new_resolved,
                #[cfg(feature = "extensions")]
                self.composite_host.as_ref(),
                &self.hook_config,
            )?,
        };
        let target_changed = new_resolved.model != self.resolved.model
            || new_resolved.provider != self.resolved.provider;
        let previous_config = std::mem::replace(&mut self.config, new_config);
        let previous_catalog = std::mem::replace(&mut self.catalog, new_catalog);
        let previous_resolved = std::mem::replace(&mut self.resolved, new_resolved);
        let previous_provider = std::mem::replace(&mut self.provider, new_provider);
        if let Err(error) = self.rebuild_agent() {
            self.config = previous_config;
            self.catalog = previous_catalog;
            self.resolved = previous_resolved;
            self.provider = previous_provider;
            self.refresh_extension_scope();
            return Err(error);
        }
        if target_changed
            && let Err(error) = self.store.append(
                &self.session_id,
                EntryKind::ModelChange {
                    model: self.resolved.model.clone(),
                    provider: Some(self.resolved.provider.clone()),
                },
            )
        {
            self.config = previous_config;
            self.catalog = previous_catalog;
            self.resolved = previous_resolved;
            self.provider = previous_provider;
            let _ = self.rebuild_agent();
            self.refresh_extension_scope();
            return Err(error);
        }
        Ok(())
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<(), LoomError> {
        if !self.is_valid_permission_mode(mode.as_str()) {
            return Err(LoomError::config(format!(
                "unknown permission mode: {}",
                mode.as_str()
            )));
        }
        let previous = self.permission_mode.clone();
        self.permission_mode = mode;
        if let Err(error) = self.rebuild_agent() {
            self.permission_mode = previous;
            self.refresh_extension_scope();
            return Err(error);
        }
        Ok(())
    }

    pub fn set_permission_broker(
        &mut self,
        broker: Option<Arc<dyn PermissionBroker>>,
    ) -> Result<(), LoomError> {
        let previous = std::mem::replace(&mut self.permission_broker, broker);
        if let Err(error) = self.rebuild_agent() {
            self.permission_broker = previous;
            self.refresh_extension_scope();
            return Err(error);
        }
        Ok(())
    }

    pub fn is_plan_mode(&self) -> bool {
        self.plan_state
            .as_ref()
            .is_some_and(|plan| plan.is_active())
    }

    pub fn set_plan_mode(&mut self, active: bool) -> Result<(), LoomError> {
        let Some(plan) = self.plan_state.clone() else {
            if active {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "plan mode is not configured for this session",
                ));
            }
            return Ok(());
        };
        let previous = plan.is_active();
        plan.set_active(active)?;
        if let Err(error) = self.rebuild_agent() {
            let _ = plan.set_active(previous);
            self.refresh_extension_scope();
            return Err(error);
        }
        Ok(())
    }

    /// Re-check extensions, reload bundled resources when the provider reports
    /// a new generation, and rebuild the agent when anything changed. Errors
    /// are swallowed for best-effort callers; use `try_reload_extensions` to
    /// surface them.
    pub fn reload_extensions(&mut self) -> bool {
        self.try_reload_extensions().unwrap_or(false)
    }

    pub fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        self.reload_extensions_internal()
    }

    /// Commands contributed by the composite extension host.
    pub fn extension_commands(&self) -> Vec<CommandInfo> {
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut commands = Vec::new();
        #[cfg(feature = "extensions")]
        if let Some(composite) = &self.composite_host {
            for command in composite.contributions().commands() {
                let spec = command.spec();
                commands.push(CommandInfo {
                    name: spec.name,
                    description: spec.description.unwrap_or_default(),
                    kind: loom_protocol::results::CommandKind::Extension,
                    source: None,
                    argument_hint: spec.argument_hint,
                    output_action: match spec.output_mode {
                        loom_ext::abi::CommandOutputMode::SubmitToModel => {
                            loom_protocol::results::CommandOutputAction::SubmitToModel
                        }
                        loom_ext::abi::CommandOutputMode::Display
                        | loom_ext::abi::CommandOutputMode::Silent => {
                            loom_protocol::results::CommandOutputAction::Display
                        }
                    },
                    action: None,
                    hidden: spec.hidden,
                    overrides_local: spec.overrides_local,
                });
            }
        }
        commands
    }

    /// Available commands: extension commands, then host command handlers,
    /// then resource skills (`skill:<name>`) and templates. Later duplicates
    /// are skipped so the first (highest precedence) registration owns the name.
    pub fn command_infos(&self) -> Vec<CommandInfo> {
        use loom_protocol::results::{CommandKind, CommandOutputAction};
        let mut commands = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |info: CommandInfo| {
            if seen.insert(info.name.clone()) {
                commands.push(info);
            }
        };
        for command in self.extension_commands() {
            push(command);
        }
        for (name, handler) in &self.hook_config.command_handlers {
            push(CommandInfo {
                name: name.clone(),
                description: handler.description().to_string(),
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        #[cfg(feature = "mcp")]
        if self.mcp.is_some() {
            push(CommandInfo {
                name: "mcp".to_string(),
                description: crate::mcp::MCP_COMMAND_DESCRIPTION.to_string(),
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        let resources = self.resource_snapshot.resources();
        if self.hook_config.skills_config.enabled {
            for skill in &resources.skills {
                if skill.disable_slash_command {
                    continue;
                }
                push(CommandInfo {
                    name: format!("skill:{}", skill.name),
                    description: skill.description.clone(),
                    kind: CommandKind::Skill,
                    source: Some(format!("skills/{}", skill.name)),
                    argument_hint: None,
                    output_action: CommandOutputAction::SubmitToModel,
                    action: None,
                    hidden: false,
                    overrides_local: false,
                });
            }
        }
        for template in &resources.templates {
            push(CommandInfo {
                name: template.name.clone(),
                description: template.description.clone().unwrap_or_default(),
                kind: CommandKind::Template,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::SubmitToModel,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        commands
    }

    /// Drain extension load/runtime errors and newly observed resource errors.
    pub fn take_extension_errors(&mut self) -> Vec<String> {
        let mut errors = std::mem::take(&mut self.extension_errors);
        #[cfg(feature = "extensions")]
        if let Some(composite) = &self.composite_host {
            for err in composite.take_runtime_errors() {
                errors.push(format!(
                    "{} ({}): {}",
                    err.extension_id, err.runtime_kind, err.message
                ));
            }
        }
        let resources = self.resource_snapshot.resources();
        for error in &resources.errors {
            let message = error.to_string();
            if self.reported_resource_errors.insert(message.clone()) {
                errors.push(message);
            }
        }
        errors
    }

    /// Run an extension command, host command handler, built-in `/mcp`, skill
    /// body, or prompt template. Drains queued extension session controls
    /// before returning. Unknown names return `ErrorKind::NotFound`.
    pub async fn run_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        self.reload_extensions();
        let result = self.run_command_inner(name, args).await;
        self.process_controls_keep_result(result).await
    }

    async fn run_command_inner(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        let resources = self.resource_snapshot.resources();
        if let Some(skill_name) = name.strip_prefix("skill:") {
            if !self.hook_config.skills_config.enabled {
                return Err(LoomError::new(
                    ErrorKind::NotFound,
                    format!("unknown skill: {skill_name}"),
                ));
            }
            return match resources.skill(skill_name) {
                Some(skill) if !skill.disable_slash_command => {
                    self.expand_skill_for_command(skill, args).await
                }
                Some(_) => Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("skill `{skill_name}` has disable-slash-command set"),
                )),
                None => Err(LoomError::new(
                    ErrorKind::NotFound,
                    format!("unknown skill: {skill_name}"),
                )),
            };
        }
        #[cfg(feature = "extensions")]
        if let Some(composite) = self.composite_host.clone() {
            let matching = composite
                .contributions()
                .commands()
                .find(|command| command.spec().name == name)
                .cloned();
            if let Some(command) = matching {
                let scope = self.main_scope();
                let outcome = command
                    .execute(
                        args,
                        CommandContext {
                            scope,
                            cancel: CancellationToken::new(),
                        },
                    )
                    .await?;
                return Ok(outcome.output.unwrap_or_default());
            }
        }
        if let Some(handler) = self.hook_config.command_handlers.get(name) {
            return handler.handle(args).await;
        }
        #[cfg(feature = "mcp")]
        if name == "mcp" && self.mcp.is_some() {
            return Ok(self.handle_mcp_command(args).await?.output);
        }
        if self.hook_config.skills_config.enabled
            && let Some(skill) = resources.skill(name)
            && !skill.disable_slash_command
        {
            return self.expand_skill_for_command(skill, args).await;
        }
        if let Some(template) = resources.template(name) {
            return Ok(template.render_args(args));
        }
        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown command: {name}"),
        ))
    }

    /// Handle `/mcp [list|add|remove|disable|enable|reload]` for this session
    /// and rebuild the agent when the tool set changes.
    #[cfg(feature = "mcp")]
    pub async fn handle_mcp_command(
        &mut self,
        arg: &str,
    ) -> Result<crate::mcp::McpCommandOutcome, LoomError> {
        let Some(manager) = self.mcp.as_mut() else {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                "MCP is not configured for this session",
            ));
        };
        let outcome = manager.handle_command(arg).await?;
        if outcome.changed {
            self.rebuild_agent()?;
        }
        Ok(outcome)
    }

    pub async fn compact(&mut self, force: bool) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_cancel(force, CancellationToken::new())
            .await
    }

    pub async fn compact_with_cancel(
        &mut self,
        force: bool,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_options_and_cancel(force, None, cancel)
            .await
    }

    pub async fn compact_with_options_and_cancel(
        &mut self,
        force: bool,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let session = self.load_session()?;
        let prev_compaction_id = session
            .current_path()?
            .into_iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .map(|entry| entry.id.clone());
        let trigger = if force {
            CompactionTrigger::Manual
        } else {
            let (relevant_usage, delta_tokens) = latest_relevant_usage_and_delta(&session)?;
            let rendered_system = self.system_prompt.render();
            let request = loom_core::ModelRequest {
                model: self.resolved.model.clone(),
                system: (!rendered_system.is_empty()).then_some(rendered_system),
                messages: session.project()?,
                tools: self.toolkit.active_definitions(),
                params: self.resolved.params.clone(),
                ..Default::default()
            };
            let local_estimate = loom_compaction::estimate_request_tokens(&request);
            let anchored_estimate = relevant_usage.map_or(0, |usage| {
                usize::try_from(usage.prompt_tokens())
                    .unwrap_or(usize::MAX)
                    .saturating_add(delta_tokens)
            });
            CompactionTrigger::Threshold {
                estimated_tokens: local_estimate.max(anchored_estimate),
            }
        };
        let handler: Arc<dyn CompactionHandler> = match &self.hook_config.compaction_handler {
            Some(handler) => Arc::clone(handler),
            None => {
                let compaction_config = self.config.compaction_config(&self.resolved.info);
                let summarizer = self.services.summarizer(
                    Arc::clone(&self.provider),
                    &self.resolved,
                    self.hook_config.summarizer_budget.clone(),
                    Some(cancel.clone()),
                );
                let resolver = compaction_middleware_resolver(&self.compaction_middlewares);
                Arc::new(
                    RuntimeCompactionHandler::new(
                        Arc::clone(&self.store),
                        self.session_id.clone(),
                        compaction_config,
                        summarizer,
                    )
                    .with_middlewares(resolver),
                )
            }
        };
        let replaced = handler
            .compact_with_options_and_cancel(trigger, instructions.as_deref(), &cancel)
            .await?;
        if replaced.is_none() {
            return Ok(None);
        }
        self.skill_load_cache.clear();
        let latest = self.load_session()?;
        let entry = latest
            .current_path()?
            .into_iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .filter(|entry| Some(&entry.id) != prev_compaction_id.as_ref())
            .cloned();
        Ok(entry)
    }

    pub fn tree(&self) -> Result<SessionTree, LoomError> {
        let session = self.load_session()?;
        session_tree(&session)
    }

    pub async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.switch_leaf_with_cancel(entry_id, summarize, CancellationToken::new())
            .await
    }

    pub async fn switch_leaf_with_cancel(
        &mut self,
        entry_id: &str,
        summarize: bool,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            host.check_session_mutation(
                &SessionMutation::Tree {
                    target_entry_id: entry_id.to_string(),
                },
                &scope,
            )
            .await?;
        }
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            controller.jobs.cancel_session(&self.session_id).await;
        }
        if !summarize {
            let outcome = switch_leaf(self.store.as_ref(), &self.session_id, entry_id)?;
            self.skill_load_cache.clear();
            self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
            self.restore_activation_from_store_and_rebuild()?;
            #[cfg(feature = "extensions")]
            if let Some(controller) = &self.extension_controller {
                let _ = crate::extensions::recover_abandoned_jobs(
                    self.store.as_ref(),
                    &self.session_id,
                    controller.jobs.log_namespace(),
                );
            }
            #[cfg(feature = "extensions")]
            if let Some(host) = &self.composite_host {
                let scope = self.main_scope();
                let _ = host
                    .dispatch_lifecycle(
                        LifecycleEvent::SessionTreeNavigated {
                            leaf_id: entry_id.to_string(),
                        },
                        scope,
                    )
                    .await;
            }
            return Ok(summary_text(outcome.summary_entry));
        }
        let summarizer = self.services.summarizer(
            Arc::clone(&self.provider),
            &self.resolved,
            self.hook_config.summarizer_budget.clone(),
            Some(cancel),
        );
        let compaction = self.config.compaction_config(&self.resolved.info);
        let budget = (compaction.context_window > 0).then(|| compaction.input_budget());
        let outcome = switch_leaf_with_summary_with_budget(
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            budget,
            summarizer.as_ref(),
        )
        .await?;
        self.skill_load_cache.clear();
        self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
        self.restore_activation_from_store_and_rebuild()?;
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            let _ = crate::extensions::recover_abandoned_jobs(
                self.store.as_ref(),
                &self.session_id,
                controller.jobs.log_namespace(),
            );
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = &self.composite_host {
            let scope = self.main_scope();
            let _ = host
                .dispatch_lifecycle(
                    LifecycleEvent::SessionTreeNavigated {
                        leaf_id: entry_id.to_string(),
                    },
                    scope,
                )
                .await;
        }
        Ok(summary_text(outcome.summary_entry))
    }

    pub async fn fork(&mut self, entry_id: &str) -> Result<Option<String>, LoomError> {
        self.fork_with_cancel(entry_id, CancellationToken::new())
            .await
    }

    pub async fn fork_with_cancel(
        &mut self,
        entry_id: &str,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            host.check_session_mutation(
                &SessionMutation::Fork {
                    from_entry_id: entry_id.to_string(),
                },
                &scope,
            )
            .await?;
        }
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            controller.jobs.cancel_session(&self.session_id).await;
        }
        let summarizer = self.services.summarizer(
            Arc::clone(&self.provider),
            &self.resolved,
            self.hook_config.summarizer_budget.clone(),
            Some(cancel),
        );
        let compaction = self.config.compaction_config(&self.resolved.info);
        let budget = (compaction.context_window > 0).then(|| compaction.input_budget());
        let outcome = fork_with_summary_with_budget(
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            budget,
            summarizer.as_ref(),
        )
        .await?;
        self.skill_load_cache.clear();
        self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
        self.restore_activation_from_store_and_rebuild()?;
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            let _ = crate::extensions::recover_abandoned_jobs(
                self.store.as_ref(),
                &self.session_id,
                controller.jobs.log_namespace(),
            );
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = &self.composite_host {
            let scope = self.main_scope();
            let _ = host
                .dispatch_lifecycle(
                    LifecycleEvent::SessionForked {
                        new_session_id: self.session_id.clone(),
                    },
                    scope,
                )
                .await;
        }
        Ok(summary_text(outcome.summary_entry))
    }

    pub fn session_name(&self) -> Result<Option<String>, LoomError> {
        let session = self.load_session()?;
        Ok(session_name(&session))
    }

    pub fn set_session_name(&self, name: &str) -> Result<EntryId, LoomError> {
        let entry = set_session_name(self.store.as_ref(), &self.session_id, name)?;
        Ok(entry.id)
    }

    pub fn clear_session_name(&self) -> Result<EntryId, LoomError> {
        let entry = clear_session_name(self.store.as_ref(), &self.session_id)?;
        Ok(entry.id)
    }

    pub fn session_labels(&self) -> Result<Vec<String>, LoomError> {
        let session = self.load_session()?;
        Ok(session_labels(&session))
    }

    pub fn add_session_label(&self, label: &str) -> Result<EntryId, LoomError> {
        let entry = add_session_label(self.store.as_ref(), &self.session_id, label)?;
        Ok(entry.id)
    }

    pub fn remove_session_label(&self, label: &str) -> Result<EntryId, LoomError> {
        let entry = remove_session_label(self.store.as_ref(), &self.session_id, label)?;
        Ok(entry.id)
    }

    pub fn session_metadata(
        &self,
        namespace: &str,
    ) -> Result<std::collections::BTreeMap<String, Value>, LoomError> {
        let session = self.load_session()?;
        Ok(session_metadata(&session, namespace))
    }

    pub fn set_session_metadata(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> Result<EntryId, LoomError> {
        let entry =
            set_session_metadata(self.store.as_ref(), &self.session_id, namespace, key, value)?;
        Ok(entry.id)
    }

    pub fn remove_session_metadata(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<EntryId, LoomError> {
        let entry = remove_session_metadata(self.store.as_ref(), &self.session_id, namespace, key)?;
        Ok(entry.id)
    }
}

fn summary_text(entry: Option<SessionEntry>) -> Option<String> {
    entry.and_then(|entry| match entry.kind {
        EntryKind::BranchSummary { summary, .. } => Some(summary),
        _ => None,
    })
}
