//! `CommandHandler` adapter for commands advertised by an RPC extension.

use std::sync::atomic::{AtomicU64, Ordering};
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
    next_call_id: AtomicU64,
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
            next_call_id: AtomicU64::new(1),
        }
    }

    fn call_id(&self) -> String {
        format!(
            "rpc-command-{}-{}",
            self.name,
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        )
    }
}

#[async_trait]
impl CommandHandler for RpcCommand {
    async fn execute(&self, args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        self.context.ensure_current()?;
        ctx.ensure_current()?;
        let call_id = self.call_id();
        let params = json!({
            "command": self.name,
            "args": args,
            "call_id": call_id,
        });
        let cancel = ctx
            .cancel_token()
            .cloned()
            .or_else(|| ctx.active_tool_call().map(|active| active.cancel.clone()));
        let cancel_notification = ("$/cancel", json!({ "call_id": call_id }));
        let response = self
            .process
            .request_cancellable(
                "command/call",
                params,
                self.default_request_timeout,
                cancel.as_ref(),
                Some(cancel_notification),
            )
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
    error.message = match error.kind {
        ErrorKind::Cancelled => format!("extension command `{command}` cancelled"),
        _ => format!("extension command `{command}` failed: {}", error.message),
    };
    if error.phase.is_none() {
        error.phase = Some(ErrorPhase::Tool);
    }
    error
}
