use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionMode};

use crate::budget::bound_subagent_payload;
use crate::contracts::{
    ChildNotificationSink, ChildSessionLauncher, ChildSessionSpec, ChildSummary, StopMode,
};
use crate::definition::{SubagentDefinition, SubagentRegistry};
use crate::host::mode_restrictiveness;
use crate::runner::{ChildAgentRunner, SubagentProgress};
use crate::runtime::{
    BackgroundHandle, SendInputOutcome, SubAgentEventSink, SubagentOutcome, SubagentRuntime,
};
use crate::tools::DELEGATE_TOOL_NAME;

use super::SubagentToolHost;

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

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = spec.definition.clone();
        let depth = spec.depth;
        let manifest_cap = spec.context_manifest.as_ref().and_then(|m| m.return_budget);
        let events_ref = self.events.as_deref();
        let mut outcome = self
            .runtime
            .delegate_with_definition(
                self.launcher.as_ref(),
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
            .return_budget()
            .narrowed_by(definition.return_budget)
            .narrowed_by(manifest_cap);
        let rendered = envelope.render_untrusted_markdown();
        let bounded = bound_subagent_payload(
            &rendered,
            &outcome.child_session_id,
            DELEGATE_TOOL_NAME,
            false,
            budget.max_chars,
            budget.blob_store.as_deref(),
        )
        .await;
        outcome.result.final_text = bounded.text;
        outcome.result.envelope = Some(envelope);
        Ok(outcome)
    }

    async fn delegate_background(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError> {
        let definition = spec.definition.clone();
        let depth = spec.depth;
        self.runtime
            .delegate_background(
                self.launcher.clone(),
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
