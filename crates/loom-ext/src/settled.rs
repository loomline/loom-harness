//! Settled-idle extension handlers and request collection.
//!
//! Handlers are registered through [`crate::ExtensionApi::on_settled`] and
//! invoked by host adapters at true session idle. They may return a runtime
//! input request; the host stamps its source and runs admission.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;

use crate::context::ExtensionContext;
use crate::event::ExtensionEvent;
use crate::registry::ExtensionSnapshot;
use crate::runtime::RuntimeInputRequest;

/// Actionable settled-idle hook. Returning `Ok(Some(request))` asks the host
/// to admit a continuation input; `Ok(None)` is pass-through.
#[async_trait]
pub trait SettledHandler: Send + Sync {
    async fn on_settled(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError>;
}

#[derive(Clone)]
pub(crate) struct RegisteredSettledEntry {
    pub(crate) handler: Arc<dyn SettledHandler>,
    pub(crate) context: ExtensionContext,
}

/// One settled handler's continuation request with its registering context.
#[derive(Debug, Clone)]
pub struct SettledRequest {
    pub context: ExtensionContext,
    pub request: RuntimeInputRequest,
}

/// Runs every registered settled handler in registration order on `event`.
///
/// Handler errors are logged and skipped. `Ok(Some(request))` yields a
/// [`SettledRequest`] carrying the handler context; the request source is not
/// modified here (host admission stamps it).
pub async fn collect_settled_requests(
    snapshot: &ExtensionSnapshot,
    event: &ExtensionEvent,
) -> Vec<SettledRequest> {
    let mut requests = Vec::new();
    for (handler, context) in snapshot.settled_handlers() {
        match handler.on_settled(event, &context).await {
            Ok(Some(request)) => requests.push(SettledRequest { context, request }),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                extension = %context.extension_id(),
                event = event.kind().as_str(),
                error = %error,
                "extension settled handler failed"
            ),
        }
    }
    requests
}
