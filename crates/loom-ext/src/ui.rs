//! Extension custom UI contracts.
//!
//! Shared declarative document, response, request, and handle types are
//! re-exported from [`loom_ui_contract`] so extensions, the wire protocol, and
//! frontends share one definition. Hosts install an [`ExtensionUiBroker`] on
//! [`crate::ExtensionHost`] and every extension context validates capability,
//! generation, broker presence, and handle ownership before calling it.

use async_trait::async_trait;
use loom_core::LoomError;

pub use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse,
    MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_TEXT_BYTES, UiDocument, UiListItem, UiNode,
};

/// Host-facing broker for extension custom UI.
///
/// Implementations own validation and rendering/transport; the extension
/// context enforces capability, generation, broker presence, and handle
/// ownership before each call.
#[async_trait]
pub trait ExtensionUiBroker: Send + Sync {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError>;
    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError>;
    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError>;
    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError>;

    /// Declares or replaces a sandboxed `ui://` resource. Hosts that do not
    /// implement the optional rich UI surface fail closed by default.
    async fn declare_resource(
        &self,
        _declaration: crate::ui_descriptors::UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        Err(crate::ui_descriptors::ui_unsupported(
            "ui resources are not supported by this host",
        ))
    }

    /// Withdraws a previously declared resource by URI. Fails closed by
    /// default when the host has no rich resource surface.
    async fn withdraw_resource(&self, _uri: &str) -> Result<(), LoomError> {
        Err(crate::ui_descriptors::ui_unsupported(
            "ui resources are not supported by this host",
        ))
    }
}
