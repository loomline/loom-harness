//! `EventHandler` adapter that forwards host events to an RPC extension.

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::{EventHandler, EventKind, ExtensionContext, ExtensionEvent};
use serde_json::json;

use crate::process::RpcProcess;

pub(crate) struct RpcEventHandler {
    process: RpcProcess,
    context: ExtensionContext,
    kind: EventKind,
}

impl RpcEventHandler {
    pub(crate) fn new(process: RpcProcess, context: ExtensionContext, kind: EventKind) -> Self {
        Self {
            process,
            context,
            kind,
        }
    }

    fn failure(&self, message: impl Into<String>) -> LoomError {
        LoomError::new(ErrorKind::Internal, message.into()).with_phase(ErrorPhase::Hook)
    }
}

#[async_trait]
impl EventHandler for RpcEventHandler {
    async fn handle(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.context.ensure_current()?;
        ctx.ensure_current()?;
        let event_value = serde_json::to_value(event).map_err(|error| {
            self.failure(format!(
                "extension event `{}` failed to serialize: {error}",
                self.kind
            ))
        })?;
        let params = json!({
            "kind": self.kind.as_str(),
            "event": event_value,
        });
        self.process.notify("event", params).map_err(|error| {
            let message = format!(
                "extension event `{}` notification failed: {}",
                self.kind, error.message
            );
            let mut error = error;
            error.message = message;
            if error.phase.is_none() {
                error.phase = Some(ErrorPhase::Hook);
            }
            error
        })
    }
}
