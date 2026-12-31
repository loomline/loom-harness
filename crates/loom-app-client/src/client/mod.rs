use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use loom_core::CancellationToken;
use loom_protocol::jsonrpc::{Request, RequestId, Response};
use loom_protocol::methods;
use loom_protocol::params::{ClientInfo, InitializeParams, InitializeResult};
use loom_protocol::ui_descriptors::UiCapabilitySlot;
use loom_protocol::{DEFAULT_MAX_FRAME_BYTES, PROTOCOL_VERSION};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::error::ClientError;
use crate::events::ClientEvent;

mod methods_impl;
mod transport;

pub use transport::{connect, connect_stream};

/// Maximum accepted attachment size, matching the app-server limit.
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// Maximum bytes carried by one attachment chunk, matching the app-server.
pub const MAX_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
/// Maximum number of chunks in one attachment upload, matching the app-server.
pub const MAX_ATTACHMENT_CHUNKS: usize = 64;

/// Configuration for a client connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub client_info: ClientInfo,
    pub protocol_version: u32,
    pub max_frame_bytes: usize,
    /// Advertises the `extension_ui` initialize capability when true. Off by
    /// default so existing clients keep their handshake unchanged.
    pub extension_ui: bool,
    /// Descriptor/render capability slots advertised when `extension_ui` is
    /// enabled. Defaults to every slot.
    pub ui_slots: Vec<UiCapabilitySlot>,
    /// Advertises interactive modal support (`modals`) in structured
    /// `extension_ui` capabilities. Defaults to `true`.
    pub ui_modals: bool,
    /// Advertises the optional rich UI document surface (`rich_ui`).
    pub ui_rich_documents: bool,
    /// Advertises optional `ui://` resource declarations (`ui_resources`).
    pub ui_resources: bool,
}

impl ClientConfig {
    /// Creates a config with the current protocol version and frame limit.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            client_info: ClientInfo {
                name: name.into(),
                version: version.into(),
            },
            protocol_version: PROTOCOL_VERSION,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            extension_ui: false,
            ui_slots: UiCapabilitySlot::ALL.to_vec(),
            ui_modals: true,
            ui_rich_documents: false,
            ui_resources: false,
        }
    }

    /// Enables advertising the `extension_ui` initialize capability.
    pub fn with_extension_ui(mut self, enabled: bool) -> Self {
        self.extension_ui = enabled;
        self
    }

    /// Restricts the advertised descriptor/render capability slots and enables
    /// the `extension_ui` capability.
    pub fn with_ui_slots<I>(mut self, slots: I) -> Self
    where
        I: IntoIterator<Item = UiCapabilitySlot>,
    {
        self.ui_slots = slots.into_iter().collect();
        self.ui_slots.sort();
        self.ui_slots.dedup();
        self.extension_ui = true;
        self
    }

    /// Enables or disables advertising interactive modal support (`modals`).
    pub fn with_ui_modals(mut self, enabled: bool) -> Self {
        self.ui_modals = enabled;
        if enabled {
            self.extension_ui = true;
        }
        self
    }

    /// Enables advertising the optional rich UI document capability.
    pub fn with_rich_ui(mut self, enabled: bool) -> Self {
        self.ui_rich_documents = enabled;
        if enabled {
            self.extension_ui = true;
        }
        self
    }

    /// Enables advertising optional `ui://` resource support.
    pub fn with_ui_resources(mut self, enabled: bool) -> Self {
        self.ui_resources = enabled;
        if enabled {
            self.extension_ui = true;
        }
        self
    }

    /// Builds the `initialize` capabilities payload, preserving the legacy
    /// `extension_ui: true` form when every default slot and modals are enabled
    /// without rich flags.
    fn initialize_capabilities(&self) -> Option<Value> {
        if !self.extension_ui {
            return None;
        }
        if self.ui_slots == UiCapabilitySlot::ALL.to_vec()
            && self.ui_modals
            && !self.ui_rich_documents
            && !self.ui_resources
        {
            return Some(serde_json::json!({"extension_ui": true}));
        }
        Some(serde_json::json!({
            "extension_ui": {
                "slots": self
                    .ui_slots
                    .iter()
                    .map(|slot| slot.as_str())
                    .collect::<Vec<_>>(),
                "modals": self.ui_modals,
                "rich_ui": self.ui_rich_documents,
                "ui_resources": self.ui_resources,
            }
        }))
    }
}

struct State {
    next_id: i64,
    pending: HashMap<i64, oneshot::Sender<Result<Value, ClientError>>>,
    writer_tx: Option<mpsc::UnboundedSender<String>>,
    disconnected: bool,
    server_capabilities: Option<loom_protocol::ServerCapabilities>,
}

pub(crate) struct Inner {
    config: ClientConfig,
    state: Mutex<State>,
    shutdown: CancellationToken,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

fn lock_state(mutex: &Mutex<State>) -> MutexGuard<'_, State> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Inner {
    fn is_connected(&self) -> bool {
        !lock_state(&self.state).disconnected
    }

    fn finish_request(&self, id: i64, outcome: Result<Value, ClientError>) {
        let sender = lock_state(&self.state).pending.remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(outcome);
        }
    }

    fn resolve_response(&self, response: Response) {
        match response {
            Response::Success {
                id: RequestId::Number(id),
                result,
            } => self.finish_request(id, Ok(result)),
            Response::Error {
                id: RequestId::Number(id),
                error,
            } => self.finish_request(id, Err(ClientError::Rpc(error))),
            // Responses for dropped requests or with unknown ids are ignored.
            _ => {}
        }
    }

    fn shutdown(&self, events_tx: &mpsc::UnboundedSender<ClientEvent>, detail: Option<String>) {
        let (pending, writer_tx) = {
            let mut state = lock_state(&self.state);
            if state.disconnected {
                return;
            }
            state.disconnected = true;
            (std::mem::take(&mut state.pending), state.writer_tx.take())
        };
        drop(writer_tx);
        for (_, sender) in pending {
            let _ = sender.send(Err(ClientError::Disconnected));
        }
        let _ = events_tx.send(ClientEvent::Disconnected(detail));
        self.shutdown.cancel();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let handles: Vec<_> = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect();
        for handle in handles {
            handle.abort();
        }
    }
}

struct PendingGuard {
    inner: Arc<Inner>,
    id: i64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock_state(&self.inner.state).pending.remove(&self.id);
    }
}

/// JSON-RPC client for a loom app-server connection.
///
/// Cloning shares one connection; requests from all clones are multiplexed and
/// resolved by id. Dropping every client and [`EventStream`] handle stops the
/// background reader and writer tasks.
#[derive(Clone)]
pub struct AppClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AppClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppClient")
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl AppClient {
    /// True until the connection is closed or the transport fails.
    pub fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    /// Performs the `initialize` handshake with the configured client info and
    /// protocol version. Connecting does not call this automatically.
    pub async fn initialize(&self) -> Result<InitializeResult, ClientError> {
        let capabilities = self.inner.config.initialize_capabilities();
        let params = InitializeParams {
            client_info: self.inner.config.client_info.clone(),
            protocol_version: self.inner.config.protocol_version,
            capabilities,
        };
        let result: InitializeResult = self
            .request_typed(methods::INITIALIZE, Some(&params))
            .await?;
        lock_state(&self.inner.state).server_capabilities = Some(result.capabilities.clone());
        Ok(result)
    }

    /// Negotiated server capabilities cached from the last successful
    /// `initialize`, or `None` before initialization.
    pub fn server_capabilities(&self) -> Option<loom_protocol::ServerCapabilities> {
        lock_state(&self.inner.state).server_capabilities.clone()
    }

    /// Sends an arbitrary request and returns the raw JSON result.
    pub async fn request_raw(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, ClientError> {
        let (id, rx) = {
            let mut state = lock_state(&self.inner.state);
            if state.disconnected {
                return Err(ClientError::Disconnected);
            }
            let Some(writer_tx) = state.writer_tx.clone() else {
                return Err(ClientError::Disconnected);
            };
            let id = state.next_id;
            let next_id = id
                .checked_add(1)
                .ok_or_else(|| ClientError::Protocol("request id overflow".to_string()))?;
            state.next_id = next_id;
            let mut request = Request::new(id, method);
            if let Some(params) = params {
                request = request.with_params(params);
            }
            let line = serde_json::to_string(&request).map_err(|error| {
                ClientError::Protocol(format!("failed to serialize request for {method}: {error}"))
            })?;
            let (tx, rx) = oneshot::channel();
            state.pending.insert(id, tx);
            if writer_tx.send(line).is_err() {
                state.pending.remove(&id);
                return Err(ClientError::Disconnected);
            }
            (id, rx)
        };
        let _guard = PendingGuard {
            inner: self.inner.clone(),
            id,
        };
        rx.await.unwrap_or(Err(ClientError::Disconnected))
    }

    async fn request_typed<P: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        method: &str,
        params: Option<&P>,
    ) -> Result<R, ClientError> {
        let params_value = match params {
            Some(params) => Some(serde_json::to_value(params).map_err(|error| {
                ClientError::Protocol(format!("failed to serialize params for {method}: {error}"))
            })?),
            None => None,
        };
        let result = self.request_raw(method, params_value).await?;
        serde_json::from_value(result)
            .map_err(|error| ClientError::Protocol(format!("invalid result for {method}: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use loom_protocol::ui_descriptors::parse_client_ui_capabilities;
    use serde_json::json;

    use super::*;

    #[test]
    fn with_ui_slots_preserves_modals_true() {
        let config = ClientConfig::new("client", "0.1.0")
            .with_ui_slots([UiCapabilitySlot::Status, UiCapabilitySlot::Footer]);
        let caps = config
            .initialize_capabilities()
            .expect("capabilities should be emitted");
        assert_eq!(
            caps,
            json!({
                "extension_ui": {
                    "slots": ["status", "footer"],
                    "modals": true,
                    "rich_ui": false,
                    "ui_resources": false,
                }
            })
        );
        let parsed = parse_client_ui_capabilities(Some(&caps)).expect("parse caps");
        assert!(parsed.modals);
        assert!(parsed.supports_interactive_modal());
    }

    #[test]
    fn with_ui_modals_false_serializes_false_without_legacy_shortcut() {
        let config = ClientConfig::new("client", "0.1.0")
            .with_extension_ui(true)
            .with_ui_modals(false);
        let caps = config
            .initialize_capabilities()
            .expect("capabilities should be emitted");
        assert_eq!(caps["extension_ui"]["modals"], json!(false));
        let parsed = parse_client_ui_capabilities(Some(&caps)).expect("parse caps");
        assert!(!parsed.modals);
        assert!(!parsed.supports_interactive_modal());
    }

    #[test]
    fn with_ui_resources_true_negotiates_supports_resources_without_rich_ui() {
        let config = ClientConfig::new("client", "0.1.0").with_ui_resources(true);
        let caps = config
            .initialize_capabilities()
            .expect("capabilities should be emitted");
        assert_eq!(caps["extension_ui"]["rich_ui"], json!(false));
        assert_eq!(caps["extension_ui"]["ui_resources"], json!(true));
        let parsed = parse_client_ui_capabilities(Some(&caps)).expect("parse caps");
        assert!(!parsed.rich_ui);
        assert!(parsed.ui_resources);
        assert!(parsed.supports_resources());
    }
}
