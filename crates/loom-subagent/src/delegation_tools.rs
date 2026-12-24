//! Reusable, host-neutral delegation tools backed by [`SubagentToolHost`].
//!
//! Secondary hosts can register, rename, wrap, or omit these tools without
//! depending on `loom-coding-agent`.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_artifacts::parse_context_handle_ref;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, LoomError, PermissionMode, Tool, ToolContext,
    ToolResult, parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::budget::bound_subagent_payload;
use crate::contracts::{
    ChildNotificationSink, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildSummary,
};
use crate::definition::{SubagentDefinition, SubagentRegistry};
use crate::host::mode_restrictiveness;
use crate::runner::{ChildAgentRunner, SubagentProgress};
use crate::runtime::{
    BackgroundHandle, SendInputOutcome, SubAgentEventSink, SubagentOutcome, SubagentRuntime,
};
use crate::tools::DELEGATE_TOOL_NAME;

pub const SEND_MESSAGE_TOOL_NAME: &str = "send_message";
pub const STOP_SUBAGENT_TOOL_NAME: &str = "stop_subagent";
pub const LIST_SUBAGENTS_TOOL_NAME: &str = "list_subagents";

/// Object-safe seam backing the reusable delegation tools in `loom-subagent`.
#[async_trait]
pub trait SubagentToolHost: Send + Sync {
    fn definitions(&self) -> Vec<SubagentDefinition>;

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError>;

    fn parent_session_id(&self) -> String;

    fn default_background(&self) -> bool {
        false
    }

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError>;

    async fn delegate_background(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError>;

    /// Send input to a child. Queue by default (`steer == false`); interrupt
    /// in-flight work only when `steer == true`.
    async fn send_message(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError>;

    /// Stop `child_session_id` and its running descendant subtree.
    async fn stop_subtree(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError>;

    /// List tracked children visible to `caller_session_id`.
    fn list_subagents(&self, caller_session_id: &str) -> Vec<ChildSummary>;

    /// Register an immutable, session-temporary subagent definition.
    /// Hosts that omit this capability keep the default unsupported error.
    async fn define_subagent(
        &self,
        _caller_session_id: &str,
        _definition: SubagentDefinition,
    ) -> Result<SubagentDefinition, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "host does not support define_subagent",
        ))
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
        child_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        if self.runtime.child_status(child_session_id).is_some()
            && !self
                .runtime
                .is_descendant_of(caller_session_id, child_session_id)
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session `{caller_session_id}` is not authorized to message child `{child_session_id}`"
                ),
            ));
        }
        if steer {
            self.runtime.send_input_with_outcome(child_session_id, text)
        } else {
            self.runtime
                .queue_input_with_outcome(child_session_id, text)
        }
    }

    async fn stop_subtree(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError> {
        if self.runtime.child_status(child_session_id).is_some()
            && !self
                .runtime
                .is_descendant_of(caller_session_id, child_session_id)
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session `{caller_session_id}` is not authorized to stop child `{child_session_id}`"
                ),
            ));
        }
        self.runtime.stop_subtree(child_session_id)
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

fn format_definition_list(definitions: &[SubagentDefinition]) -> String {
    if definitions.is_empty() {
        return "none".to_string();
    }
    definitions
        .iter()
        .map(|def| {
            let desc = def.description.trim();
            if desc.is_empty() {
                def.name.clone()
            } else {
                format!("{}: {desc}", def.name)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn brief_name(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(48).collect();
    if truncated.is_empty() {
        "subagent".to_string()
    } else {
        truncated
    }
}

#[derive(Debug, Deserialize)]
struct DelegateArgs {
    prompt: String,
    subagent: String,
    #[serde(default)]
    run_in_background: Option<bool>,
    #[serde(default)]
    context_refs: Vec<String>,
    #[serde(default)]
    constraints: Vec<String>,
    #[serde(default)]
    completion_criteria: Vec<String>,
    #[serde(default)]
    return_contract: Option<String>,
    #[serde(default)]
    return_budget: Option<usize>,
}

/// Host-neutral delegation tool registering as `delegate` by default.
pub struct DelegateTool {
    name: String,
    host: Arc<dyn SubagentToolHost>,
    depth: usize,
    parent_session_id: Option<String>,
    description: String,
}

impl DelegateTool {
    pub fn new(host: Arc<dyn SubagentToolHost>) -> Self {
        Self::at_depth(host, 0)
    }

    pub fn at_depth(host: Arc<dyn SubagentToolHost>, depth: usize) -> Self {
        let defs = format_definition_list(&host.definitions());
        let description = format!(
            "Delegate a bounded task to a fresh subagent.\nAvailable subagent definitions:\n{defs}"
        );
        Self {
            name: DELEGATE_TOOL_NAME.to_string(),
            host,
            depth,
            parent_session_id: None,
            description,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_parent_session(mut self, session_id: impl Into<String>) -> Self {
        self.parent_session_id = Some(session_id.into());
        self
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "Task brief for the child session." },
                "subagent": { "type": "string", "description": "Required name of an enabled subagent definition." },
                "run_in_background": { "type": "boolean", "description": "Run asynchronously and return a child handle immediately." },
                "context_refs": { "type": "array", "items": { "type": "string" }, "description": "Canonical authorized handles (`blob:<sha256>` or `entry:<id>`)." },
                "constraints": { "type": "array", "items": { "type": "string" } },
                "completion_criteria": { "type": "array", "items": { "type": "string" } },
                "return_contract": { "type": "string" },
                "return_budget": { "type": "integer", "minimum": 1 }
            },
            "required": ["prompt", "subagent"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<DelegateArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if args.prompt.trim().is_empty() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            );
        }
        let subagent_name = args.subagent.trim();
        if subagent_name.is_empty() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "delegation requires a non-empty `subagent` name",
            );
        }
        let definition = match self.host.resolve_definition(subagent_name) {
            Ok(definition) => definition,
            Err(error) => {
                return ToolResult::with_error(
                    error.clone(),
                    format!("delegation failed: {error}"),
                );
            }
        };
        let mut parsed_refs = Vec::with_capacity(args.context_refs.len());
        for raw_handle in &args.context_refs {
            match parse_context_handle_ref(raw_handle) {
                Ok(parsed) => parsed_refs.push(parsed),
                Err(error) => {
                    return ToolResult::with_error(
                        error.clone(),
                        format!("delegation failed: {error}"),
                    );
                }
            }
        }
        let mut manifest = crate::manifest::ChildContextManifest::new(&args.prompt)
            .with_context_refs(parsed_refs)
            .with_constraints(args.constraints)
            .with_completion_criteria(args.completion_criteria);
        if let Some(contract) = args.return_contract {
            manifest = manifest.with_return_contract(contract);
        }
        if let Some(budget) = args.return_budget {
            manifest = manifest.with_return_budget(budget);
        }
        let parent_session_id = self
            .parent_session_id
            .clone()
            .unwrap_or_else(|| self.host.parent_session_id());
        let depth = self.depth + 1;
        let spec = ChildSessionSpec::new(parent_session_id, ChildSessionMode::Fresh)
            .with_name(brief_name(&args.prompt))
            .with_definition(definition)
            .with_depth(depth)
            .with_context_manifest(manifest);
        let updates = ctx.updates.clone();
        let progress: SubagentProgress = Arc::new(move |update: Value| {
            if let Some(sender) = &updates {
                sender.send(update);
            }
        });
        let background = args
            .run_in_background
            .or(spec.definition.background)
            .unwrap_or_else(|| self.host.default_background());
        if background {
            return match self
                .host
                .delegate_background(spec, &args.prompt, Some(progress))
                .await
            {
                Ok(handle) => ToolResult::text(format!(
                    "subagent session: {}\nstatus: running (background)",
                    handle.child_session_id
                )),
                Err(error) => {
                    ToolResult::with_error(error.clone(), format!("delegation failed: {error}"))
                }
            };
        }
        match self
            .host
            .delegate_foreground(spec, &args.prompt, ctx.cancel.clone(), Some(progress))
            .await
        {
            Ok(outcome) => ToolResult::text(outcome.result.final_text),
            Err(error) => {
                ToolResult::with_error(error.clone(), format!("delegation failed: {error}"))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct SendMessageArgs {
    child_session_id: String,
    text: String,
    #[serde(default)]
    steer: bool,
}

/// Host-neutral follow-up messaging tool (`queue` by default, `steer: true` to interrupt).
pub struct SendMessageTool {
    name: String,
    host: Arc<dyn SubagentToolHost>,
    caller_session_id: Option<String>,
}

impl SendMessageTool {
    pub fn new(host: Arc<dyn SubagentToolHost>) -> Self {
        Self {
            name: SEND_MESSAGE_TOOL_NAME.to_string(),
            host,
            caller_session_id: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_caller_session(mut self, session_id: impl Into<String>) -> Self {
        self.caller_session_id = Some(session_id.into());
        self
    }
}

#[async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Send a message to a child subagent. Queues for the next safe boundary by default; set steer=true to interrupt in-flight work."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child_session_id": { "type": "string" },
                "text": { "type": "string" },
                "steer": { "type": "boolean", "default": false, "description": "Interrupt in-flight work immediately instead of queueing." }
            },
            "required": ["child_session_id", "text"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<SendMessageArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let caller = self
            .caller_session_id
            .clone()
            .unwrap_or_else(|| self.host.parent_session_id());
        match self
            .host
            .send_message(&caller, &args.child_session_id, &args.text, args.steer)
            .await
        {
            Ok(SendInputOutcome::Queued) => {
                ToolResult::text(format!("queued for {}", args.child_session_id))
            }
            Ok(SendInputOutcome::Steered) => {
                ToolResult::text(format!("steered {}", args.child_session_id))
            }
            Ok(SendInputOutcome::Resumed) => {
                ToolResult::text(format!("resumed {}", args.child_session_id))
            }
            Err(error) => ToolResult::with_error(error.clone(), error.to_string()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct StopSubagentArgs {
    child_session_id: String,
}

/// Host-neutral stop tool cancelling a child and its descendant subtree.
pub struct StopSubagentTool {
    name: String,
    host: Arc<dyn SubagentToolHost>,
    caller_session_id: Option<String>,
}

impl StopSubagentTool {
    pub fn new(host: Arc<dyn SubagentToolHost>) -> Self {
        Self {
            name: STOP_SUBAGENT_TOOL_NAME.to_string(),
            host,
            caller_session_id: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_caller_session(mut self, session_id: impl Into<String>) -> Self {
        self.caller_session_id = Some(session_id.into());
        self
    }
}

#[async_trait]
impl Tool for StopSubagentTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Stop a running background subagent child and any running descendants in its subtree."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child_session_id": { "type": "string" }
            },
            "required": ["child_session_id"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<StopSubagentArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let caller = self
            .caller_session_id
            .clone()
            .unwrap_or_else(|| self.host.parent_session_id());
        match self
            .host
            .stop_subtree(&caller, &args.child_session_id)
            .await
        {
            Ok(stopped) => ToolResult::text(format!("stopped {}", stopped.join(", "))),
            Err(error) => ToolResult::with_error(error.clone(), error.to_string()),
        }
    }
}

/// Host-neutral read-only listing tool returning tracked child summaries.
pub struct ListSubagentsTool {
    name: String,
    host: Arc<dyn SubagentToolHost>,
    caller_session_id: Option<String>,
}

impl ListSubagentsTool {
    pub fn new(host: Arc<dyn SubagentToolHost>) -> Self {
        Self {
            name: LIST_SUBAGENTS_TOOL_NAME.to_string(),
            host,
            caller_session_id: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_caller_session(mut self, session_id: impl Into<String>) -> Self {
        self.caller_session_id = Some(session_id.into());
        self
    }
}

#[async_trait]
impl Tool for ListSubagentsTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "List tracked child subagents with their state, definition, and depth."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let caller = self
            .caller_session_id
            .clone()
            .unwrap_or_else(|| self.host.parent_session_id());
        let children = self.host.list_subagents(&caller);
        let payload = serde_json::to_string_pretty(&children).unwrap_or_else(|_| "[]".to_string());
        ToolResult::text(payload)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::TaskSpawner;
    use crate::contracts::ChildSessionHandle;
    use crate::runner::{ChildRunResult, ChildRunSpec};
    use crate::runtime::SubagentLimits;

    struct ThreadSpawner;
    impl TaskSpawner for ThreadSpawner {
        fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
            std::thread::spawn(move || {
                futures::executor::block_on(future);
            });
        }
    }

    struct SeqLauncher(AtomicUsize);
    #[async_trait]
    impl ChildSessionLauncher for SeqLauncher {
        async fn spawn_child(
            &self,
            spec: ChildSessionSpec,
        ) -> Result<ChildSessionHandle, LoomError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(ChildSessionHandle {
                child_session_id: format!("c-{n}"),
                mode: spec.mode,
            })
        }
    }

    struct VerboseOrBlockedRunner {
        block: bool,
    }

    #[async_trait]
    impl ChildAgentRunner for VerboseOrBlockedRunner {
        async fn run_child(
            &self,
            _spec: ChildRunSpec,
            cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            if self.block {
                cancel.cancelled().await;
                return Err(LoomError::cancel());
            }
            Ok(ChildRunResult::new("x".repeat(4000)))
        }
    }

    #[test]
    fn foreground_delegate_respects_manifest_return_budget() {
        let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
        let mut reg = SubagentRegistry::new();
        reg.register(SubagentDefinition::named("worker")).unwrap();
        let host = Arc::new(RuntimeSubagentToolHost::new(
            runtime,
            Arc::new(SeqLauncher(AtomicUsize::new(0))),
            Arc::new(VerboseOrBlockedRunner { block: false }),
            reg,
            "root",
            Arc::new(|_| {}),
        ));
        let tool = DelegateTool::new(host);
        let result = futures::executor::block_on(tool.execute(
            json!({"prompt": "work", "subagent": "worker", "return_budget": 300}),
            ToolContext::default(),
        ));
        assert!(!result.is_error, "{result:?}");
        let text = match result.content.first() {
            Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
            other => panic!("unexpected {other:?}"),
        };
        assert!(
            text.chars().count() <= 300,
            "expected <= 300 chars, got {}: {text}",
            text.chars().count()
        );
    }

    #[test]
    fn delegate_requires_explicit_subagent_name() {
        let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
        let mut reg = SubagentRegistry::new();
        reg.register(SubagentDefinition::named("worker")).unwrap();
        let host = Arc::new(RuntimeSubagentToolHost::new(
            runtime,
            Arc::new(SeqLauncher(AtomicUsize::new(0))),
            Arc::new(VerboseOrBlockedRunner { block: false }),
            reg,
            "root",
            Arc::new(|_| {}),
        ));
        let tool = DelegateTool::new(host);
        let params = tool.parameters();
        let required = params["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "subagent"));

        let missing = futures::executor::block_on(
            tool.execute(json!({"prompt": "work"}), ToolContext::default()),
        );
        assert!(missing.is_error);

        let empty = futures::executor::block_on(tool.execute(
            json!({"prompt": "work", "subagent": "   "}),
            ToolContext::default(),
        ));
        assert!(empty.is_error);
    }

    #[test]
    fn sibling_cannot_message_or_stop_other_sibling() {
        let runtime = Arc::new(SubagentRuntime::with_spawner(
            SubagentLimits::new(4, 4).with_max_depth(2),
            Arc::new(ThreadSpawner),
        ));
        let mut reg = SubagentRegistry::new();
        reg.register(SubagentDefinition::named("worker")).unwrap();
        let host = Arc::new(RuntimeSubagentToolHost::new(
            runtime.clone(),
            Arc::new(SeqLauncher(AtomicUsize::new(0))),
            Arc::new(VerboseOrBlockedRunner { block: true }),
            reg,
            "root",
            Arc::new(|_| {}),
        ));
        let spec_a = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
            .with_definition(SubagentDefinition::named("worker"))
            .with_depth(1);
        let handle_a =
            futures::executor::block_on(host.delegate_background(spec_a, "a", None)).unwrap();
        let err = futures::executor::block_on(host.send_message(
            "sibling-b",
            &handle_a.child_session_id,
            "hi",
            false,
        ))
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);
        let err =
            futures::executor::block_on(host.stop_subtree("sibling-b", &handle_a.child_session_id))
                .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);
        let stopped =
            futures::executor::block_on(host.stop_subtree("root", &handle_a.child_session_id))
                .unwrap();
        assert_eq!(stopped, vec![handle_a.child_session_id]);
        runtime.shutdown();
    }
}
