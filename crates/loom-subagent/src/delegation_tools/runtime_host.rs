use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use loom_artifacts::ContextHandleRef;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionMode};

use crate::budget::{
    BoundedSubagentPayload, ForegroundEnvelopeOptions, ReturnBudget, bound_subagent_payload,
    finalize_foreground_outcome, fit_spilled_subagent_payload,
};
use crate::contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, ChildSessionHandle,
    ChildSessionLauncher, ChildSessionSpec, ChildSummary, StopMode,
};
use crate::definition::{SubagentDefinition, SubagentRegistry};
use crate::execution_spec::{narrow_context_budget, narrow_spec_context_budget};
use crate::host::mode_restrictiveness;
use crate::manifest::{
    ChildReturnEnvelope, ScopedHandlePolicy, authorize_context_refs_fail_closed,
    derive_delegated_handle_policy,
};
use crate::runner::{ChildAgentRunner, SubagentProgress};
use crate::runtime::{
    BackgroundCallbacks, BackgroundHandle, ChildExecution, ChildResumeSetup, ChildTarget,
    ForegroundCallbacks, SendInputOutcome, SubAgentEventSink, SubagentLifecycleObserver,
    SubagentOutcome, SubagentRuntime,
};
use crate::tools::DELEGATE_TOOL_NAME;

use super::SubagentToolHost;

struct PolicySpillObserver {
    policies: std::sync::Weak<RwLock<HashMap<String, ScopedHandlePolicy>>>,
}

impl SubagentLifecycleObserver for PolicySpillObserver {
    fn on_parent_spill(&self, parent_id: &str, artifact: &loom_core::ArtifactRef) {
        if let Some(policies) = self.policies.upgrade()
            && let Some(policy) = policies
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(parent_id)
                .cloned()
        {
            policy.allow_handle(ContextHandleRef::Blob(artifact.id.clone()));
        }
    }
}

struct PolicyRecordingLauncher {
    inner: Arc<dyn ChildSessionLauncher>,
    runtime: Arc<SubagentRuntime>,
    root_session_id: String,
    caller_handle_policies: Arc<RwLock<HashMap<String, ScopedHandlePolicy>>>,
    caller_context_budgets: Arc<RwLock<HashMap<String, Option<usize>>>>,
    inserted_id: Mutex<Option<String>>,
}

#[async_trait]
impl ChildSessionLauncher for PolicyRecordingLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let caller_policy = self
            .caller_handle_policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&spec.parent_session_id)
            .cloned();
        let child_policy = derive_delegated_handle_policy(
            &spec.parent_session_id,
            &self.root_session_id,
            caller_policy.as_ref(),
            spec.context_manifest.as_ref(),
        )?;
        let parent_budget = self
            .caller_context_budgets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&spec.parent_session_id)
            .copied()
            .flatten();
        let child_budget = narrow_context_budget(
            parent_budget,
            spec.context_manifest
                .as_ref()
                .and_then(|manifest| manifest.context_budget),
        );
        let handle = self.inner.spawn_child(spec).await?;
        let already_tracked = self
            .runtime
            .child_status(&handle.child_session_id)
            .is_some();
        if !already_tracked && handle.child_session_id != self.root_session_id {
            let mut policies = self
                .caller_handle_policies
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let mut budgets = self
                .caller_context_budgets
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if !policies.contains_key(&handle.child_session_id)
                && !budgets.contains_key(&handle.child_session_id)
            {
                policies.insert(handle.child_session_id.clone(), child_policy);
                budgets.insert(handle.child_session_id.clone(), child_budget);
                *self.inserted_id.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(handle.child_session_id.clone());
            }
        }
        Ok(handle)
    }

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        let should_remove = {
            let mut guard = self.inserted_id.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_deref() == Some(child_session_id) {
                *guard = None;
                true
            } else {
                false
            }
        };
        if should_remove {
            self.caller_handle_policies
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(child_session_id);
            self.caller_context_budgets
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(child_session_id);
        }
        self.inner.abort_child(child_session_id).await
    }
}

/// Options controlling bounding, spill-granting, and untrusted framing for a
/// child-to-parent message delivered via `send_message` / `report_to_parent`.
#[derive(Clone, Copy, Debug)]
pub struct ChildMessageDeliveryOptions<'a> {
    pub child_session_id: &'a str,
    pub parent_session_id: &'a str,
    pub definition_name: Option<&'a str>,
    pub definition_return_budget: Option<usize>,
    pub manifest_return_budget: Option<usize>,
    pub source: &'a str,
}

/// Shared child-to-parent message delivery pipeline: narrows `base_budget` by
/// the caller's definition and manifest return budgets, spills oversized
/// payloads once into the immediate parent's blob store (granting the handle
/// to non-root parents via `on_spilled_blob`), re-fits without double-spilling
/// via [`fit_spilled_subagent_payload`], and renders the message inside
/// [`ChildReturnEnvelope::render_untrusted_markdown`].
pub async fn prepare_child_to_parent_message(
    base_budget: ReturnBudget,
    options: ChildMessageDeliveryOptions<'_>,
    text: &str,
    on_spilled_blob: impl FnOnce(&str),
) -> BoundedSubagentPayload {
    let budget = base_budget
        .narrowed_by(options.definition_return_budget)
        .narrowed_by(options.manifest_return_budget);
    let def_name = options
        .definition_name
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let mut envelope = ChildReturnEnvelope::from_plain_text(options.child_session_id, text);
    if let Some(def) = def_name {
        envelope = envelope.with_definition(def);
    }
    let rendered = envelope.render_untrusted_markdown();
    if budget.max_chars == 0 || rendered.chars().count() <= budget.max_chars {
        return BoundedSubagentPayload {
            text: rendered,
            truncated: false,
            original_chars: text.chars().count(),
            artifact: None,
        };
    }
    let raw_spilled = bound_subagent_payload(
        text,
        options.child_session_id,
        options.source,
        false,
        budget.max_chars,
        budget.blob_store.as_deref(),
    )
    .await;
    if let Some(existing_artifact) = raw_spilled.artifact.clone() {
        on_spilled_blob(&existing_artifact.id);
        let framed = if raw_spilled.truncated {
            let mut env =
                ChildReturnEnvelope::from_plain_text(options.child_session_id, &raw_spilled.text);
            if let Some(def) = def_name {
                env = env.with_definition(def);
            }
            env.render_untrusted_markdown()
        } else {
            rendered
        };
        return fit_spilled_subagent_payload(
            &framed,
            options.child_session_id,
            false,
            budget.max_chars,
            &existing_artifact,
            raw_spilled.original_chars,
        );
    }
    if raw_spilled.truncated {
        // Re-bound the framed envelope without a blob store so untrusted
        // framing and `<= budget.max_chars` are preserved without retrying a
        // missing or failing store.
        return bound_subagent_payload(
            &rendered,
            options.child_session_id,
            options.source,
            false,
            budget.max_chars,
            None,
        )
        .await;
    }
    let fallback = bound_subagent_payload(
        &rendered,
        options.child_session_id,
        options.source,
        false,
        budget.max_chars,
        budget.blob_store.as_deref(),
    )
    .await;
    if let Some(artifact) = &fallback.artifact {
        on_spilled_blob(&artifact.id);
    }
    fallback
}

/// Ready-to-use [`SubagentToolHost`] implementation over [`SubagentRuntime`].
pub struct RuntimeSubagentToolHost {
    runtime: Arc<SubagentRuntime>,
    launcher: Arc<dyn ChildSessionLauncher>,
    runner: Arc<dyn ChildAgentRunner>,
    registry: Arc<RwLock<SubagentRegistry>>,
    parent_session_id: String,
    notification_sink: ChildNotificationSink,
    events: Option<SubAgentEventSink>,
    default_background: bool,
    parent_permission_mode: Option<PermissionMode>,
    parent_tool_names: Option<BTreeSet<String>>,
    parent_read_only: bool,
    caller_handle_policies: Arc<RwLock<HashMap<String, ScopedHandlePolicy>>>,
    caller_context_budgets: Arc<RwLock<HashMap<String, Option<usize>>>>,
}

impl RuntimeSubagentToolHost {
    pub fn new(
        runtime: Arc<SubagentRuntime>,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        registry: SubagentRegistry,
        parent_session_id: impl Into<String>,
        notification_sink: ChildNotificationSink,
    ) -> Self {
        let caller_handle_policies: Arc<RwLock<HashMap<String, ScopedHandlePolicy>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let policies_weak = Arc::downgrade(&caller_handle_policies);
        runtime.add_observer(Arc::new(PolicySpillObserver {
            policies: policies_weak,
        }));
        Self {
            runtime,
            launcher,
            runner,
            registry: Arc::new(RwLock::new(registry)),
            parent_session_id: parent_session_id.into(),
            notification_sink,
            events: None,
            default_background: false,
            parent_permission_mode: None,
            parent_tool_names: None,
            parent_read_only: false,
            caller_handle_policies,
            caller_context_budgets: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn with_events(mut self, events: SubAgentEventSink) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_default_background(mut self, default_background: bool) -> Self {
        self.default_background = default_background;
        self
    }

    /// Constrain `define_subagent` so it cannot widen beyond the parent's
    /// effective permission mode.
    pub fn with_parent_permission_mode(mut self, mode: PermissionMode) -> Self {
        self.parent_permission_mode = Some(mode);
        self
    }

    /// Constrain `define_subagent` so requested `tools` must be a subset of
    /// the parent's toolset.
    pub fn with_parent_tool_names<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.parent_tool_names = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    /// Constrain `define_subagent` to `read_only = true` when the parent is
    /// read-only.
    pub fn with_parent_read_only(mut self, read_only: bool) -> Self {
        self.parent_read_only = read_only;
        self
    }

    /// Register a fail-closed [`ScopedHandlePolicy`] for `caller_session_id`
    /// so delegations originating from that session cannot grant unauthorized
    /// `context_refs` to descendants.
    pub fn with_caller_handle_policy(
        self,
        caller_session_id: impl Into<String>,
        policy: ScopedHandlePolicy,
    ) -> Self {
        self.set_caller_handle_policy(caller_session_id, policy);
        self
    }

    /// Register or replace the [`ScopedHandlePolicy`] enforced for
    /// `caller_session_id`.
    pub fn set_caller_handle_policy(
        &self,
        caller_session_id: impl Into<String>,
        policy: ScopedHandlePolicy,
    ) {
        self.caller_handle_policies
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(caller_session_id.into(), policy);
    }

    /// Remove a previously registered caller [`ScopedHandlePolicy`].
    pub fn remove_caller_handle_policy(&self, caller_session_id: &str) {
        self.caller_handle_policies
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(caller_session_id);
    }

    /// Register a context token budget ceiling for `caller_session_id` so
    /// nested delegations monotonically narrow `context_budget`.
    pub fn with_caller_context_budget(
        self,
        caller_session_id: impl Into<String>,
        budget: usize,
    ) -> Self {
        self.set_caller_context_budget(caller_session_id, Some(budget));
        self
    }

    /// Register or clear the context token budget ceiling for
    /// `caller_session_id`.
    pub fn set_caller_context_budget(
        &self,
        caller_session_id: impl Into<String>,
        budget: Option<usize>,
    ) {
        self.caller_context_budgets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(caller_session_id.into(), budget.filter(|&b| b > 0));
    }

    fn caller_context_budget(&self, caller_session_id: &str) -> Option<usize> {
        self.caller_context_budgets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(caller_session_id)
            .copied()
            .flatten()
    }

    fn narrow_spec_context_budget(&self, spec: &mut ChildSessionSpec, prompt: &str) {
        let parent_budget = self.caller_context_budget(&spec.parent_session_id);
        let _ = narrow_spec_context_budget(spec, parent_budget, prompt);
    }

    fn recording_launcher(&self) -> Arc<dyn ChildSessionLauncher> {
        Arc::new(PolicyRecordingLauncher {
            inner: Arc::clone(&self.launcher),
            runtime: Arc::clone(&self.runtime),
            root_session_id: self.parent_session_id.clone(),
            caller_handle_policies: Arc::clone(&self.caller_handle_policies),
            caller_context_budgets: Arc::clone(&self.caller_context_budgets),
            inserted_id: Mutex::new(None),
        })
    }

    fn grant_spilled_blob_to_parent(&self, parent_session_id: &str, blob_id: &str) {
        if let Some(policy) = self
            .caller_handle_policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(parent_session_id)
            .cloned()
        {
            policy.allow_handle(ContextHandleRef::Blob(blob_id.to_string()));
        }
    }

    pub fn runtime(&self) -> &Arc<SubagentRuntime> {
        &self.runtime
    }
}

#[async_trait]
impl SubagentToolHost for RuntimeSubagentToolHost {
    fn definitions(&self) -> Vec<SubagentDefinition> {
        let registry = self.registry.read().unwrap_or_else(|e| e.into_inner());
        registry
            .iter_loaded()
            .filter(|loaded| loaded.is_runnable_subagent())
            .map(|loaded| loaded.definition.clone())
            .collect()
    }

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        let registry = self.registry.read().unwrap_or_else(|e| e.into_inner());
        registry.resolve_subagent(name)
    }

    fn parent_session_id(&self) -> String {
        self.parent_session_id.clone()
    }

    fn default_background(&self) -> bool {
        self.default_background
    }

    fn authorize_context_refs(
        &self,
        caller_session_id: &str,
        context_refs: &[ContextHandleRef],
    ) -> Result<(), LoomError> {
        let policy = self
            .caller_handle_policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(caller_session_id)
            .cloned();
        authorize_context_refs_fail_closed(
            caller_session_id,
            &self.parent_session_id,
            policy.as_ref(),
            context_refs,
            || {
                Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "caller session `{caller_session_id}` has no registered handle policy to grant context_refs"
                    ),
                ))
            },
        )
    }

    async fn delegate_foreground(
        &self,
        mut spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        if let Some(manifest) = &spec.context_manifest {
            self.authorize_context_refs(&spec.parent_session_id, &manifest.context_refs)?;
        }
        self.narrow_spec_context_budget(&mut spec, prompt);
        let parent_session_id = spec.parent_session_id.clone();
        let definition = spec.definition.clone();
        let depth = spec.depth;
        let manifest_cap = spec.context_manifest.as_ref().and_then(|m| m.return_budget);
        let events_ref = self.events.as_deref();
        let launcher = self.recording_launcher();
        let resume_setup = ChildResumeSetup::new(
            spec.clone(),
            Arc::clone(&launcher),
            Arc::clone(&self.runner),
            Arc::clone(&self.notification_sink),
        )
        .with_events(self.events.clone())
        .with_progress(progress.clone());
        let mut outcome = self
            .runtime
            .delegate_with_definition(
                ChildExecution::new(launcher.as_ref(), self.runner.as_ref()),
                spec,
                prompt,
                ChildTarget::new(&definition, depth),
                cancel,
                ForegroundCallbacks {
                    progress,
                    events: events_ref,
                    resume_setup: Some(resume_setup),
                },
            )
            .await?;
        let base_budget = self.runtime.return_budget_for_parent(&parent_session_id);
        finalize_foreground_outcome(
            &mut outcome,
            base_budget,
            ForegroundEnvelopeOptions {
                definition: &definition,
                manifest_return_budget: manifest_cap,
                source: DELEGATE_TOOL_NAME,
                diff_prefix: None,
                include_session_header: false,
            },
            |blob_id| self.grant_spilled_blob_to_parent(&parent_session_id, blob_id),
        )
        .await;
        Ok(outcome)
    }

    async fn delegate_background(
        &self,
        mut spec: ChildSessionSpec,
        prompt: &str,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError> {
        if let Some(manifest) = &spec.context_manifest {
            self.authorize_context_refs(&spec.parent_session_id, &manifest.context_refs)?;
        }
        self.narrow_spec_context_budget(&mut spec, prompt);
        let definition = spec.definition.clone();
        let depth = spec.depth;
        let launcher = self.recording_launcher();
        self.runtime
            .delegate_background(
                launcher,
                self.runner.clone(),
                spec,
                prompt,
                ChildTarget::new(&definition, depth),
                BackgroundCallbacks::new(self.notification_sink.clone())
                    .with_progress(progress)
                    .with_events(self.events.clone()),
            )
            .await
    }

    async fn send_message(
        &self,
        caller_session_id: &str,
        target_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        self.runtime
            .authorize_message(caller_session_id, target_session_id)?;
        let is_child_to_parent =
            self.runtime.child_parent_id(caller_session_id).as_deref() == Some(target_session_id);
        if is_child_to_parent {
            let caller_spec = self.runtime.child_spec(caller_session_id);
            let def_name = caller_spec
                .as_ref()
                .map(|s| s.definition.name.clone())
                .filter(|name| !name.trim().is_empty());
            let def_budget = caller_spec
                .as_ref()
                .and_then(|s| s.definition.return_budget);
            let manifest_budget = caller_spec
                .as_ref()
                .and_then(|s| s.context_manifest.as_ref())
                .and_then(|m| m.return_budget);
            let base_budget = self.runtime.return_budget_for_parent(target_session_id);
            let is_root_target = target_session_id == self.parent_session_id;
            let bounded = prepare_child_to_parent_message(
                base_budget,
                ChildMessageDeliveryOptions {
                    child_session_id: caller_session_id,
                    parent_session_id: target_session_id,
                    definition_name: def_name.as_deref(),
                    definition_return_budget: def_budget,
                    manifest_return_budget: manifest_budget,
                    source: "send_message",
                },
                text,
                |blob_id| {
                    if !is_root_target {
                        self.grant_spilled_blob_to_parent(target_session_id, blob_id);
                    }
                },
            )
            .await;
            if is_root_target {
                let sink = self.notification_sink.clone();
                let notification = ChildNotification {
                    child_session_id: caller_session_id.to_string(),
                    kind: ChildNotificationKind::Message,
                    text: bounded.text,
                    definition: def_name,
                    diff_summary: None,
                };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    sink(notification);
                }));
                return Ok(SendInputOutcome::Queued);
            }
            return if steer {
                self.runtime
                    .send_input_with_outcome(target_session_id, &bounded.text)
            } else {
                self.runtime
                    .queue_input_with_outcome(target_session_id, &bounded.text)
            };
        }
        if steer {
            self.runtime
                .send_input_with_outcome(target_session_id, text)
        } else {
            self.runtime
                .queue_input_with_outcome(target_session_id, text)
        }
    }

    async fn stop_subtree(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError> {
        self.stop_subtree_with_mode(caller_session_id, child_session_id, StopMode::Kill)
            .await
    }

    async fn stop_subtree_with_mode(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        mode: StopMode,
    ) -> Result<Vec<String>, LoomError> {
        self.runtime
            .authorize_lifecycle_control(caller_session_id, child_session_id)?;
        self.runtime.stop_subtree_with_mode(child_session_id, mode)
    }

    fn list_subagents(&self, caller_session_id: &str) -> Vec<ChildSummary> {
        self.runtime.list_children(Some(caller_session_id))
    }

    async fn define_subagent(
        &self,
        _caller_session_id: &str,
        mut definition: SubagentDefinition,
    ) -> Result<SubagentDefinition, LoomError> {
        if let Some(parent_mode) = &self.parent_permission_mode {
            if let Some(child_mode) = &definition.permission_mode
                && mode_restrictiveness(child_mode) < mode_restrictiveness(parent_mode)
            {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "session-temporary subagent `{}` permission_mode `{child_mode}` cannot widen parent mode `{parent_mode}`",
                        definition.name
                    ),
                ));
            }
            if definition.permission_mode.is_none() {
                definition.permission_mode = Some(parent_mode.clone());
            }
        }
        if self.parent_read_only && !definition.read_only {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session-temporary subagent `{}` must be read_only under a read-only parent",
                    definition.name
                ),
            ));
        }
        if let Some(parent_tools) = &self.parent_tool_names {
            match &definition.tools {
                Some(requested) => {
                    for tool in requested {
                        if !parent_tools.contains(tool) {
                            return Err(LoomError::new(
                                ErrorKind::Permission,
                                format!(
                                    "session-temporary subagent `{}` cannot grant tool `{tool}` absent from parent toolset",
                                    definition.name
                                ),
                            ));
                        }
                    }
                }
                None => {
                    let mut inherited: Vec<String> = parent_tools.iter().cloned().collect();
                    inherited.sort();
                    definition.tools = Some(inherited);
                }
            }
        }
        let mut registry = self.registry.write().unwrap_or_else(|e| e.into_inner());
        let loaded = registry.register_session_temporary(definition)?;
        Ok(loaded.definition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_artifacts::BlobStore;
    use loom_core::ArtifactRef;

    struct FailingBlobStore;

    #[async_trait]
    impl BlobStore for FailingBlobStore {
        async fn put(&self, _bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
            Err(LoomError::new(ErrorKind::Internal, "blob store down"))
        }

        async fn len(&self, _artifact: &ArtifactRef) -> Result<u64, LoomError> {
            Err(LoomError::new(ErrorKind::Internal, "blob store down"))
        }

        async fn read(
            &self,
            _artifact: &ArtifactRef,
            _offset: usize,
            _limit: usize,
        ) -> Result<Vec<u8>, LoomError> {
            Err(LoomError::new(ErrorKind::Internal, "blob store down"))
        }

        async fn erase(&self, _id: &str) -> Result<bool, LoomError> {
            Err(LoomError::new(ErrorKind::Internal, "blob store down"))
        }
    }

    #[tokio::test]
    async fn prepare_child_to_parent_message_preserves_untrusted_framing_without_blob_store() {
        let budget = ReturnBudget::new(320);
        let payload = "A".repeat(800);
        let mut spilled = false;
        let out = prepare_child_to_parent_message(
            budget,
            ChildMessageDeliveryOptions {
                child_session_id: "child-1",
                parent_session_id: "parent-1",
                definition_name: Some("worker"),
                definition_return_budget: None,
                manifest_return_budget: None,
                source: "send_message",
            },
            &payload,
            |_| spilled = true,
        )
        .await;
        assert!(!spilled);
        assert!(out.truncated);
        assert!(out.artifact.is_none());
        assert!(
            out.text.contains("[untrusted subagent output"),
            "missing untrusted framing: {}",
            out.text
        );
        assert!(
            out.text.chars().count() <= 320,
            "exceeded budget: {} > 320",
            out.text.chars().count()
        );
    }

    #[tokio::test]
    async fn prepare_child_to_parent_message_preserves_untrusted_framing_on_blob_store_failure() {
        let budget = ReturnBudget::new(320).with_blob_store(Arc::new(FailingBlobStore));
        let payload = "B".repeat(800);
        let mut spilled = false;
        let out = prepare_child_to_parent_message(
            budget,
            ChildMessageDeliveryOptions {
                child_session_id: "child-2",
                parent_session_id: "parent-1",
                definition_name: Some("worker"),
                definition_return_budget: None,
                manifest_return_budget: None,
                source: "send_message",
            },
            &payload,
            |_| spilled = true,
        )
        .await;
        assert!(!spilled);
        assert!(out.truncated);
        assert!(out.artifact.is_none());
        assert!(
            out.text.contains("[untrusted subagent output"),
            "missing untrusted framing: {}",
            out.text
        );
        assert!(
            out.text.chars().count() <= 320,
            "exceeded budget: {} > 320",
            out.text.chars().count()
        );
    }
}
