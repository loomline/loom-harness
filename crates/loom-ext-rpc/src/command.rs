//! `CommandHandler` adapter for commands advertised by an RPC extension.

use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::{CommandContext, CommandHandler, ExtensionContext};
use serde_json::json;

use crate::process::RpcProcess;
use crate::protocol::CommandCallResult;

pub(crate) struct RpcCommand {
    process: RpcProcess,
    context: ExtensionContext,
    default_request_timeout: Duration,
    name: String,
}

impl RpcCommand {
    pub(crate) fn new(
        process: RpcProcess,
        context: ExtensionContext,
        default_request_timeout: Duration,
        name: impl Into<String>,
    ) -> Self {
        Self {
            process,
            context,
            default_request_timeout,
            name: name.into(),
        }
    }
}

#[async_trait]
impl CommandHandler for RpcCommand {
    async fn execute(&self, args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        self.context.ensure_current()?;
        ctx.ensure_current()?;
        let params = json!({
            "command": self.name,
            "args": args,
        });
        let response = self
            .process
            .request("command/call", params, self.default_request_timeout)
            .await
            .map_err(|error| command_failure(&self.name, error))?;
        let result: CommandCallResult = serde_json::from_value(response).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!(
                    "extension command `{}` returned an invalid result: {error}",
                    self.name
                ),
            )
        })?;
        Ok(result.output.unwrap_or_default())
    }
}

fn command_failure(command: &str, mut error: LoomError) -> LoomError {
    error.message = format!("extension command `{command}` failed: {}", error.message);
    if error.phase.is_none() {
        error.phase = Some(ErrorPhase::Tool);
    }
    error
}
