//! Coding-agent background task wiring over `loom-tasks`.

pub mod shell_backend;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, ResultCompactability, Tool, ToolAnnotations, ToolContext, ToolResult,
    canonical_arguments_digest, parse_tool_args, schema_for,
};
use loom_tasks::{
    LaunchAuthorityDescriptor, TaskClocks, TaskRegistry, TaskSpec, TaskState, TaskSummary,
};
use loom_tools::shell::{LocalShellBackend, ShellBackend};
use loom_tools::{BashTool, resolve_path};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

pub use shell_backend::{ShellTaskBackend, ShellTaskPayload, shell_task_payload};

const MIN_YIELD_MS: u64 = 1;
const MAX_YIELD_MS: u64 = 30_000;
const MAX_TIMEOUT_SECS: u64 = 2_147_483;

#[derive(Debug, Deserialize, JsonSchema)]
struct BackgroundBashArgs {
    #[schemars(description = "Shell command to run")]
    command: String,
    #[schemars(
        description = "Optional working directory (relative to the workspace root or absolute)"
    )]
    #[serde(default)]
    workdir: Option<String>,
    #[schemars(
        description = "Optional timeout in seconds (wall-clock limit for foreground or background execution)"
    )]
    #[serde(default)]
    timeout: Option<u64>,
    #[schemars(description = "When true, run command as a detached background task")]
    #[serde(default)]
    run_in_background: Option<bool>,
    #[schemars(description = "When true and running in background, allocate interactive stdin")]
    #[serde(default)]
    interactive: Option<bool>,
    #[schemars(
        description = "Optional yield window in milliseconds before returning a running task handle"
    )]
    #[serde(default)]
    yield_ms: Option<u64>,
}

/// Wrapper around [`BashTool`] that keeps synchronous foreground execution
/// unchanged and routes `run_in_background: true` calls through [`TaskRegistry`].
pub struct BackgroundBashTool {
    root: PathBuf,
    foreground: BashTool,
    registry: Arc<TaskRegistry>,
    session_id_slot: Arc<Mutex<String>>,
}

impl BackgroundBashTool {
    pub fn new(
        root: impl Into<PathBuf>,
        registry: Arc<TaskRegistry>,
        session_id_slot: Arc<Mutex<String>>,
    ) -> Self {
        Self::with_shell_backend(
            root,
            Arc::new(LocalShellBackend::new()),
            registry,
            session_id_slot,
        )
    }

    pub fn with_shell_backend(
        root: impl Into<PathBuf>,
        shell_backend: Arc<dyn ShellBackend>,
        registry: Arc<TaskRegistry>,
        session_id_slot: Arc<Mutex<String>>,
    ) -> Self {
        let root = root.into();
        Self {
            foreground: BashTool::with_backend(root.clone(), shell_backend),
            root,
            registry,
            session_id_slot,
        }
    }

    #[allow(clippy::result_large_err)]
    fn resolve_workdir(&self, raw: Option<&str>) -> Result<PathBuf, ToolResult> {
        let Some(raw) = raw else {
            return Ok(self.root.clone());
        };
        if raw.trim().is_empty() {
            return Err(ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "workdir must not be empty",
            ));
        }
        Ok(resolve_path(&self.root, raw))
    }
}

#[async_trait]
impl Tool for BackgroundBashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command in the workspace root (or an optional workdir). Set run_in_background=true to start a detached background task observable with task_output, task_input, task_stop, and task_list."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<BackgroundBashArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
            .with_shell_command_arg("command")
            .with_workdir_arg("workdir")
    }

    fn result_compactability(&self) -> ResultCompactability {
        ResultCompactability::Compactable
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let parsed = match parse_tool_args::<BackgroundBashArgs>(args.clone()) {
            Ok(parsed) => parsed,
            Err(err) => return err,
        };
        if !parsed.run_in_background.unwrap_or(false) {
            let mut fg = json!({ "command": parsed.command });
            if let Some(workdir) = parsed.workdir {
                fg["workdir"] = json!(workdir);
            }
            if let Some(timeout) = parsed.timeout {
                fg["timeout"] = json!(timeout);
            }
            return self.foreground.execute(fg, ctx).await;
        }
        if let Some(timeout) = parsed.timeout {
            if timeout == 0 {
                return ToolResult::error_kind(
                    ErrorKind::InvalidRequest,
                    "timeout must be greater than 0 seconds",
                );
            }
            if timeout > MAX_TIMEOUT_SECS {
                return ToolResult::error_kind(
                    ErrorKind::InvalidRequest,
                    format!("timeout exceeds maximum of {MAX_TIMEOUT_SECS} seconds"),
                );
            }
        }
        if ctx.is_cancelled() {
            return ToolResult::error("command cancelled");
        }
        let workdir = match self.resolve_workdir(parsed.workdir.as_deref()) {
            Ok(workdir) => workdir,
            Err(err) => return err,
        };
        let session_id = self
            .session_id_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let digest = canonical_arguments_digest(&args);
        let authority = LaunchAuthorityDescriptor::new(session_id.clone(), "bash", digest, 1)
            .with_workspace_root(self.root.display().to_string());
        let interactive = parsed.interactive.unwrap_or(false);
        let label = if parsed.command.chars().count() > 80 {
            let prefix: String = parsed.command.chars().take(77).collect();
            format!("{prefix}...")
        } else {
            parsed.command.clone()
        };
        let mut spec = TaskSpec::new(
            session_id,
            "shell",
            label,
            shell_task_payload(parsed.command, Some(workdir), interactive),
            authority,
        )
        .with_origin_call_id(ctx.call_id.clone())
        .with_interactive(interactive);
        if parsed.yield_ms.is_some() || parsed.timeout.is_some() {
            let mut clocks: TaskClocks = self.registry.clocks();
            if let Some(yield_ms) = parsed.yield_ms {
                clocks.spawn_yield_ms = yield_ms.clamp(MIN_YIELD_MS, MAX_YIELD_MS);
            }
            if let Some(timeout_secs) = parsed.timeout {
                let timeout_ms = timeout_secs.saturating_mul(1000);
                clocks.max_lifetime_ms = Some(
                    clocks
                        .max_lifetime_ms
                        .map_or(timeout_ms, |limit| limit.min(timeout_ms)),
                );
            }
            spec = spec.with_clocks(clocks);
        }
        match self.registry.spawn(spec).await {
            Ok(snapshot) => {
                let status = snapshot.record.state.status_label();
                let mut text = if snapshot.record.state.is_terminal() {
                    format!("task {} finished [{}]", snapshot.record.id, status)
                } else {
                    format!(
                        "task {} started [{}] (use task_output/task_stop to control)",
                        snapshot.record.id, status
                    )
                };
                if !snapshot.output.is_empty() {
                    text.push('\n');
                    text.push_str(&snapshot.output);
                }
                let structured = json!({
                    "task_id": snapshot.record.id,
                    "state": snapshot.record.state,
                    "is_terminal": snapshot.record.state.is_terminal(),
                    "output": snapshot.output,
                    "next_cursor": snapshot.next_cursor,
                    "omitted_bytes": snapshot.omitted_bytes,
                    "truncated": snapshot.truncated,
                });
                match snapshot.record.state {
                    TaskState::Exited(ref exit)
                        if exit.signal.is_none() && exit.code == Some(0) =>
                    {
                        ToolResult::text(text).with_structured_output(structured)
                    }
                    TaskState::Running | TaskState::Queued => {
                        ToolResult::text(text).with_structured_output(structured)
                    }
                    _ => ToolResult::error(text).with_structured_output(structured),
                }
            }
            Err(err) => ToolResult::error_kind(err.kind, err.to_string()),
        }
    }
}

/// Format background task summaries for the `/tasks` command.
pub fn format_tasks_list(summaries: &[TaskSummary]) -> String {
    if summaries.is_empty() {
        return "no background tasks".to_string();
    }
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
}
