use std::sync::Arc;

use loom_protocol::ui::{
    ExtensionUiCloseParams, ExtensionUiResourceMessageParams, ExtensionUiShowParams,
    ExtensionUiUpdateParams,
};
use loom_protocol::{RpcError, SessionEventParams};
use tokio::sync::mpsc::UnboundedReceiver;

pub use tokio::sync::mpsc::error::TryRecvError;

use crate::client::Inner;

/// Event delivered by the connection reader task, in wire arrival order.
// The payload stays unboxed so callers can match the protocol event in place;
// the enum is moved as one value through the stream.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// A decoded `session/event` notification.
    Session(SessionEventParams),
    /// A decoded `extension/ui/show` notification.
    ExtensionUiShow(ExtensionUiShowParams),
    /// A decoded `extension/ui/update` notification.
    ExtensionUiUpdate(ExtensionUiUpdateParams),
    /// A decoded `extension/ui/close` notification.
    ExtensionUiClose(ExtensionUiCloseParams),
    /// A decoded `extension/ui/resource_message` notification.
    ExtensionUiResourceMessage(ExtensionUiResourceMessageParams),
    /// Any other notification emitted by the server.
    Notification {
        method: String,
        params: Option<serde_json::Value>,
    },
    /// A frame or notification that did not match the protocol. The connection
    /// stays open so the caller can decide whether to reconnect.
    ProtocolError(RpcError),
    /// Terminal event emitted exactly once when the connection closes. The
    /// payload is `None` for a clean EOF and a diagnostic for transport or
    /// framing failures.
    Disconnected(Option<String>),
}

/// Stream of [`ClientEvent`]s backed by an unbounded channel.
///
/// Unbounded is intentional: the reader task must never block on a slow UI
/// consumer or drop protocol events such as pending interactions.
pub struct EventStream {
    pub(crate) rx: UnboundedReceiver<ClientEvent>,
    pub(crate) _inner: Arc<Inner>,
}

impl EventStream {
    pub(crate) fn new(rx: UnboundedReceiver<ClientEvent>, inner: Arc<Inner>) -> Self {
        Self { rx, _inner: inner }
    }

    /// Waits for the next event. Returns `None` once the connection is closed
    /// and the final [`ClientEvent::Disconnected`] has been consumed.
    pub async fn recv(&mut self) -> Option<ClientEvent> {
        self.rx.recv().await
    }

    /// Returns the next event without waiting.
    pub fn try_recv(&mut self) -> Result<ClientEvent, TryRecvError> {
        self.rx.try_recv()
    }
}
