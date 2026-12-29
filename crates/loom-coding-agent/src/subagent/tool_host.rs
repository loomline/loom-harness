//! [`loom_subagent::SubagentToolHost`] implementation for [`SubagentHost`] and
//! coding-agent's thin worktree-aware wrapper over [`loom_subagent::DelegateTool`].

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use loom_artifacts::{BlobStore, ContextHandleRef};
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, LoomError, PermissionMode, Tool, ToolAnnotations,
    ToolContext, ToolExposure, ToolResult, ToolScope,
};
use loom_subagent::{
    BackgroundHandle, ChildSessionSpec, ChildSummary, DELEGATE_TOOL_NAME, DefinitionSource,
    DelegateTool, ScopedHandlePolicy, SendInputOutcome, StopMode, SubagentDefinition,
    SubagentOutcome, SubagentProgress, SubagentToolHost, bound_subagent_payload,
    fit_spilled_subagent_payload,
};
use serde_json::{Value, json};

use super::telemetry::telemetry_status_event_sink;
use super::worktree::worktree_path_for;
use super::{SubagentContext, SubagentHost};

fn mode_restrictiveness(mode: &PermissionMode) -> u8 {
    match mode.as_str() {
        PermissionMode::BYPASS => 0,
        PermissionMode::GUARDED => 1,
        PermissionMode::ACCEPT_EDITS => 2,
        PermissionMode::DEFAULT => 3,
        PermissionMode::DONT_ASK => 4,
        _ => 4,
    }
}

fn workspace_blob_store(context: &SubagentContext) -> Arc<dyn BlobStore> {
    match &context.services {
        Some(services) => services.blob_store_for_workspace(&context.workspace),
        None => Arc::new(crate::artifacts::FileBlobStore::for_layout(
            &crate::config::workspace_layout(&context.workspace),
        )),
    }
}

/// Thin adapter carrying coding-agent's per-call `worktree` option into
/// [`SubagentHost`]'s [`SubagentToolHost`] methods so `loom-subagent` stays
/// free of git/worktree assumptions.
struct WorktreeScopedToolHost {
    host: SubagentHost,
    worktree: bool,
}

#[async_trait]
impl SubagentToolHost for WorktreeScopedToolHost {
    fn definitions(&self) -> Vec<SubagentDefinition> {
        self.host.definitions()
    }

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.host.resolve_definition(name)
    }

    fn parent_session_id(&self) -> String {
        self.host.parent_session_id()
    }

    fn default_background(&self) -> bool {
        self.host.default_background()
    }

    fn authorize_context_refs(
        &self,
        caller_session_id: &str,
        context_refs: &[ContextHandleRef],
    ) -> Result<(), LoomError> {
        self.host
            .authorize_context_refs(caller_session_id, context_refs)
    }

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        self.host
            .delegate_foreground_with_worktree(spec, prompt, self.worktree, cancel, progress)
            .await
    }

    async fn delegate_background(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError> {
        self.host
            .delegate_background(spec, prompt, self.worktree, progress)
            .await
    }

    async fn send_message(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        self.host
            .send_message_with_steer(caller_session_id, child_session_id, text, steer)
    }

    async fn stop_subtree(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError> {
        self.host
            .stop_subtree(caller_session_id, child_session_id)
            .await
    }

    async fn stop_subtree_with_mode(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        mode: StopMode,
    ) -> Result<Vec<String>, LoomError> {
        self.host
            .stop_subtree_with_mode(caller_session_id, child_session_id, mode)
            .await
    }

    fn list_subagents(&self, caller_session_id: &str) -> Vec<ChildSummary> {
        self.host.list_subagents(caller_session_id)
    }

    async fn define_subagent(
        &self,
        caller_session_id: &str,
        definition: SubagentDefinition,
    ) -> Result<SubagentDefinition, LoomError> {
        self.host
            .define_subagent(caller_session_id, definition)
            .await
    }
}

/// Thin wrapper around [`loom_subagent::DelegateTool`] adding coding-agent's
/// `worktree` schema flag while delegating all validation, manifest building,
/// return bounding, and execution to `loom-subagent`.
pub struct CodingDelegateTool {
    host: SubagentHost,
    depth: usize,
    parent_session_id: Option<String>,
    caller_handle_policy: Option<ScopedHandlePolicy>,
    description: String,
    parameters: Value,
}

impl CodingDelegateTool {
    pub fn new(host: SubagentHost) -> Self {
        Self::at_depth(host, 0)
    }

    pub fn at_depth(host: SubagentHost, depth: usize) -> Self {
        let inner = DelegateTool::at_depth(Arc::new(host.clone()), depth);
        let mut parameters = inner.parameters();
        if let Some(props) = parameters
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            props.insert(
                "worktree".to_string(),
                json!({
                    "type": "boolean",
                    "description": "Run the subagent in an isolated git worktree at .loom/worktrees/<session>; defaults to sharing the workspace."
                }),
            );
        }
        let description = format!(
            "{}\nSet worktree=true to isolate writes in a git worktree.",
            inner.description()
        );
        Self {
            host,
            depth,
            parent_session_id: None,
            caller_handle_policy: None,
            description,
            parameters,
        }
    }

    pub fn with_parent_session(mut self, session_id: impl Into<String>) -> Self {
        self.parent_session_id = Some(session_id.into());
        self
    }

    pub fn with_caller_handle_policy(mut self, policy: ScopedHandlePolicy) -> Self {
        self.caller_handle_policy = Some(policy);
        self
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

pub(crate) fn coding_delegate_tool_at_depth(
    host: SubagentHost,
    depth: usize,
    parent_session_id: Option<String>,
    caller_handle_policy: Option<ScopedHandlePolicy>,
) -> Arc<dyn Tool> {
    let mut tool = CodingDelegateTool::at_depth(host, depth);
    if let Some(parent_id) = parent_session_id {
        tool = tool.with_parent_session(parent_id);
    }
    if let Some(policy) = caller_handle_policy {
        tool = tool.with_caller_handle_policy(policy);
    }
    Arc::new(tool)
}

#[async_trait]
impl Tool for CodingDelegateTool {
    fn name(&self) -> &str {
        DELEGATE_TOOL_NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn scope(&self) -> ToolScope {
        ToolScope::All
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, mut args: Value, ctx: ToolContext) -> ToolResult {
        let worktree = args
            .as_object_mut()
            .and_then(|map| map.remove("worktree"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let scoped = Arc::new(WorktreeScopedToolHost {
            host: self.host.clone(),
            worktree,
        });
        let mut inner = DelegateTool::at_depth(scoped, self.depth);
        if let Some(parent_id) = &self.parent_session_id {
            inner = inner.with_parent_session(parent_id.clone());
        }
        if let Some(policy) = &self.caller_handle_policy {
            inner = inner.with_caller_handle_policy(policy.clone());
        }
        let mut result = inner.execute(args, ctx).await;
        if !result.is_error
            && let Some(loom_core::ContentBlock::Text { text }) = result.content.first_mut()
            && text.contains("status: running (background)")
        {
            if worktree
                && !text.contains("worktree:")
                && let Some(child_id) = text
                    .lines()
                    .find_map(|line| line.strip_prefix("subagent session: "))
                    .map(str::trim)
                && let Ok(root) = self.host.context()
                && let Ok(path) = worktree_path_for(&root.workspace, child_id)
            {
                text.push_str(&format!("\nworktree: {}", path.display()));
            }
            if !text.contains("you will be notified when it completes") {
                text.push_str("\nyou will be notified when it completes");
            }
        }
        result
    }
}

impl SubagentHost {
    pub(crate) async fn delegate_foreground_with_worktree(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        worktree: bool,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = spec.definition.clone();
        let depth = spec.depth;
        let parent_session_id = spec.parent_session_id.clone();
        if let Some(manifest) = &spec.context_manifest {
            self.authorize_context_refs_for(&parent_session_id, &manifest.context_refs)?;
        }
        let manifest_cap = spec.context_manifest.as_ref().and_then(|m| m.return_budget);
        let context = self.context_for(&parent_session_id)?;
        let blob_store = self
            .blob_store_for_parent(&parent_session_id)
            .unwrap_or_else(|| workspace_blob_store(&context));
        let runtime = self.runtime();
        if runtime.return_budget().blob_store.is_none() {
            runtime.set_blob_store(Some(workspace_blob_store(&context)));
        }
        let events = telemetry_status_event_sink(
            self.clone(),
            context.store.clone(),
            parent_session_id.clone(),
            None,
        );
        let launcher = self.foreground_launcher(worktree);
        let runner = self.background_runner(worktree);
        let mut outcome = runtime
            .delegate_with_definition(
                launcher.as_ref(),
                runner.as_ref(),
                spec,
                prompt,
                &definition,
                depth,
                cancel,
                progress,
                Some(events.as_ref()),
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
            envelope
                .changes_or_outputs
                .push(format!("--- subagent diff ---\n{diff}"));
        }
        let budget = runtime
            .return_budget()
            .narrowed_by(definition.return_budget)
            .narrowed_by(manifest_cap);
        let rendered = format!(
            "subagent session: {}\n{}",
            outcome.child_session_id,
            envelope.render_untrusted_markdown()
        );
        let bounded = if let Some(existing_artifact) = outcome.result.spilled_artifact.clone() {
            let original_chars = outcome
                .result
                .spilled_original_chars
                .unwrap_or_else(|| rendered.chars().count());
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
                Some(blob_store.as_ref()),
            )
            .await;
            if let Some(artifact) = &bounded.artifact {
                outcome.result.spilled_artifact = Some(artifact.clone());
                outcome.result.spilled_original_chars = Some(bounded.original_chars);
            }
            bounded
        };
        outcome.result.final_text = bounded.text;
        outcome.result.envelope = Some(envelope);
        Ok(outcome)
    }
}

#[async_trait]
impl SubagentToolHost for SubagentHost {
    fn definitions(&self) -> Vec<SubagentDefinition> {
        self.registry()
            .iter_loaded()
            .filter(|loaded| loaded.is_runnable_subagent())
            .map(|loaded| loaded.definition.clone())
            .collect()
    }

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.registry().resolve_subagent(name)
    }

    fn parent_session_id(&self) -> String {
        self.snapshot()
            .map(|root| root.session_id)
            .unwrap_or_default()
    }

    fn default_background(&self) -> bool {
        self.snapshot()
            .is_some_and(|root| root.config.subagent.resolved_default_background())
    }

    fn authorize_context_refs(
        &self,
        caller_session_id: &str,
        context_refs: &[ContextHandleRef],
    ) -> Result<(), LoomError> {
        self.authorize_context_refs_for(caller_session_id, context_refs)
    }

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        self.delegate_foreground_with_worktree(spec, prompt, false, cancel, progress)
            .await
    }

    async fn delegate_background(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError> {
        SubagentHost::delegate_background(self, spec, prompt, false, progress).await
    }

    async fn send_message(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        self.send_message_with_steer(caller_session_id, child_session_id, text, steer)
    }

    async fn stop_subtree(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError> {
        self.stop_subtree_from(caller_session_id, child_session_id)
    }

    async fn stop_subtree_with_mode(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        mode: StopMode,
    ) -> Result<Vec<String>, LoomError> {
        self.stop_subtree_with_mode_from(caller_session_id, child_session_id, mode)
    }

    fn list_subagents(&self, caller_session_id: &str) -> Vec<ChildSummary> {
        self.runtime().list_children(Some(caller_session_id))
    }

    async fn define_subagent(
        &self,
        caller_session_id: &str,
        mut definition: SubagentDefinition,
    ) -> Result<SubagentDefinition, LoomError> {
        let caller = self.context_for(caller_session_id)?;
        let parent_mode = caller.permission_snapshot.effective_mode();
        if let Some(child_mode) = &definition.permission_mode
            && mode_restrictiveness(child_mode) < mode_restrictiveness(&parent_mode)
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
            definition.permission_mode = Some(parent_mode);
        }
        if caller.permission_snapshot.is_plan_mode() && !definition.read_only {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session-temporary subagent `{}` must be read_only under a read-only parent",
                    definition.name
                ),
            ));
        }
        let parent_tools: BTreeSet<String> = caller
            .toolkit
            .all_tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect();
        if !parent_tools.is_empty() {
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
                    definition.tools = Some(parent_tools.into_iter().collect());
                }
            }
        }
        let mut registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let loaded = registry.register_session_temporary(definition)?;
        drop(registry);
        let mut report = self
            .inner
            .discovery_report
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if matches!(loaded.source, DefinitionSource::SessionTemporary) {
            report.entries.push(loaded.clone());
        }
        Ok(loaded.definition)
    }
}
