//! Extension custom UI contracts.
//!
//! These types mirror the wire shapes of `loom-protocol::ui` without depending
//! on the protocol crate: extensions only see bounded declarative documents and
//! scalar response values. Hosts install an [`ExtensionUiBroker`] on the
//! [`crate::ExtensionHost`] and every extension context validates capability,
//! generation, broker presence, and handle ownership before calling it.

use std::collections::BTreeMap;

use async_trait::async_trait;
use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Maximum byte length of any single UI text field.
pub const MAX_UI_TEXT_BYTES: usize = 4096;
/// Maximum byte length of an interactive field id or descriptor id.
pub const MAX_UI_ID_BYTES: usize = 64;
/// Maximum serialized UI document or descriptor collection size in bytes.
pub const MAX_UI_DOCUMENT_BYTES: usize = 64 * 1024;

/// Declarative UI request shown to the user. `body` is a bounded tree of
/// nodes; interactive nodes carry unique ids that map to response values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: Vec<UiNode>,
}

/// One declarative UI node. The `type` tag selects the variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiNode {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
    },
    Row {
        children: Vec<UiNode>,
    },
    Select {
        id: String,
        label: String,
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
    },
    Confirm {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<bool>,
    },
    Input {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        secret: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        multiline: bool,
    },
    Form {
        fields: Vec<UiNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submit_label: Option<String>,
    },
    List {
        items: Vec<UiListItem>,
    },
    Progress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        current: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiListItem {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionUiAction {
    Submitted,
    Cancelled,
}

/// Client response to an extension UI request. `values` maps interactive node
/// ids to scalar JSON values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionUiResponse {
    pub action: ExtensionUiAction,
    #[serde(default)]
    pub values: BTreeMap<String, JsonValue>,
}

/// Request context passed to [`ExtensionUiBroker::show`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionUiRequest {
    pub extension: String,
    pub generation: u64,
    pub document: UiDocument,
}

/// Opaque handle returned by [`ExtensionUiBroker::show`] and required for
/// update, close, and wait. It binds the request to the extension and
/// generation that raised it so contexts can reject foreign handles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiHandle {
    pub request_id: String,
    pub extension: String,
    pub generation: u64,
}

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
