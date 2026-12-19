//! Session-side bridge from `loom_ext` extension UI calls to the host
//! app-server broker installed through `SessionBackend::set_extension_ui_broker`.
//!
//! Extension contexts are built during session construction, before the
//! app-server runtime exists and installs its protocol broker. The adapter is
//! therefore always attached to extension loading and reads the broker slot at
//! call time: a broker installed after session creation is visible
//! immediately, and headless/direct sessions that never install one fail closed
//! without hanging.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostExtensionUiBroker, ExtensionUiHandle as HostHandle,
    ExtensionUiRequest as HostRequest,
};
use loom_core::{ErrorKind, LoomError};
use loom_ext::{
    ExtensionUiBroker as ExtExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest,
    ExtensionUiResponse, UiDocument,
};
use loom_protocol::ui::{ExtensionUiResponse as WireResponse, UiDocument as WireDocument};
use loom_protocol::ui_descriptors::UiResourceDeclaration as WireResourceDeclaration;

/// Shared slot holding the host broker for one session. `None` means no UI
/// transport is attached (headless, direct session, or before the app-server
/// installs its broker).
pub(crate) type ExtensionUiSlot = Arc<Mutex<Option<Arc<dyn HostExtensionUiBroker>>>>;

pub(crate) fn extension_ui_slot() -> ExtensionUiSlot {
    Arc::new(Mutex::new(None))
}

/// Adapts the app-server protocol broker to the extension-facing trait for one
/// session. `session_id` is shared with the session because `new_session`
/// changes the active identity while extension contexts stay alive.
#[cfg_attr(not(any(test, feature = "scripting")), allow(dead_code))]
pub(crate) struct SessionExtensionUiBroker {
    slot: ExtensionUiSlot,
    session_id: Arc<Mutex<String>>,
    /// Session id captured when each request was shown, so a handle opened
    /// before `new_session` stays bound to its original session.
    handle_sessions: Mutex<HashMap<String, String>>,
}

#[cfg_attr(not(any(test, feature = "scripting")), allow(dead_code))]
impl SessionExtensionUiBroker {
    pub(crate) fn new(slot: ExtensionUiSlot, session_id: Arc<Mutex<String>>) -> Self {
        Self {
            slot,
            session_id,
            handle_sessions: Mutex::new(HashMap::new()),
        }
    }

    fn host(&self) -> Result<Arc<dyn HostExtensionUiBroker>, LoomError> {
        self.slot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::Config,
                    "extension UI is unavailable: no UI broker installed for this session",
                )
            })
    }

    fn session_id(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn host_handle(&self, handle: &ExtensionUiHandle) -> HostHandle {
        let session_id = self
            .handle_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&handle.request_id)
            .cloned()
            .unwrap_or_else(|| self.session_id());
        HostHandle {
            request_id: handle.request_id.clone(),
            session_id,
            extension: handle.extension.clone(),
            generation: handle.generation,
        }
    }

    fn forget_handle(&self, handle: &ExtensionUiHandle) {
        self.handle_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&handle.request_id);
    }
}

#[cfg_attr(not(any(test, feature = "scripting")), allow(dead_code))]
fn conversion_error(what: &str, error: impl std::fmt::Display) -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        format!("failed to convert extension UI {what}: {error}"),
    )
}

#[cfg_attr(not(any(test, feature = "scripting")), allow(dead_code))]
fn to_wire_document(document: UiDocument) -> Result<WireDocument, LoomError> {
    let value =
        serde_json::to_value(document).map_err(|error| conversion_error("document", error))?;
    serde_json::from_value(value).map_err(|error| conversion_error("document", error))
}

#[cfg_attr(not(any(test, feature = "scripting")), allow(dead_code))]
fn from_wire_response(response: WireResponse) -> Result<ExtensionUiResponse, LoomError> {
    let value =
        serde_json::to_value(response).map_err(|error| conversion_error("response", error))?;
    serde_json::from_value(value).map_err(|error| conversion_error("response", error))
}

#[async_trait]
impl ExtExtensionUiBroker for SessionExtensionUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let host = self.host()?;
        let session_id = self.session_id();
        let document = to_wire_document(request.document)?;
        let handle = host
            .show(HostRequest {
                session_id: session_id.clone(),
                extension: request.extension.clone(),
                generation: request.generation,
                document,
            })
            .await?;
        if handle.session_id != session_id
            || handle.extension != request.extension
            || handle.generation != request.generation
        {
            let _ = host
                .close(&handle, Some("extension UI handle mismatch".to_string()))
                .await;
            return Err(LoomError::new(
                ErrorKind::Internal,
                "extension UI broker returned a handle for another request",
            ));
        }
        self.handle_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(handle.request_id.clone(), session_id);
        Ok(ExtensionUiHandle {
            request_id: handle.request_id,
            extension: handle.extension,
            generation: handle.generation,
        })
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        let host = self.host()?;
        let host_handle = self.host_handle(handle);
        host.update(&host_handle, to_wire_document(document)?).await
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        let host = self.host()?;
        let host_handle = self.host_handle(handle);
        let result = host.close(&host_handle, reason).await;
        self.forget_handle(handle);
        result
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        let host = self.host()?;
        let host_handle = self.host_handle(handle);
        let result = host.wait(&host_handle).await;
        self.forget_handle(handle);
        from_wire_response(result?)
    }

    async fn declare_resource(
        &self,
        declaration: loom_ext::UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        let host = self.host()?;
        let value = serde_json::to_value(declaration)
            .map_err(|error| conversion_error("resource declaration", error))?;
        let wire: WireResourceDeclaration = serde_json::from_value(value)
            .map_err(|error| conversion_error("resource declaration", error))?;
        host.declare_ui_resource(wire).await
    }

    async fn withdraw_resource(&self, uri: &str) -> Result<(), LoomError> {
        let host = self.host()?;
        host.withdraw_ui_resource(uri).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_ext::UiNode;
    use loom_protocol::ui::{ExtensionUiAction as WireAction, UiDocument as WireUiDocument};
    use serde_json::json;

    #[derive(Default)]
    struct HostBrokerLog {
        shows: Vec<HostRequest>,
        updates: Vec<(HostHandle, WireUiDocument)>,
        closes: Vec<(HostHandle, Option<String>)>,
        waits: Vec<HostHandle>,
    }

    struct RecordingHostBroker {
        log: Mutex<HostBrokerLog>,
        returned_handle: Option<HostHandle>,
        wait_error: Option<LoomError>,
    }

    impl RecordingHostBroker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                log: Mutex::new(HostBrokerLog::default()),
                returned_handle: None,
                wait_error: None,
            })
        }
    }

    #[async_trait]
    impl HostExtensionUiBroker for RecordingHostBroker {
        async fn show(&self, request: HostRequest) -> Result<HostHandle, LoomError> {
            let mut log = self.log.lock().unwrap();
            let handle = self.returned_handle.clone().unwrap_or(HostHandle {
                request_id: format!("req-{}", log.shows.len() + 1),
                session_id: request.session_id.clone(),
                extension: request.extension.clone(),
                generation: request.generation,
            });
            log.shows.push(request);
            Ok(handle)
        }

        async fn update(
            &self,
            handle: &HostHandle,
            document: WireUiDocument,
        ) -> Result<(), LoomError> {
            self.log
                .lock()
                .unwrap()
                .updates
                .push((handle.clone(), document));
            Ok(())
        }

        async fn close(
            &self,
            handle: &HostHandle,
            reason: Option<String>,
        ) -> Result<(), LoomError> {
            self.log
                .lock()
                .unwrap()
                .closes
                .push((handle.clone(), reason));
            Ok(())
        }

        async fn wait(&self, handle: &HostHandle) -> Result<WireResponse, LoomError> {
            self.log.lock().unwrap().waits.push(handle.clone());
            if let Some(error) = &self.wait_error {
                return Err(error.clone());
            }
            Ok(WireResponse {
                action: WireAction::Submitted,
                values: [("target".to_string(), json!("prod"))]
                    .into_iter()
                    .collect(),
            })
        }
    }

    fn adapter_with(session_id: &str) -> (SessionExtensionUiBroker, ExtensionUiSlot) {
        let slot = extension_ui_slot();
        let adapter = SessionExtensionUiBroker::new(
            slot.clone(),
            Arc::new(Mutex::new(session_id.to_string())),
        );
        (adapter, slot)
    }

    fn install(slot: &ExtensionUiSlot, broker: Arc<RecordingHostBroker>) {
        *slot.lock().unwrap() = Some(broker);
    }

    fn document() -> UiDocument {
        UiDocument {
            title: Some("Deploy".to_string()),
            body: vec![UiNode::Text {
                text: "target".to_string(),
                link: None,
            }],
        }
    }

    #[tokio::test]
    async fn missing_broker_fails_immediately_with_config_error() {
        let (adapter, _slot) = adapter_with("s-1");
        let error = adapter
            .show(ExtensionUiRequest {
                extension: "ext".to_string(),
                generation: 1,
                document: document(),
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no UI broker"), "{}", error.message);
    }

    #[tokio::test]
    async fn slot_installation_after_adapter_creation_is_observed() {
        let (adapter, slot) = adapter_with("s-1");
        let request = || ExtensionUiRequest {
            extension: "ext".to_string(),
            generation: 2,
            document: document(),
        };
        assert!(adapter.show(request()).await.is_err());

        let host = RecordingHostBroker::new();
        install(&slot, host.clone());
        let handle = adapter.show(request()).await.unwrap();
        assert_eq!(handle.request_id, "req-1");
        assert_eq!(handle.extension, "ext");
        assert_eq!(handle.generation, 2);

        *slot.lock().unwrap() = None;
        let error = adapter.show(request()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
    }

    #[tokio::test]
    async fn roundtrip_converts_protocol_types_and_binds_session_handle_fields() {
        let (adapter, slot) = adapter_with("s-1");
        let host = RecordingHostBroker::new();
        install(&slot, host.clone());

        let handle = adapter
            .show(ExtensionUiRequest {
                extension: "ext".to_string(),
                generation: 3,
                document: document(),
            })
            .await
            .unwrap();
        assert_eq!(
            handle,
            ExtensionUiHandle {
                request_id: "req-1".to_string(),
                extension: "ext".to_string(),
                generation: 3,
            }
        );
        adapter.update(&handle, document()).await.unwrap();
        adapter
            .close(&handle, Some("done".to_string()))
            .await
            .unwrap();
        let response = adapter.wait(&handle).await.unwrap();
        assert_eq!(response.action, loom_ext::ExtensionUiAction::Submitted);
        assert_eq!(response.values.get("target"), Some(&json!("prod")));

        let log = host.log.lock().unwrap();
        assert_eq!(log.shows.len(), 1);
        assert_eq!(
            log.shows[0],
            HostRequest {
                session_id: "s-1".to_string(),
                extension: "ext".to_string(),
                generation: 3,
                document: WireUiDocument {
                    title: Some("Deploy".to_string()),
                    body: vec![loom_protocol::ui::UiNode::Text {
                        text: "target".to_string(),
                        link: None,
                    }],
                },
            }
        );
        let expected_handle = HostHandle {
            request_id: "req-1".to_string(),
            session_id: "s-1".to_string(),
            extension: "ext".to_string(),
            generation: 3,
        };
        assert_eq!(log.updates.len(), 1);
        assert_eq!(log.updates[0].0, expected_handle);
        assert_eq!(
            log.closes,
            vec![(expected_handle.clone(), Some("done".to_string()))]
        );
        assert_eq!(log.waits, vec![expected_handle]);
    }

    #[tokio::test]
    async fn broker_errors_and_mismatched_handles_fail_closed() {
        let (adapter, slot) = adapter_with("s-1");
        let host = Arc::new(RecordingHostBroker {
            log: Mutex::new(HostBrokerLog::default()),
            returned_handle: Some(HostHandle {
                request_id: "req-1".to_string(),
                session_id: "other-session".to_string(),
                extension: "ext".to_string(),
                generation: 1,
            }),
            wait_error: Some(LoomError::new(ErrorKind::Timeout, "timed out")),
        });
        install(&slot, host);
        let error = adapter
            .show(ExtensionUiRequest {
                extension: "ext".to_string(),
                generation: 1,
                document: document(),
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(
            error.message.contains("handle for another request"),
            "{}",
            error.message
        );

        let handle = ExtensionUiHandle {
            request_id: "req-1".to_string(),
            extension: "ext".to_string(),
            generation: 1,
        };
        let error = adapter.wait(&handle).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Timeout);
        assert_eq!(error.message, "timed out");
    }
}
