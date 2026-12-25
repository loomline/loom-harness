use std::sync::Arc;

use async_trait::async_trait;
use loom_artifacts::parse_context_handle_ref;
use loom_core::{ErrorKind, ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::contracts::{ChildSessionMode, ChildSessionSpec, StopMode};
use crate::definition::SubagentDefinition;
use crate::manifest::ScopedHandlePolicy;
use crate::runner::SubagentProgress;
use crate::runtime::SendInputOutcome;
use crate::tools::DELEGATE_TOOL_NAME;

use super::{
    LIST_SUBAGENTS_TOOL_NAME, SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, SubagentToolHost,
};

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
    context_budget: Option<usize>,
    #[serde(default)]
    return_budget: Option<usize>,
}

/// Host-neutral delegation tool registering as `delegate` by default.
pub struct DelegateTool {
    name: String,
    host: Arc<dyn SubagentToolHost>,
    depth: usize,
    parent_session_id: Option<String>,
    caller_handle_policy: Option<ScopedHandlePolicy>,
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
            caller_handle_policy: None,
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

    /// Constrain `context_refs` granted by this tool instance to handles
    /// authorized by `policy` (fail-closed attenuation for nested subagents).
    pub fn with_caller_handle_policy(mut self, policy: ScopedHandlePolicy) -> Self {
        self.caller_handle_policy = Some(policy);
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
                "context_budget": { "type": "integer", "minimum": 1, "description": "Optional input context token budget cap narrowing the child's effective context window." },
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
        let parent_session_id = self
            .parent_session_id
            .clone()
            .unwrap_or_else(|| self.host.parent_session_id());
        if let Some(policy) = &self.caller_handle_policy
            && let Err(error) = policy.authorize_handles(&parsed_refs)
        {
            return ToolResult::with_error(error.clone(), format!("delegation failed: {error}"));
        }
        if let Err(error) = self
            .host
            .authorize_context_refs(&parent_session_id, &parsed_refs)
        {
            return ToolResult::with_error(error.clone(), format!("delegation failed: {error}"));
        }
        let mut manifest = crate::manifest::ChildContextManifest::new(&args.prompt)
            .with_context_refs(parsed_refs)
            .with_constraints(args.constraints)
            .with_completion_criteria(args.completion_criteria);
        if let Some(contract) = args.return_contract {
            manifest = manifest.with_return_contract(contract);
        }
        if let Some(budget) = args.context_budget {
            manifest = manifest.with_context_budget(budget);
        }
        if let Some(budget) = args.return_budget {
            manifest = manifest.with_return_budget(budget);
        }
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

/// Host-neutral unified messaging tool (`queue` by default, `steer: true` to
/// interrupt, auto-wakes `Idle` children on authorized messages).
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
        "Send a message to an authorized parent, child, or granted peer session. Queues for the next safe boundary by default; set steer=true to interrupt in-flight work."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child_session_id": { "type": "string", "description": "Target session id." },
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
    #[serde(default)]
    mode: StopMode,
}

/// Host-neutral stop tool supporting `mode = "kill" | "interrupt"` (default `"kill"`).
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
        "Stop a child subagent and its descendant subtree. mode=\"kill\" (default) permanently kills and cleans up; mode=\"interrupt\" cancels the in-flight turn into a resumable interrupted state."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child_session_id": { "type": "string" },
                "mode": {
                    "type": "string",
                    "enum": ["kill", "interrupt"],
                    "default": "kill",
                    "description": "kill permanently terminates the child; interrupt cancels only the in-flight turn."
                }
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
            .stop_subtree_with_mode(&caller, &args.child_session_id, args.mode)
            .await
        {
            Ok(stopped) => {
                let verb = match args.mode {
                    StopMode::Kill => "killed",
                    StopMode::Interrupt => "interrupted",
                };
                ToolResult::text(format!("{verb} {}", stopped.join(", ")))
            }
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
        "List tracked child subagents with their state, phase, definition, and depth."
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
