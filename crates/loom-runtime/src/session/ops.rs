//! Session operations: model switching, commands, reload, branching,
//! compaction, and metadata.

use std::sync::Arc;

use loom_compaction::{CompactionHandler, CompactionRequest};
#[cfg(feature = "mcp")]
use loom_core::ErrorKind;
use loom_core::{
    CancellationToken, CompactionTrigger, ContentBlock, HookEvent, LoomError, PermissionBroker,
    PermissionMode,
};
#[cfg(feature = "extensions")]
use loom_ext::abi::{LifecycleEvent, SessionMutation};
use loom_session::{
    EntryId, EntryKind, SessionEntry, SessionTree, add_session_label, clear_session_name,
    fork_with_summary_with_budget, remove_session_label, remove_session_metadata, session_labels,
    session_metadata, session_name, session_tree, set_session_metadata, set_session_name,
    switch_leaf, switch_leaf_with_summary_with_budget,
};
use serde_json::Value;

use crate::catalog::EnvKeys;
use crate::context::EpochSwitchReason;

use super::RuntimeSession;
use super::build::compaction_middleware_resolver;
use super::compaction::{RuntimeCompactionHandler, latest_relevant_usage_and_delta};
use super::provider_ops::select_provider_with_auth;
use super::selection;

impl RuntimeSession {
    /// Name reported by the currently bound [`loom_core::ModelProvider`]
    /// implementation (for example `"unconfigured"` when running without
    /// credentials).
    pub fn active_provider_name(&self) -> &str {
        self.provider.name()
    }

    /// Whether this session was constructed with an explicit provider override
    /// that prevents live provider replacement via `switch_model` or
    /// `apply_runtime_config`.
    pub fn has_provider_override(&self) -> bool {
        self.provider_override.is_some()
    }

    /// Switch the active model, rebuild the agent, and persist a
    /// `ModelChange` entry when the resolved model or provider changed.
    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.switch_model_with_provider(model, None)
    }

    /// Switch the active model, optionally pinned to `provider` to
    /// disambiguate identical model ids across providers.
    pub fn switch_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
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
        let env_keys = self
            .hook_config
            .lifecycle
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
        let resolve_req = crate::resolver::ModelResolveRequest::switch(
            &new_config,
            &new_catalog,
            &env_keys,
            Some(&self.resolved.provider),
            model,
            provider,
            false,
            &env,
        );
        let mut new_resolved = self.services.model_resolver().resolve(&resolve_req)?;
        new_config.model = Some(new_resolved.model.clone());
        new_config.provider = Some(new_resolved.provider.clone());
        selection::apply_selection_hooks_sync(
            &self.hooks,
            &new_catalog,
            &mut new_config,
            &mut new_resolved,
            selection::SelectionContext {
                trigger: Some("switch_model".to_string()),
                base_url_env_key: self
                    .hook_config
                    .lifecycle
                    .env_keys
                    .as_ref()
                    .map(|keys| keys.base_url.as_str()),
                env: &env,
            },
        )?;
        if let Some(validator) = &self.hook_config.lifecycle.model_config_validator {
            validator.validate(&new_config, &new_catalog, &new_resolved)?;
        }
        let _ = new_config.validated_context_budget(&new_resolved.info)?;
        let (new_provider, new_provider_auth) = match &self.provider_override {
            Some(provider) => (Arc::clone(provider), self.services.provider_auth()),
            None => select_provider_with_auth(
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
        let previous_provider_auth = std::mem::replace(&mut self.provider_auth, new_provider_auth);
        if let Err(error) = self.rebuild_agent() {
            self.config = previous_config;
            self.catalog = previous_catalog;
            self.resolved = previous_resolved;
            self.provider = previous_provider;
            self.provider_auth = previous_provider_auth;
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
            self.provider_auth = previous_provider_auth;
            let _ = self.rebuild_agent();
            return Err(error);
        }
        if target_changed {
            self.request_projector.clear_epoch_anchor();
        }
        let _ = self.model_switch_slot.take();
        Ok(())
    }

    /// Replace the active runtime configuration (provider, model, base URL,
    /// provider definitions, and model overrides), rebuild catalog, provider,
    /// and agent atomically with rollback on failure, and persist a
    /// `ModelChange` entry when the model or provider changed.
    pub fn apply_runtime_config(
        &mut self,
        mut new_config: crate::config::RuntimeConfig,
    ) -> Result<(), LoomError> {
        self.permission_mode = self.live_permission_mode();
        crate::catalog::validate_providers_with_factory(
            &new_config,
            self.services.provider_factory().as_ref(),
        )?;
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
        let env_keys = self
            .hook_config
            .lifecycle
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
        let fallback_model = self.resolved.model.clone();
        let resolve_req = crate::resolver::ModelResolveRequest::startup(
            &new_config,
            &new_catalog,
            &env_keys,
            &fallback_model,
            &env,
        );
        let mut new_resolved = self.services.model_resolver().resolve(&resolve_req)?;
        selection::apply_selection_hooks_sync(
            &self.hooks,
            &new_catalog,
            &mut new_config,
            &mut new_resolved,
            selection::SelectionContext {
                trigger: Some("apply_runtime_config".to_string()),
                base_url_env_key: self
                    .hook_config
                    .lifecycle
                    .env_keys
                    .as_ref()
                    .map(|keys| keys.base_url.as_str()),
                env: &env,
            },
        )?;
        if let Some(validator) = &self.hook_config.lifecycle.model_config_validator {
            validator.validate(&new_config, &new_catalog, &new_resolved)?;
        }
        let _ = new_config.validated_context_budget(&new_resolved.info)?;
        let default_mode = self
            .hook_config
            .permissions
            .default_mode
            .as_deref()
            .unwrap_or(PermissionMode::DEFAULT)
            .trim();
        let config_mode = new_config
            .resolved_permission_mode_with_custom(default_mode, &self.custom_permission_modes)?;
        let new_permission_mode = if new_config.permission_mode == self.config.permission_mode {
            // Preserve a session-selected `/mode` when the reloaded config did
            // not explicitly change the configured mode.
            self.live_permission_mode()
        } else {
            config_mode
        };
        let mut new_permission_rules = new_config.permission_rules()?;
        super::build_policy::merge_persisted_grant_rules(
            &mut new_permission_rules,
            self.services.grant_store().as_deref(),
        )?;
        let (new_provider, new_provider_auth) = match &self.provider_override {
            Some(provider) => (Arc::clone(provider), self.services.provider_auth()),
            None => select_provider_with_auth(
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
        let provider_impl_changed = new_provider.name() != self.provider.name();
        #[cfg(feature = "mcp")]
        let mcp_trust_change = self.mcp.as_ref().and_then(|mcp| {
            (mcp.project_trusted() != new_config.trust_project)
                .then_some((mcp.project_trusted(), new_config.trust_project))
        });
        #[cfg(feature = "mcp")]
        if let Some((_, next_trusted)) = mcp_trust_change
            && let Some(mcp) = self.mcp.as_ref()
        {
            mcp.validate_project_trusted(next_trusted)?;
        }
        #[cfg(feature = "mcp")]
        let mcp_trust_rollback = if let Some((prev_trusted, next_trusted)) = mcp_trust_change
            && let Some(mcp) = self.mcp.as_mut()
        {
            mcp.set_project_trusted(next_trusted)?
                .then_some(prev_trusted)
        } else {
            None
        };
        #[cfg(feature = "mcp")]
        if mcp_trust_rollback.is_some() {
            self.sync_capability_health();
        }
        let previous_config = std::mem::replace(&mut self.config, new_config);
        let previous_catalog = std::mem::replace(&mut self.catalog, new_catalog);
        let previous_resolved = std::mem::replace(&mut self.resolved, new_resolved);
        let previous_provider = std::mem::replace(&mut self.provider, new_provider);
        let previous_provider_auth = std::mem::replace(&mut self.provider_auth, new_provider_auth);
        let previous_permission_mode =
            std::mem::replace(&mut self.permission_mode, new_permission_mode.clone());
        let previous_permission_rules = self.live_permissions.snapshot_state().rules;
        self.live_permissions
            .set_mode_and_rules(new_permission_mode.clone(), new_permission_rules);
        if let Err(error) = self.rebuild_agent() {
            #[cfg(feature = "mcp")]
            if let Some(prev_trusted) = mcp_trust_rollback
                && let Some(mcp) = self.mcp.as_mut()
            {
                let _ = mcp.set_project_trusted(prev_trusted);
            }
            self.config = previous_config;
            self.catalog = previous_catalog;
            self.resolved = previous_resolved;
            self.provider = previous_provider;
            self.provider_auth = previous_provider_auth;
            self.live_permissions.set_mode_and_rules(
                previous_permission_mode.clone(),
                previous_permission_rules.clone(),
            );
            self.permission_mode = previous_permission_mode;
            #[cfg(feature = "mcp")]
            if mcp_trust_rollback.is_some() {
                self.sync_capability_health();
            }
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
            #[cfg(feature = "mcp")]
            if let Some(prev_trusted) = mcp_trust_rollback
                && let Some(mcp) = self.mcp.as_mut()
            {
                let _ = mcp.set_project_trusted(prev_trusted);
            }
            self.config = previous_config;
            self.catalog = previous_catalog;
            self.resolved = previous_resolved;
            self.provider = previous_provider;
            self.provider_auth = previous_provider_auth;
            self.live_permissions.set_mode_and_rules(
                previous_permission_mode.clone(),
                previous_permission_rules.clone(),
            );
            self.permission_mode = previous_permission_mode;
            let _ = self.rebuild_agent();
            #[cfg(feature = "mcp")]
            if mcp_trust_rollback.is_some() {
                self.sync_capability_health();
            }
            return Err(error);
        }
        if new_permission_mode != previous_permission_mode
            && let Err(error) = self.store.append(
                &self.session_id,
                EntryKind::PermissionMode {
                    mode: new_permission_mode.as_str().to_string(),
                },
            )
        {
            #[cfg(feature = "mcp")]
            if let Some(prev_trusted) = mcp_trust_rollback
                && let Some(mcp) = self.mcp.as_mut()
            {
                let _ = mcp.set_project_trusted(prev_trusted);
            }
            self.config = previous_config;
            self.catalog = previous_catalog;
            self.resolved = previous_resolved;
            self.provider = previous_provider;
            self.provider_auth = previous_provider_auth;
            self.live_permissions.set_mode_and_rules(
                previous_permission_mode.clone(),
                previous_permission_rules.clone(),
            );
            self.permission_mode = previous_permission_mode;
            let _ = self.rebuild_agent();
            #[cfg(feature = "mcp")]
            if mcp_trust_rollback.is_some() {
                self.sync_capability_health();
            }
            return Err(error);
        }
        if target_changed || provider_impl_changed {
            self.request_projector.clear_epoch_anchor();
            self.request_projector.discard_staged();
        }
        let _ = self.model_switch_slot.take();
        Ok(())
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<(), LoomError> {
        self.set_permission_mode_live(mode)
    }

    pub fn set_permission_broker(
        &mut self,
        broker: Option<Arc<dyn PermissionBroker>>,
    ) -> Result<(), LoomError> {
        let previous = std::mem::replace(&mut self.permission_broker, broker);
        if let Err(error) = self.rebuild_agent() {
            self.permission_broker = previous;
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
        self.sync_capability_health();
        if outcome.changed {
            self.rebuild_agent()?;
            self.sync_commands_changed();
        }
        Ok(outcome)
    }

    fn summarizer_cache_prefix(&self) -> crate::SummarizerCachePrefix {
        let system = self
            .prompt_capture
            .snapshot()
            .map(|captured| captured.prompt)
            .unwrap_or_else(|| self.system_prompt.render());
        let prompt_cache_key =
            crate::provider::effective_prompt_cache(&self.config, &self.resolved)
                .then(|| crate::context::deterministic_session_cache_key(&self.session_id));
        crate::SummarizerCachePrefix {
            tools: self.toolkit.active_definitions(),
            system: Some(system),
            prompt_cache_key,
            provenance_formatter: self.provenance_formatter(),
        }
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
            let error = LoomError::cancel();
            let _ = self
                .hooks
                .emit(
                    &loom_core::ReadonlyContext::default(),
                    &HookEvent::CompactFailed {
                        error: error.message.clone(),
                    },
                )
                .await;
            return Err(error);
        }
        let prep = (|| -> Result<_, LoomError> {
            let session = self.load_session()?;
            let prev_compaction_id = session
                .current_path()?
                .into_iter()
                .rev()
                .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
                .map(|entry| entry.id.clone());
            let projected = session.project()?;
            let trigger = if force {
                CompactionTrigger::Manual
            } else {
                let rendered_system = self.system_prompt.render();
                let request = loom_core::ModelRequest {
                    model: self.resolved.model.clone(),
                    system: (!rendered_system.is_empty()).then_some(rendered_system),
                    messages: projected.clone(),
                    tools: self.toolkit.active_definitions(),
                    params: self.resolved.params.clone(),
                    ..Default::default()
                };
                let estimated_tokens = match self.request_projector.anchor_state_for_pressure() {
                    crate::context::AnchorState::Cleared
                    | crate::context::AnchorState::Anchored(_) => {
                        self.request_projector.effective_request_pressure(&request)
                    }
                    crate::context::AnchorState::SeedFromSession => {
                        let local_estimate =
                            self.request_projector.effective_request_pressure(&request);
                        let (relevant_usage, delta_tokens) =
                            latest_relevant_usage_and_delta(&session)?;
                        let anchored_estimate = relevant_usage.map_or(0, |usage| {
                            usize::try_from(usage.prompt_tokens())
                                .unwrap_or(usize::MAX)
                                .saturating_add(delta_tokens)
                        });
                        local_estimate.max(anchored_estimate)
                    }
                };
                CompactionTrigger::Threshold { estimated_tokens }
            };
            Ok((prev_compaction_id, projected, trigger))
        })();
        let (prev_compaction_id, projected, trigger) = match prep {
            Ok(values) => values,
            Err(error) => {
                let _ = self
                    .hooks
                    .emit(
                        &loom_core::ReadonlyContext::default(),
                        &HookEvent::CompactFailed {
                            error: error.message.clone(),
                        },
                    )
                    .await;
                return Err(error);
            }
        };
        match loom_compaction::run_compact_before(&self.hooks, &projected, &cancel).await {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                let _ = self
                    .hooks
                    .emit(
                        &loom_core::ReadonlyContext::default(),
                        &HookEvent::CompactFailed {
                            error: error.message.clone(),
                        },
                    )
                    .await;
                return Err(error);
            }
        }
        #[cfg(feature = "extensions")]
        let _compaction_scope = if !self.config.is_middleware_disabled("compaction") {
            self.composite_host
                .as_ref()
                .map(|host| host.scoped_contributions_guarded(self.main_scope()))
        } else {
            None
        };
        #[cfg(feature = "extensions")]
        let ext_compaction = _compaction_scope.as_ref().and_then(|scoped| {
            let grants = self
                .composite_host
                .as_ref()
                .map(|host| host.effective_grants());
            super::compaction::select_extension_compaction_handler(
                scoped.contributions(),
                grants.as_ref(),
                self.config.trust_project,
            )
        });
        #[cfg(not(feature = "extensions"))]
        let ext_compaction: Option<()> = None;
        let handler: Arc<dyn CompactionHandler> =
            if let Some(handler) = &self.hook_config.context.compaction_handler {
                Arc::clone(handler)
            } else if let Some(_ext_handler) = ext_compaction {
                #[cfg(feature = "extensions")]
                {
                    Arc::new(
                        super::compaction::AbiCompactionHandlerAdapter::new(
                            _ext_handler,
                            Arc::clone(&self.store),
                            self.live_scope_provider("compaction"),
                        )
                        .with_skill_cache(Arc::clone(&self.skill_load_cache)),
                    )
                }
                #[cfg(not(feature = "extensions"))]
                unreachable!()
            } else {
                let compaction_config = self.config.compaction_config(&self.resolved.info);
                let max_output_tokens = compaction_config.max_output_tokens;
                let cache_prefix = self.summarizer_cache_prefix();
                let summarizer = self.services.summarizer_with_cache_prefix_and_execution(
                    Arc::clone(&self.provider),
                    &self.resolved,
                    self.hook_config.context.summarizer_budget.clone(),
                    Some(cancel.clone()),
                    Some(self.config.retry.resolved()),
                    Some(cache_prefix),
                    Some(
                        loom_core::ExecutionRef::new(&self.session_id, "runtime", "compact")
                            .with_branch(Some(self.branch_id.clone())),
                    ),
                );
                let resolver = compaction_middleware_resolver(&self.compaction_middlewares);
                Arc::new(
                    RuntimeCompactionHandler::new(
                        Arc::clone(&self.store),
                        self.session_id.clone(),
                        compaction_config,
                        summarizer,
                    )
                    .with_middlewares(resolver)
                    .with_hooks(self.hooks.clone())
                    .with_skill_cache(Arc::clone(&self.skill_load_cache))
                    .with_request_projector(Arc::clone(&self.request_projector))
                    .with_thrash_state(Arc::clone(&self.compaction_thrash))
                    .with_max_output_tokens(max_output_tokens)
                    .with_before_hook(false),
                )
            };
        let replaced = match handler
            .compact(
                CompactionRequest::new(trigger, &cancel).with_instructions(instructions.as_deref()),
            )
            .await
        {
            Ok(replaced) => replaced,
            Err(error) => {
                self.error_evidence.record_compaction_error(&error.message);
                let _ = self
                    .hooks
                    .emit(
                        &loom_core::ReadonlyContext::default(),
                        &HookEvent::CompactFailed {
                            error: error.message.clone(),
                        },
                    )
                    .await;
                return Err(error);
            }
        };
        let Some(messages) = replaced else {
            return Ok(None);
        };
        self.skill_load_cache.clear();
        self.loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_with_baseline();
        self.request_projector
            .reset_epoch(EpochSwitchReason::DurableCompaction);
        self.request_projector.sync_session_leaf();
        let summary_len: usize = messages
            .iter()
            .flat_map(|m| &m.content)
            .map(|block| match block {
                ContentBlock::Text { text } => text.len(),
                _ => 0,
            })
            .sum();
        let _ = self
            .hooks
            .emit(
                &loom_core::ReadonlyContext::default(),
                &HookEvent::CompactAfter { summary_len },
            )
            .await;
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
            let _ = self.sync_branch_from_store();
            self.skill_load_cache.clear();
            if let Ok(session) = self.load_session() {
                self.error_evidence.reload_from_session(&session);
            }
            self.loop_guard_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_with_baseline();
            self.compaction_thrash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_streaks();
            self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
            super::context_controls::seed_projector_cache(
                &self.request_projector,
                self.store.as_ref(),
                &self.session_id,
            );
            self.restore_activation_from_store_and_rebuild()?;
            let session_id = self.session_id.clone();
            self.notify_branch_changed(&session_id, Some(outcome.leaf.as_str()))
                .await;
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
        let cache_prefix = self.summarizer_cache_prefix();
        let summarizer = self.services.summarizer_with_cache_prefix_and_execution(
            Arc::clone(&self.provider),
            &self.resolved,
            self.hook_config.context.summarizer_budget.clone(),
            Some(cancel),
            Some(self.config.retry.resolved()),
            Some(cache_prefix),
            Some(
                loom_core::ExecutionRef::new(&self.session_id, "runtime", "branch-summary")
                    .with_branch(Some(self.branch_id.clone())),
            ),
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
        let _ = self.sync_branch_from_store();
        self.skill_load_cache.clear();
        if let Ok(session) = self.load_session() {
            self.error_evidence.reload_from_session(&session);
        }
        self.loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_with_baseline();
        self.compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_streaks();
        self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
        super::context_controls::seed_projector_cache(
            &self.request_projector,
            self.store.as_ref(),
            &self.session_id,
        );
        self.restore_activation_from_store_and_rebuild()?;
        let session_id = self.session_id.clone();
        self.notify_branch_changed(&session_id, Some(outcome.leaf.as_str()))
            .await;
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
        let cache_prefix = self.summarizer_cache_prefix();
        let summarizer = self.services.summarizer_with_cache_prefix_and_execution(
            Arc::clone(&self.provider),
            &self.resolved,
            self.hook_config.context.summarizer_budget.clone(),
            Some(cancel),
            Some(self.config.retry.resolved()),
            Some(cache_prefix),
            Some(
                loom_core::ExecutionRef::new(&self.session_id, "runtime", "branch-summary")
                    .with_branch(Some(self.branch_id.clone())),
            ),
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
        let _ = self.sync_branch_from_store();
        self.skill_load_cache.clear();
        if let Ok(session) = self.load_session() {
            self.error_evidence.reload_from_session(&session);
        }
        self.loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_with_baseline();
        self.compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_streaks();
        self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
        super::context_controls::seed_projector_cache(
            &self.request_projector,
            self.store.as_ref(),
            &self.session_id,
        );
        self.restore_activation_from_store_and_rebuild()?;
        let session_id = self.session_id.clone();
        self.notify_branch_changed(&session_id, Some(outcome.leaf.as_str()))
            .await;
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
