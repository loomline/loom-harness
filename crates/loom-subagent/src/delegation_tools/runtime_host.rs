use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use loom_artifacts::ContextHandleRef;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionMode};

use crate::budget::{bound_subagent_payload, fit_spilled_subagent_payload};
use crate::contracts::{
    ChildNotificationSink, ChildSessionHandle, ChildSessionLauncher, ChildSessionSpec,
    ChildSummary, StopMode,
};
use crate::definition::{SubagentDefinition, SubagentRegistry};
use crate::execution_spec::narrow_context_budget;
use crate::host::mode_restrictiveness;
use crate::manifest::{ChildContextManifest, ScopedHandlePolicy};
use crate::runner::{ChildAgentRunner, SubagentProgress};
use crate::runtime::{
    BackgroundHandle, SendInputOutcome, SubAgentEventSink, SubagentOutcome, SubagentRuntime,
};
use crate::tools::DELEGATE_TOOL_NAME;

use super::SubagentToolHost;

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
        let child_policy = match caller_policy {
            Some(policy) => policy.try_for_grandchild(spec.context_manifest.as_ref())?,
            None if spec.parent_session_id == self.root_session_id => {
                ScopedHandlePolicy::from_manifest(spec.context_manifest.as_ref())
            }
            None => {
                if let Some(manifest) = &spec.context_manifest
                    && !manifest.context_refs.is_empty()
                {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "caller session `{}` has no registered handle policy to grant context_refs",
                            spec.parent_session_id
                        ),
                    ));
                }
                ScopedHandlePolicy::new()
            }
        };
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
        runtime.add_parent_spill_observer(Arc::new(move |parent_id, artifact| {
            if let Some(policies) = policies_weak.upgrade()
                && let Some(policy) = policies
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(parent_id)
                    .cloned()
            {
                policy.allow_handle(ContextHandleRef::Blob(artifact.id.clone()));
            }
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
        let requested = spec
            .context_manifest
            .as_ref()
            .and_then(|manifest| manifest.context_budget);
        let effective = narrow_context_budget(parent_budget, requested);
        if effective.is_some() {
            let manifest = spec
                .context_manifest
                .get_or_insert_with(|| ChildContextManifest::new(prompt));
            manifest.context_budget = effective;
        }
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
        if context_refs.is_empty() {
            return Ok(());
        }
        let policy = self
            .caller_handle_policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(caller_session_id)
            .cloned();
        match policy {
            Some(policy) => policy.authorize_handles(context_refs),
            None if caller_session_id == self.parent_session_id => Ok(()),
            None => Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "caller session `{caller_session_id}` has no registered handle policy to grant context_refs"
                ),
            )),
        }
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
        let mut outcome = self
            .runtime
            .delegate_with_definition(
                launcher.as_ref(),
                self.runner.as_ref(),
                spec,
                prompt,
                &definition,
                depth,
                cancel,
                progress,
                events_ref,
            )
            .await?;
        let def_name = {
            let name = definition.name.trim();
            (!name.is_empty()).then_some(name)
        };
        let mut envelope = outcome
            .result
            .resolved_envelope(&outcome.child_session_id, def_name);
        if let Some(diff) = outcome
            .result
            .diff_summary
            .as_deref()
            .filter(|d| !d.is_empty())
        {
            envelope.changes_or_outputs.push(diff.to_string());
        }
        let budget = self
            .runtime
            .return_budget_for_parent(&parent_session_id)
            .narrowed_by(definition.return_budget)
            .narrowed_by(manifest_cap);
        let rendered = envelope.render_untrusted_markdown();
        let bounded = if let Some(existing_artifact) = outcome.result.spilled_artifact.clone() {
            let original_chars = outcome
                .result
                .spilled_original_chars
                .unwrap_or_else(|| rendered.chars().count());
            self.grant_spilled_blob_to_parent(&parent_session_id, &existing_artifact.id);
            fit_spilled_subagent_payload(
                &rendered,
                &outcome.child_session_id,
                false,
                budget.max_chars,
                &existing_artifact,
                original_chars,
            )
        } else {
            let bounded = bound_subagent_payload(
                &rendered,
                &outcome.child_session_id,
                DELEGATE_TOOL_NAME,
                false,
                budget.max_chars,
                budget.blob_store.as_deref(),
            )
            .await;
            if let Some(artifact) = &bounded.artifact {
                self.grant_spilled_blob_to_parent(&parent_session_id, &artifact.id);
                outcome.result.spilled_artifact = Some(artifact.clone());
                outcome.result.spilled_original_chars = Some(bounded.original_chars);
            }
            bounded
        };
        outcome.result.final_text = bounded.text;
        outcome.result.envelope = Some(envelope);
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
                &definition,
                depth,
                progress,
                self.events.clone(),
                self.notification_sink.clone(),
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
