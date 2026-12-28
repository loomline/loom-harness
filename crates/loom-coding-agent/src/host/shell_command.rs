//! Coding-agent `/shell` and `/shell-local` command handlers.
//!
//! `/shell` executes a command in the workspace and records the command and its
//! output into the session context without immediately triggering a model turn.
//! `/shell-local` executes the command and displays its output without adding
//! anything to session context.

use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, Message};
use loom_protocol::results::CommandOutputAction;
use loom_runtime::{CommandContext, CommandExecutionOutcome, RuntimeCommandHandler};
use loom_session::EntryKind;
use loom_tools::shell::{LocalShellBackend, ShellBackend, ShellExecOutput, ShellExecRequest};

const SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct ShellCommandHandler {
    pub(crate) record_in_context: bool,
}

async fn run_shell_command(
    workspace: &std::path::Path,
    command: &str,
) -> Result<String, LoomError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "shell command must not be empty",
        ));
    }
    let backend = LocalShellBackend::new();
    let request = ShellExecRequest {
        command: trimmed.to_string(),
        workdir: workspace.to_path_buf(),
        timeout: Some(SHELL_COMMAND_TIMEOUT),
    };
    let mut noop = |_stream, _chunk: &str| {};
    let outcome = backend
        .exec(request, CancellationToken::new(), &mut noop)
        .await
        .map_err(|message| LoomError::new(ErrorKind::Internal, message))?;
    Ok(format_shell_outcome(trimmed, outcome))
}

fn format_shell_outcome(command: &str, outcome: ShellExecOutput) -> String {
    match outcome {
        ShellExecOutput::Exited {
            output,
            exit_code,
            signal,
        } => {
            let status = if let Some(sig) = signal {
                format!(" [exit {}]", 128 + sig)
            } else if let Some(code) = exit_code
                && code != 0
            {
                format!(" [exit {code}]")
            } else {
                String::new()
            };
            if output.trim().is_empty() {
                format!("$ {command}{status}\n(no output)")
            } else {
                format!("$ {command}{status}\n{output}")
            }
        }
        ShellExecOutput::TimedOut {
            partial_output,
            timeout,
        } => {
            let secs = timeout.as_secs();
            if partial_output.trim().is_empty() {
                format!("$ {command} [timed out after {secs}s]")
            } else {
                format!("$ {command} [timed out after {secs}s]\n{partial_output}")
            }
        }
        ShellExecOutput::Cancelled { partial_output } => {
            if partial_output.trim().is_empty() {
                format!("$ {command} [cancelled]")
            } else {
                format!("$ {command} [cancelled]\n{partial_output}")
            }
        }
    }
}

#[async_trait]
impl RuntimeCommandHandler for ShellCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let formatted = run_shell_command(ctx.workspace(), args).await?;
        if self.record_in_context {
            ctx.session().store().append(
                ctx.session_id(),
                EntryKind::Message {
                    message: Message::user(formatted.clone()),
                },
            )?;
        }
        Ok(
            CommandExecutionOutcome::new(formatted)
                .with_output_action(CommandOutputAction::Display),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_shell_command_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = run_shell_command(dir.path(), "   ").await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_command_executes_in_workspace_and_formats_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = run_shell_command(dir.path(), "echo hello-shell")
            .await
            .expect("shell run");
        assert!(output.starts_with("$ echo hello-shell\n"));
        assert!(output.contains("hello-shell"));

        let nonzero = run_shell_command(dir.path(), "echo boom; exit 7")
            .await
            .expect("shell nonzero");
        assert!(nonzero.contains("[exit 7]"));
        assert!(nonzero.contains("boom"));
    }
}
