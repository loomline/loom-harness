//! Slice 2 child lifecycle helpers: kill-time worktree diff/cleanup,
//! turn-boundary model-switch persistence & middleware refresh, opt-in
//! narrowed approval bubbling, worktree access checks, and wake callbacks.

use std::sync::{Arc, RwLock};

use loom_core::{ErrorKind, LoomError, ModelSwitchSlot, PendingModelSwitch, PermissionBroker};
use loom_providers::ModelCapabilities;
use loom_session::{CompactionConfig, EntryKind, SessionStore, Summarizer};
use loom_subagent::{
    ChildApprovalCleanupHook, ChildServiceGrants, ChildState, ModelSwitchOutcome,
    NarrowedChildApprovalGuard,
};

use crate::config;
use crate::permission::ChildWorktreeAccess;

use super::spawn::child_metadata;
use super::worktree::{
    combine_warning_diff, format_worktree_diff, remove_worktree, worktree_diff_summary,
    worktree_path_for,
};
use super::{SubagentContext, SubagentHost};

/// Factory invoked per child session when `ChildServiceGrants::allow_approval_broker`
/// is enabled. Hosts (such as `loom-app-server`) use it to bind a real
/// `child_session_id`-scoped broker without forcing every caller through a
/// single parent broker.
pub type ChildApprovalBrokerFactory =
    Arc<dyn Fn(&str) -> Option<Arc<dyn PermissionBroker>> + Send + Sync>;

/// Removes a child turn event sender when the owning `run_turn` exits.
pub(crate) struct ChildTurnSinkGuard {
    inner: std::sync::Weak<super::HostInner>,
    child_session_id: String,
}

impl Drop for ChildTurnSinkGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner
                .child_turn_sinks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.child_session_id);
        }
    }
}

/// Shared mutable handles refreshed whenever a child's turn-boundary model
/// switch applies.
#[derive(Clone)]
pub(crate) struct ChildModelHandles {
    pub(crate) media_capabilities: Arc<RwLock<ModelCapabilities>>,
    pub(crate) compaction_config: Arc<RwLock<CompactionConfig>>,
    pub(crate) summarizer: Arc<RwLock<Arc<dyn Summarizer>>>,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) config: config::Config,
    pub(crate) services: Option<crate::session::SessionServices>,
    pub(crate) extension_set: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    pub(crate) provider_name: Arc<RwLock<String>>,
    pub(crate) rewrite_state: Arc<RwLock<loom_runtime::LiveModelRewriteState>>,
    pub(crate) context_budget: Option<usize>,
    pub(crate) projector: Arc<RwLock<Option<Arc<loom_runtime::RuntimeRequestProjector>>>>,
    pub(crate) system_prompt: Option<String>,
    pub(crate) toolkit: loom_core::Toolkit,
    pub(crate) budget: Option<Arc<loom_subagent::RolloutBudget>>,
}

pub(crate) fn build_child_model_catalog(
    config: &config::Config,
    services: Option<&crate::session::SessionServices>,
    extension_set: Option<&Arc<loom_ext_host::CompositeExtensionHost>>,
) -> loom_providers::ModelCatalog {
    let base = match services {
        Some(services) => services.build_model_catalog(config),
        None => config::build_catalog(config),
    };
    let Some(host) = extension_set else {
        return base;
    };
    let ext_models =
        loom_runtime::extension_catalog_models_from_contributions(&host.contributions());
    if ext_models.is_empty() {
        return base;
    }
    loom_runtime::try_build_catalog_with_extensions(
        &config.runtime_config(),
        base.clone(),
        &ext_models,
    )
    .unwrap_or(base)
}

impl ChildModelHandles {
    pub(crate) fn rewrite_state(&self) -> Arc<RwLock<loom_runtime::LiveModelRewriteState>> {
        Arc::clone(&self.rewrite_state)
    }

    pub(crate) fn set_projector(&self, projector: Arc<loom_runtime::RuntimeRequestProjector>) {
        *self.projector.write().unwrap_or_else(|e| e.into_inner()) = Some(projector);
    }

    pub(crate) fn apply_model_change(
        &self,
        child_session_id: &str,
        model: &str,
        provider_override: Option<&str>,
        target_provider: Option<(Arc<dyn loom_core::ModelProvider>, loom_core::ModelParams)>,
    ) {
        let provider_name = provider_override.map(str::to_string).unwrap_or_else(|| {
            self.provider_name
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        });
        if provider_override.is_some() {
            *self
                .provider_name
                .write()
                .unwrap_or_else(|e| e.into_inner()) = provider_name.clone();
        }
        let _ = self.store.append(
            child_session_id,
            EntryKind::ModelChange {
                model: model.to_string(),
                provider: Some(provider_name.clone()),
            },
        );
        let catalog = build_child_model_catalog(
            &self.config,
            self.services.as_ref(),
            self.extension_set.as_ref(),
        );
        let runtime = self.config.runtime_config();
        let model_info =
            loom_runtime::lookup_model_for_provider(&runtime, &catalog, &provider_name, model)
                .or_else(|| catalog.get(model))
                .cloned()
                .unwrap_or_else(|| config::fallback_model_info(model, &provider_name));
        let next_params = target_provider
            .as_ref()
            .map(|(_, params)| params.clone())
            .unwrap_or_else(|| {
                self.rewrite_state
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .resolved
                    .params
                    .clone()
            });
        let effective_provider = if !model_info.provider.trim().is_empty() {
            model_info.provider.clone()
        } else {
            provider_name.clone()
        };
        let mut next_runtime_config = runtime;
        next_runtime_config.model = Some(model.to_string());
        next_runtime_config.provider = Some(effective_provider.clone());
        let next_resolved = config::ResolvedModel {
            model: model.to_string(),
            provider: effective_provider.clone(),
            base_url: None,
            params: next_params.clone(),
            info: model_info.clone(),
        };
        *self
            .rewrite_state
            .write()
            .unwrap_or_else(|e| e.into_inner()) = loom_runtime::LiveModelRewriteState {
            config: next_runtime_config.clone(),
            catalog,
            resolved: next_resolved.clone(),
        };
        *self
            .media_capabilities
            .write()
            .unwrap_or_else(|e| e.into_inner()) = model_info.effective_capabilities().clone();
        let mut next_compaction =
            config::compaction_config_for_model_info(&model_info, &self.config);
        super::derive_runtime::apply_context_budget_ceiling(
            &mut next_compaction,
            self.context_budget,
        );
        if let Some(projector) = self
            .projector
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            projector.clear_epoch_anchor();
            projector.discard_staged();
            projector.clear_stale_s3_estimate();
            let mut budget = next_compaction.context_budget();
            if let Some(max_tokens) = next_params.max_tokens {
                budget = budget.with_max_output_tokens(Some(max_tokens as usize));
            }
            let input_limit = budget.input_limit();
            let soft_limit = budget.soft_limit();
            projector.set_input_limit_tokens((input_limit > 0).then_some(input_limit));
            projector.set_soft_limit_tokens((soft_limit > 0).then_some(soft_limit));
        }
        *self
            .compaction_config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = next_compaction;
        if let Some((provider, params)) = target_provider {
            let retry_config = self.config.retry.resolved();
            let resolved = config::ResolvedModel {
                model: model.to_string(),
                provider: effective_provider,
                base_url: None,
                params: params.clone(),
                info: model_info,
            };
            let prompt_cache_key =
                loom_runtime::effective_prompt_cache(&next_runtime_config, &resolved)
                    .then(|| loom_runtime::deterministic_session_cache_key(child_session_id));
            let cache_prefix = loom_runtime::SummarizerCachePrefix {
                tools: self.toolkit.active_definitions(),
                system: self.system_prompt.clone(),
                prompt_cache_key,
                provenance_formatter: Some(Arc::new(loom_runtime::DefaultProvenanceFormatter)),
            };
            let new_summarizer: Arc<dyn Summarizer> = match &self.services {
                Some(services) => services.summarizer_with_cache_prefix(
                    provider,
                    &resolved,
                    self.budget.clone(),
                    None,
                    Some(retry_config),
                    Some(cache_prefix),
                ),
                None => Arc::new(
                    crate::compaction::ProviderSummarizer::new(provider, model.to_string(), params)
                        .with_budget(self.budget.clone())
                        .with_retry(retry_config)
                        .with_cache_prefix(cache_prefix),
                ),
            };
            *self.summarizer.write().unwrap_or_else(|e| e.into_inner()) = new_summarizer;
        }
    }
}

impl SubagentHost {
    /// Configure the service grants applied to derived children.
    /// Defaults to [`ChildServiceGrants::deny_all()`].
    pub fn set_service_grants(&self, grants: ChildServiceGrants) {
        *self
            .inner
            .service_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = grants;
    }

    pub fn service_grants(&self) -> ChildServiceGrants {
        *self
            .inner
            .service_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Install an optional parent [`PermissionBroker`] used when
    /// `ChildServiceGrants::allow_approval_broker` is enabled.
    pub fn set_approval_broker(&self, broker: Option<Arc<dyn PermissionBroker>>) {
        *self
            .inner
            .parent_approval_broker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = broker;
    }

    /// Install an optional per-child broker factory used when
    /// `ChildServiceGrants::allow_approval_broker` is enabled. When set, it
    /// takes precedence over the single parent broker so hosts can bind a
    /// dedicated `RuntimeShared` broker to each `child_session_id`.
    pub fn set_child_approval_broker_factory(&self, factory: Option<ChildApprovalBrokerFactory>) {
        *self
            .inner
            .child_approval_broker_factory
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = factory;
    }

    /// Register a temporary event channel capturing live `AgentEvent`s emitted
    /// by `child_session_id` during a single-owner `ChildCodingSessionBackend` turn.
    pub(crate) fn set_child_turn_event_tx(
        &self,
        child_session_id: &str,
        tx: tokio::sync::mpsc::UnboundedSender<loom_core::AgentEvent>,
    ) -> ChildTurnSinkGuard {
        self.inner
            .child_turn_sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(child_session_id.to_string(), tx);
        ChildTurnSinkGuard {
            inner: Arc::downgrade(&self.inner),
            child_session_id: child_session_id.to_string(),
        }
    }

    /// Forward one live child event to a single-owner turn sink when present.
    /// Returns `true` when a direct turn driver consumed the event so callers
    /// skip the parent-subscription child-event forwarding path (avoiding
    /// duplicate delivery to connections subscribed to both parent and child).
    pub(crate) fn emit_child_turn_event(
        &self,
        child_session_id: &str,
        event: &loom_core::AgentEvent,
    ) -> bool {
        match event {
            loom_core::AgentEvent::ToolExecutionStart { tool_name, .. } => {
                self.record_child_activity(child_session_id, Some(format!("running {tool_name}")));
            }
            loom_core::AgentEvent::ToolExecutionEnd { .. } => {
                self.record_child_activity(child_session_id, None);
            }
            _ => {}
        }
        let tx = self
            .inner
            .child_turn_sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(child_session_id)
            .cloned();
        if let Some(tx) = tx {
            let _ = tx.send(event.clone());
            true
        } else {
            false
        }
    }

    /// Register a callback invoked whenever a child session is killed,
    /// interrupted, times out, fails, or shuts down so pending approval
    /// interactions for that `child_session_id` are cleaned up.
    pub fn add_approval_cleanup_handler(&self, hook: ChildApprovalCleanupHook) {
        self.inner
            .approval_cleanup_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hook);
    }

    /// Build the broker attached to a child agent when approval bubbling is
    /// explicitly granted. Wraps the parent broker in
    /// [`NarrowedChildApprovalGuard`] so requests carry `child_session_id` and
    /// persistent `approved_always` scopes are clamped.
    pub(crate) fn approval_broker_for_child(
        &self,
        child_session_id: &str,
    ) -> (bool, Option<Arc<dyn PermissionBroker>>) {
        let grants = self.service_grants();
        if !grants.allow_approval_broker {
            return (false, None);
        }
        let factory = self
            .inner
            .child_approval_broker_factory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(factory) = factory
            && let Some(broker) = factory(child_session_id)
        {
            let guarded: Arc<dyn PermissionBroker> =
                Arc::new(NarrowedChildApprovalGuard::new(child_session_id, broker));
            return (true, Some(guarded));
        }
        let parent = self
            .inner
            .parent_approval_broker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match parent {
            Some(broker) => {
                let guarded: Arc<dyn PermissionBroker> =
                    Arc::new(NarrowedChildApprovalGuard::new(child_session_id, broker));
                (true, Some(guarded))
            }
            None => (true, None),
        }
    }

    pub(crate) fn register_child_model_handles(
        &self,
        child_session_id: &str,
        handles: ChildModelHandles,
    ) {
        self.inner
            .child_model_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(child_session_id.to_string(), handles);
    }

    pub(crate) fn register_model_switch_slot_for_child(
        &self,
        child_session_id: &str,
        slot: ModelSwitchSlot,
    ) {
        self.inner
            .runtime
            .register_model_switch_slot(child_session_id, slot);
    }

    /// Request a mid-run or idle/paused model switch for `child_session_id`.
    ///
    /// Wraps `on_applied` so the switch persists `EntryKind::ModelChange` to
    /// the child session log and refreshes the child's `MediaMiddleware` and
    /// `CodingCompactionHandler` capabilities/config from the model catalog.
    pub fn request_child_model_switch(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        switch: PendingModelSwitch,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        self.request_child_model_switch_with_provider(
            caller_session_id,
            child_session_id,
            switch,
            None,
        )
    }

    /// Like [`Self::request_child_model_switch`], persisting `provider_name`
    /// when supplied instead of `switch.provider.name()` (for example when a
    /// host overrides the transport provider instance).
    pub fn request_child_model_switch_with_provider(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        mut switch: PendingModelSwitch,
        provider_name: Option<String>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        let target_provider = Some(
            provider_name
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| switch.provider.name().to_string()),
        );
        let target_provider_arc = Arc::clone(&switch.provider);
        let target_params = switch.params.clone();
        let user_on_applied = switch.on_applied.take();
        let inner = Arc::downgrade(&self.inner);
        let child_id = child_session_id.to_string();
        switch.on_applied = Some(Arc::new(move |model: &str| {
            if let Some(inner) = inner.upgrade() {
                let handles = inner
                    .child_model_targets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&child_id)
                    .cloned();
                if let Some(handles) = handles {
                    handles.apply_model_change(
                        &child_id,
                        model,
                        target_provider.as_deref(),
                        Some((Arc::clone(&target_provider_arc), target_params.clone())),
                    );
                } else if let Ok(root) = inner.contexts.lock() {
                    let _ = root.root.store.append(
                        &child_id,
                        EntryKind::ModelChange {
                            model: model.to_string(),
                            provider: target_provider.clone(),
                        },
                    );
                }
            }
            if let Some(cb) = &user_on_applied {
                cb(model);
            }
        }));
        self.inner
            .runtime
            .request_model_switch(caller_session_id, child_session_id, switch)
    }

    /// Register a [`loom_subagent::ChildInputWakeCallback`] so authorized
    /// messages (including media blocks) or model switches targeting an `Idle`
    /// or `Paused(QuotaExhausted)` foreground child wake/resume it on the host
    /// runtime.
    pub(crate) fn register_child_wake_callback(&self, child_session_id: &str) {
        let weak = Arc::downgrade(&self.inner);
        let callback: loom_subagent::ChildInputWakeCallback =
            Arc::new(move |id: &str, input: &loom_core::AgentInput| {
                let inner = weak.upgrade().ok_or_else(|| {
                    LoomError::new(ErrorKind::Internal, "subagent host unavailable")
                })?;
                let host = super::host_from_inner(inner);
                let child_id = id.to_string();
                let (prompt, extra_content) = loom_subagent::split_agent_input(input);
                let handle = tokio::runtime::Handle::try_current().map_err(|_| {
                    LoomError::new(
                        ErrorKind::Internal,
                        "cannot wake child without an active tokio runtime",
                    )
                })?;
                handle.spawn(async move {
                    let Ok(root) = host.context() else {
                        return;
                    };
                    let Ok(session) = root.store.load(&child_id) else {
                        return;
                    };
                    let Some(meta) = child_metadata(&session) else {
                        return;
                    };
                    let definition = meta
                        .definition_spec
                        .unwrap_or_else(|| loom_subagent::SubagentDefinition::named("subagent"));
                    let depth = meta.depth.unwrap_or(1);
                    let max_turns = definition
                        .max_turns
                        .unwrap_or(host.runtime().limits().max_turns);
                    let timeout_ms = definition.timeout_ms.filter(|&ms| ms > 0);
                    let spec = loom_subagent::ChildRunSpec {
                        child_session_id: child_id.clone(),
                        definition,
                        depth,
                        prompt,
                        max_turns,
                        timeout_ms,
                        context_manifest: meta.context_manifest,
                        extra_content,
                    };
                    let cancel = loom_core::CancellationToken::new();
                    let _ = host
                        .resume_child_with_worktree_deferred(&spec, cancel, None)
                        .await;
                });
                Ok(true)
            });
        self.inner
            .runtime
            .register_input_wake_callback(child_session_id, callback);
    }

    /// Return the diff summary (and any cleanup warning) captured when
    /// `child_session_id` transitioned permanently to `Killed`.
    pub fn kill_diff_summary(&self, child_session_id: &str) -> Option<String> {
        self.inner
            .kill_diffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(child_session_id)
            .cloned()
    }

    /// Take the diff summary captured when `child_session_id` was killed.
    pub fn take_kill_diff_summary(&self, child_session_id: &str) -> Option<String> {
        self.inner
            .kill_diffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(child_session_id)
    }

    /// Capture diff summary and delete the isolated worktree for a child that
    /// has transitioned permanently to `ChildState::Killed`.
    pub(crate) fn cleanup_killed_child(&self, child_session_id: &str) {
        self.inner
            .child_model_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(child_session_id);
        let Ok(root) = self.context() else {
            return;
        };
        let Ok(session) = root.store.load(child_session_id) else {
            return;
        };
        let Some(metadata) = child_metadata(&session) else {
            return;
        };
        let Some(parent_id) = metadata
            .parent_session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        else {
            return;
        };
        let Ok(parent_context) = self.context_for(parent_id) else {
            return;
        };
        let (started_at_ms, ended_at_ms) = self.record_child_finished(child_session_id, None);
        let mut payload = serde_json::json!({
            "record": "status",
            "child_session_id": child_session_id,
            "status": "killed",
            "ended_at_ms": ended_at_ms,
        });
        if let Some(started) = started_at_ms {
            payload["started_at_ms"] = serde_json::json!(started);
            payload["duration_ms"] = serde_json::json!(ended_at_ms.saturating_sub(started));
        }
        let _ = parent_context.store.append(
            parent_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: payload,
            },
        );
        self.notify_child_lifecycle(parent_id, child_session_id);
        let worktree_path = match metadata.worktree_path.clone() {
            Some(path) => Some(path),
            None if metadata.worktree => {
                worktree_path_for(&parent_context.workspace, child_session_id).ok()
            }
            None => None,
        };
        let Some(path) = worktree_path.as_deref().filter(|p| p.is_dir()) else {
            return;
        };
        let diff = match worktree_diff_summary(path) {
            Ok(diff) => Some(format_worktree_diff(path, &diff)),
            Err(error) => Some(format!("warning: {error}")),
        };
        let warning = remove_worktree(&parent_context.workspace, path)
            .err()
            .map(|error| format!("warning: {error}"));
        if let Some(summary) = combine_warning_diff(warning, diff) {
            self.inner
                .kill_diffs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(child_session_id.to_string(), summary);
        }
    }

    /// Build a [`ChildWorktreeAccessHook`] scoped to `owner_session_id`.
    ///
    /// Returns `Allowed` for non-running, non-killed children owned by
    /// `owner_session_id` (exempting them from `.loom/**` protection),
    /// `ConflictRunning` when the owned child is currently `Running`, and
    /// `NotOwned` for unknown, killed, or other-parent children.
    pub fn child_worktree_access_hook(
        &self,
        owner_session_id: impl Into<String>,
    ) -> crate::permission::ChildWorktreeAccessHook {
        let weak = Arc::downgrade(&self.inner);
        let owner = owner_session_id.into();
        Arc::new(move |child_session_id: &str| {
            let Some(inner) = weak.upgrade() else {
                return ChildWorktreeAccess::NotOwned;
            };
            let host = super::host_from_inner(inner);
            let live_children = host.runtime().list_children(Some(&owner));
            if let Some(summary) = live_children
                .iter()
                .find(|c| c.child_session_id == child_session_id)
            {
                return match summary.state {
                    ChildState::Running => ChildWorktreeAccess::ConflictRunning {
                        child_session_id: child_session_id.to_string(),
                    },
                    ChildState::Killed => ChildWorktreeAccess::NotOwned,
                    _ => ChildWorktreeAccess::Allowed {
                        child_session_id: child_session_id.to_string(),
                    },
                };
            }
            // Fall back to persisted child metadata for cold/idle worktrees.
            if let Ok(root) = host.context()
                && let Ok(session) = root.store.load(child_session_id)
                && let Some(meta) = child_metadata(&session)
                && meta.parent_session_id.as_deref() == Some(owner.as_str())
                && (meta.worktree || meta.worktree_path.is_some())
            {
                return ChildWorktreeAccess::Allowed {
                    child_session_id: child_session_id.to_string(),
                };
            }
            ChildWorktreeAccess::NotOwned
        })
    }

    pub(crate) fn context_model_handles(
        context: &SubagentContext,
        media_capabilities: Arc<RwLock<ModelCapabilities>>,
        compaction_config: Arc<RwLock<CompactionConfig>>,
        summarizer: Arc<RwLock<Arc<dyn Summarizer>>>,
        context_budget: Option<usize>,
        system_prompt: Option<String>,
    ) -> ChildModelHandles {
        let catalog = build_child_model_catalog(
            &context.config,
            context.services.as_ref(),
            context.extension_set.as_ref(),
        );
        let model_info = context
            .model_info
            .clone()
            .or_else(|| {
                catalog
                    .get_for_provider(&context.provider_name, &context.model)
                    .cloned()
            })
            .or_else(|| catalog.get(&context.model).cloned())
            .unwrap_or_else(|| config::fallback_model_info(&context.model, &context.provider_name));
        let rewrite_state = Arc::new(RwLock::new(loom_runtime::LiveModelRewriteState {
            config: context.config.runtime_config(),
            catalog,
            resolved: config::ResolvedModel {
                model: context.model.clone(),
                provider: context.provider_name.clone(),
                base_url: None,
                params: context.params.clone(),
                info: model_info,
            },
        }));
        ChildModelHandles {
            media_capabilities,
            compaction_config,
            summarizer,
            store: context.store.clone(),
            config: context.config.clone(),
            services: context.services.clone(),
            extension_set: context.extension_set.clone(),
            provider_name: Arc::new(RwLock::new(context.provider_name.clone())),
            rewrite_state,
            context_budget,
            projector: Arc::new(RwLock::new(None)),
            system_prompt,
            toolkit: context.toolkit.clone(),
            budget: context.budget.clone(),
        }
    }
}
