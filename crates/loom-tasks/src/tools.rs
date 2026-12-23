//! Domain-agnostic task control tools (`task_output`, `task_input`,
//! `task_stop`, `task_list`) over [`TaskRegistry`].

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, ResultCompactability, Tool, ToolAnnotations, ToolContext, ToolResult, ToolScope,
    parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::registry::TaskRegistry;

pub const TASK_OUTPUT_TOOL_NAME: &str = "task_output";
pub const TASK_INPUT_TOOL_NAME: &str = "task_input";
pub const TASK_STOP_TOOL_NAME: &str = "task_stop";
pub const TASK_LIST_TOOL_NAME: &str = "task_list";

#[derive(Clone)]
enum SessionIdSource {
    Static(String),
    Slot(Arc<Mutex<String>>),
}

impl SessionIdSource {
    fn resolve(&self) -> String {
        match self {
            Self::Static(id) => id.clone(),
            Self::Slot(slot) => slot.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TaskOutputArgs {
    #[schemars(description = "Identifier of the background task")]
    task_id: String,
    #[schemars(description = "Byte offset cursor returned by a prior read (defaults to 0)")]
    #[serde(default)]
    cursor: Option<u64>,
    #[schemars(
        description = "Optional bounded wait window in milliseconds for new output or completion"
    )]
    #[serde(default)]
    wait_ms: Option<u64>,
    #[schemars(description = "Optional maximum number of bytes to return")]
    #[serde(default)]
    max_bytes: Option<usize>,
}

/// Read incremental output from a background task.
pub struct TaskOutputTool {
    name: String,
    scope: ToolScope,
    registry: Arc<TaskRegistry>,
    session_id: SessionIdSource,
}

impl TaskOutputTool {
    pub fn new(registry: Arc<TaskRegistry>, session_id: impl Into<String>) -> Self {
        Self {
            name: TASK_OUTPUT_TOOL_NAME.to_string(),
            scope: ToolScope::Main,
            registry,
            session_id: SessionIdSource::Static(session_id.into()),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_scope(mut self, scope: ToolScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_session_id_slot(mut self, slot: Arc<Mutex<String>>) -> Self {
        self.session_id = SessionIdSource::Slot(slot);
        self
    }
}

#[async_trait]
impl Tool for TaskOutputTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Read incremental output and status from a background task starting at an optional byte cursor."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<TaskOutputArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            idempotent_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn result_compactability(&self) -> ResultCompactability {
        ResultCompactability::Compactable
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<TaskOutputArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let session_id = self.session_id.resolve();
        match self
            .registry
            .read_output(
                &session_id,
                &args.task_id,
                args.cursor,
                args.wait_ms,
                args.max_bytes,
            )
            .await
        {
            Ok(read) => {
                let mut text = format!(
                    "task {} [{}] (bytes: {}, next_cursor: {})",
                    read.task_id,
                    read.state.status_label(),
                    read.total_bytes,
                    read.next_cursor
                );
                if read.omitted_bytes > 0 {
                    text.push_str(&format!("\n... [{} bytes omitted] ...", read.omitted_bytes));
                }
                if !read.output.is_empty() {
                    text.push('\n');
                    text.push_str(&read.output);
                }
                let structured = serde_json::to_value(&read).unwrap_or_else(|_| json!({}));
                ToolResult::text(text).with_structured_output(structured)
            }
            Err(err) => ToolResult::error_kind(err.kind, err.to_string()),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TaskInputArgs {
    #[schemars(description = "Identifier of the interactive background task")]
    task_id: String,
    #[schemars(description = "Text input to send to the task")]
    text: String,
}

/// Write input to an interactive running background task.
pub struct TaskInputTool {
    name: String,
    scope: ToolScope,
    registry: Arc<TaskRegistry>,
    session_id: SessionIdSource,
}

impl TaskInputTool {
    pub fn new(registry: Arc<TaskRegistry>, session_id: impl Into<String>) -> Self {
        Self {
            name: TASK_INPUT_TOOL_NAME.to_string(),
            scope: ToolScope::Main,
            registry,
            session_id: SessionIdSource::Static(session_id.into()),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_scope(mut self, scope: ToolScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_session_id_slot(mut self, slot: Arc<Mutex<String>>) -> Self {
        self.session_id = SessionIdSource::Slot(slot);
        self
    }
}

#[async_trait]
impl Tool for TaskInputTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Send input text to an interactive running background task."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<TaskInputArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<TaskInputArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let session_id = self.session_id.resolve();
        match self
            .registry
            .send_input(&session_id, &args.task_id, args.text.as_bytes())
        {
            Ok(()) => ToolResult::text(format!(
                "sent {} bytes to task {}",
                args.text.len(),
                args.task_id
            ))
            .with_structured_output(json!({
                "task_id": args.task_id,
                "bytes_written": args.text.len(),
            })),
            Err(err) => ToolResult::error_kind(err.kind, err.to_string()),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TaskStopArgs {
    #[schemars(description = "Identifier of the background task to stop")]
    task_id: String,
}

/// Request cancellation and termination of a background task.
pub struct TaskStopTool {
    name: String,
    scope: ToolScope,
    registry: Arc<TaskRegistry>,
    session_id: SessionIdSource,
}

impl TaskStopTool {
    pub fn new(registry: Arc<TaskRegistry>, session_id: impl Into<String>) -> Self {
        Self {
            name: TASK_STOP_TOOL_NAME.to_string(),
            scope: ToolScope::Main,
            registry,
            session_id: SessionIdSource::Static(session_id.into()),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_scope(mut self, scope: ToolScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_session_id_slot(mut self, slot: Arc<Mutex<String>>) -> Self {
        self.session_id = SessionIdSource::Slot(slot);
        self
    }
}

#[async_trait]
impl Tool for TaskStopTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Stop and terminate a running background task."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<TaskStopArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            destructive_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<TaskStopArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let session_id = self.session_id.resolve();
        match self.registry.stop(&session_id, &args.task_id).await {
            Ok(snapshot) => {
                let structured =
                    serde_json::to_value(&snapshot.record).unwrap_or_else(|_| json!({}));
                ToolResult::text(format!(
                    "stopped task {} [{}]",
                    snapshot.record.id,
                    snapshot.record.state.status_label()
                ))
                .with_structured_output(structured)
            }
            Err(err) => ToolResult::error_kind(err.kind, err.to_string()),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TaskListArgs {}

/// List active and retained background tasks owned by the current session.
pub struct TaskListTool {
    name: String,
    scope: ToolScope,
    registry: Arc<TaskRegistry>,
    session_id: SessionIdSource,
}

impl TaskListTool {
    pub fn new(registry: Arc<TaskRegistry>, session_id: impl Into<String>) -> Self {
        Self {
            name: TASK_LIST_TOOL_NAME.to_string(),
            scope: ToolScope::Main,
            registry,
            session_id: SessionIdSource::Static(session_id.into()),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_scope(mut self, scope: ToolScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_session_id_slot(mut self, slot: Arc<Mutex<String>>) -> Self {
        self.session_id = SessionIdSource::Slot(slot);
        self
    }
}

#[async_trait]
impl Tool for TaskListTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "List active and retained background tasks for the current session."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<TaskListArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            idempotent_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let _args = match parse_tool_args::<TaskListArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let session_id = self.session_id.resolve();
        let summaries = self.registry.list(&session_id);
        let text = if summaries.is_empty() {
            "no background tasks".to_string()
        } else {
            summaries
                .iter()
                .map(|s| {
                    format!(
                        "{} [{}] {} ({} bytes)",
                        s.id,
                        s.state.status_label(),
                        s.label,
                        s.total_bytes
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let structured = serde_json::to_value(&summaries).unwrap_or_else(|_| json!([]));
        ToolResult::text(text).with_structured_output(structured)
    }
}
