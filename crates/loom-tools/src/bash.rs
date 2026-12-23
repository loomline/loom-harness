use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, ResultCompactability, Tool, ToolAnnotations, ToolContext, ToolResult,
    parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::path::resolve_path;
use crate::shell::{LocalShellBackend, ShellBackend, ShellExecOutput, ShellExecRequest};

/// Upper bound for a configured timeout, mirroring common shell tool limits
/// and keeping `Instant` deadline arithmetic representable.
const MAX_TIMEOUT_SECS: u64 = 2_147_483;

#[derive(Debug, Deserialize, JsonSchema)]
struct BashArgs {
    #[schemars(description = "Shell command to run")]
    command: String,
    #[schemars(
        description = "Optional working directory (relative to the workspace root or absolute)"
    )]
    #[serde(default)]
    workdir: Option<String>,
    #[schemars(description = "Optional timeout in seconds")]
    timeout: Option<u64>,
}

pub struct BashTool {
    root: PathBuf,
    backend: Arc<dyn ShellBackend>,
}

impl BashTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_backend(root, Arc::new(LocalShellBackend::new()))
    }

    pub fn with_backend(root: impl Into<PathBuf>, backend: Arc<dyn ShellBackend>) -> Self {
        Self {
            root: root.into(),
            backend,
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
        let resolved = resolve_path(&self.root, raw);
        let metadata = match std::fs::metadata(&resolved) {
            Ok(meta) => meta,
            Err(err) => {
                return Err(ToolResult::error(format!("invalid workdir `{raw}`: {err}")));
            }
        };
        if !metadata.is_dir() {
            return Err(ToolResult::error(format!(
                "invalid workdir `{raw}`: not a directory"
            )));
        }
        Ok(resolved)
    }
}

fn exit_code_detail(exit_code: Option<i32>, signal: Option<i32>) -> String {
    if let Some(signal) = signal {
        return format!("(exit code {})", 128 + signal);
    }
    match exit_code {
        Some(code) => format!("(exit code {code})"),
        None => "(exit code unknown)".to_string(),
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command in the workspace root (or an optional workdir) and return its combined stdout and stderr."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<BashArgs>()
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
        let args = match parse_tool_args::<BashArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if let Some(timeout) = args.timeout {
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
        let workdir = match self.resolve_workdir(args.workdir.as_deref()) {
            Ok(workdir) => workdir,
            Err(err) => return err,
        };
        let request = ShellExecRequest {
            command: args.command,
            workdir,
            timeout: args.timeout.map(Duration::from_secs),
        };
        let mut emit = |stream: crate::shell::ShellStream, delta: &str| {
            ctx.emit_update(serde_json::json!({
                "kind": stream.event_kind(),
                "delta": delta,
            }));
        };
        let result = self
            .backend
            .exec(request, ctx.cancel.clone(), &mut emit)
            .await;
        match result {
            Ok(ShellExecOutput::Exited {
                output,
                exit_code,
                signal,
            }) => {
                if signal.is_none() && exit_code == Some(0) {
                    ToolResult::text(output)
                } else {
                    ToolResult::error(format!("{output}\n{}", exit_code_detail(exit_code, signal)))
                }
            }
            Ok(ShellExecOutput::TimedOut {
                partial_output,
                timeout,
            }) => {
                let header = format!("command timed out after {}s", timeout.as_secs());
                if partial_output.is_empty() || partial_output == "(no output)" {
                    ToolResult::error(header)
                } else {
                    ToolResult::error(format!("{header}\n{partial_output}"))
                }
            }
            Ok(ShellExecOutput::Cancelled { partial_output }) => {
                let header = "command cancelled".to_string();
                if partial_output.is_empty() || partial_output == "(no output)" {
                    ToolResult::error(header)
                } else {
                    ToolResult::error(format!("{header}\n{partial_output}"))
                }
            }
            Err(err) => ToolResult::error(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_tool_spec_declares_result_compactable() {
        let tool = BashTool::new(PathBuf::from("."));
        let spec = tool.spec();
        assert_eq!(
            spec.result_compactability,
            ResultCompactability::Compactable
        );
        assert!(spec.is_result_compactable());
    }
}
