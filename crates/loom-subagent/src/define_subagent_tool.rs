//! Session-temporary subagent registration tool (`define_subagent`).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, LoomError, PermissionMode, Tool, ToolContext, ToolResult,
    parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::definition::{SubagentDefinition, SubagentDependencies};
use crate::delegation_tools::SubagentToolHost;

pub const DEFINE_SUBAGENT_TOOL_NAME: &str = "define_subagent";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefineSubagentArgs {
    name: String,
    #[serde(default)]
    description: String,
    prompt: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, alias = "thoughtLevel")]
    thought_level: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default, alias = "disallowedTools")]
    disallowed_tools: Vec<String>,
    #[serde(default, alias = "readOnly")]
    read_only: bool,
    #[serde(default, alias = "permissionMode")]
    permission_mode: Option<PermissionMode>,
    #[serde(default, alias = "maxTurns")]
    max_turns: Option<usize>,
    #[serde(default, alias = "timeoutMs")]
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default, alias = "injectContextFiles")]
    inject_context_files: Option<bool>,
    #[serde(default, alias = "returnBudget")]
    return_budget: Option<usize>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default, alias = "mcpServers")]
    mcp_servers: BTreeMap<String, Value>,
    #[serde(default)]
    dependencies: SubagentDependencies,
    #[serde(default, alias = "excludeDefaultComponents")]
    exclude_default_components: bool,
    #[serde(default, alias = "mainAgent")]
    main_agent: bool,
}

/// Host-neutral tool registering an immutable, non-persisted,
/// capability-narrowing session-temporary subagent definition.
pub struct DefineSubagentTool {
    name: String,
    host: Arc<dyn SubagentToolHost>,
    caller_session_id: Option<String>,
}

impl DefineSubagentTool {
    pub fn new(host: Arc<dyn SubagentToolHost>) -> Self {
        Self {
            name: DEFINE_SUBAGENT_TOOL_NAME.to_string(),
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
impl Tool for DefineSubagentTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Register an immutable, non-persisted session-temporary subagent definition. Cannot shadow existing definitions, widen parent permissions/tools, or declare mcp_servers, dependencies, or exclude_default_components=true."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Lowercase [a-z0-9-]{3,50} definition name." },
                "description": { "type": "string" },
                "prompt": { "type": "string", "description": "System prompt body for the temporary subagent." },
                "model": { "type": "string" },
                "thought_level": { "type": "string" },
                "tools": { "type": "array", "items": { "type": "string" } },
                "disallowed_tools": { "type": "array", "items": { "type": "string" } },
                "read_only": { "type": "boolean" },
                "permission_mode": { "type": "string" },
                "max_turns": { "type": "integer", "minimum": 1 },
                "timeout_ms": { "type": "integer", "minimum": 0 },
                "background": { "type": "boolean" },
                "inject_context_files": { "type": "boolean" },
                "return_budget": { "type": "integer", "minimum": 1 },
                "color": { "type": "string" }
            },
            "required": ["name", "prompt"]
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
        let args = match parse_tool_args::<DefineSubagentArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if args.main_agent {
            return ToolResult::with_error(
                LoomError::new(
                    ErrorKind::Permission,
                    "session-temporary subagent cannot set main_agent = true",
                ),
                "session-temporary subagent cannot set main_agent = true",
            );
        }
        let mut definition = SubagentDefinition::named(args.name)
            .with_description(args.description)
            .with_prompt(args.prompt)
            .with_disallowed_tools(args.disallowed_tools)
            .with_read_only(args.read_only)
            .with_mcp_servers(args.mcp_servers)
            .with_dependencies(args.dependencies)
            .with_exclude_default_components(args.exclude_default_components)
            .with_main_agent(false)
            .with_subagent(true);
        definition.model = args.model;
        definition.thought_level = args.thought_level;
        definition.tools = args.tools;
        definition.permission_mode = args.permission_mode;
        definition.max_turns = args.max_turns;
        definition.timeout_ms = args.timeout_ms;
        definition.background = args.background;
        definition.inject_context_files = args.inject_context_files;
        definition.return_budget = args.return_budget;
        definition.color = args.color;

        let caller = self
            .caller_session_id
            .clone()
            .unwrap_or_else(|| self.host.parent_session_id());
        match self.host.define_subagent(&caller, definition).await {
            Ok(saved) => ToolResult::text(format!(
                "registered session-temporary subagent `{}`",
                saved.name
            )),
            Err(error) => ToolResult::with_error(error.clone(), error.to_string()),
        }
    }
}
