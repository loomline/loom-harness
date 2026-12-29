//! Protocol-level extension UI descriptors, client capability negotiation, and
//! optional sandboxed `ui://` resource declarations.
//!
//! Contract types and validation live in `loom-ui-contract`; this module
//! re-exports them and wraps validation errors into `LoomError`.

use loom_core::LoomError;
use loom_ui_contract::UiContractError;
use serde_json::Value as JsonValue;

use crate::ui::to_loom_error;

pub use loom_ui_contract::{
    ClientUiCapabilities, KeybindingHint, MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES,
    MAX_UI_DESCRIPTOR_BYTES, MAX_UI_DESCRIPTOR_LINE_BYTES, MAX_UI_DESCRIPTOR_LINES,
    MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS, MAX_UI_RESOURCE_MESSAGE_BYTES,
    MAX_UI_RESOURCE_PERMISSIONS, MAX_UI_RESOURCES, MAX_UI_STRUCTURED_CONTENT_BYTES,
    REASON_INVALID_UI_DESCRIPTOR, REASON_INVALID_UI_RESOURCE, REASON_UI_UNSUPPORTED,
    UiCapabilitySlot, UiCspPolicy, UiDescriptor, UiDescriptorLevel, UiDescriptorProgress,
    UiRenderDescriptor, UiRenderKind, UiRenderSlots, UiResourceDeclaration, UiResourceError,
    UiResourceMessage, UiResourcePermission, UiSlot,
};

/// Parses a `ui://<extension>/<path>` URI into `(extension, path)`.
pub fn parse_ui_resource_uri(uri: &str) -> Result<(&str, &str), LoomError> {
    loom_ui_contract::parse_ui_resource_uri(uri).map_err(to_loom_error)
}

/// Validates one descriptor against protocol bounds.
pub fn validate_ui_descriptor(descriptor: &UiDescriptor) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_descriptor(descriptor).map_err(to_loom_error)
}

/// Validates a full descriptor collection: count, per-descriptor bounds,
/// unique `(extension, id)` keys, and total serialized bytes.
pub fn validate_ui_descriptors(descriptors: &[UiDescriptor]) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_descriptors(descriptors).map_err(to_loom_error)
}

/// Validates one render descriptor against protocol bounds.
pub fn validate_ui_render_descriptor(descriptor: &UiRenderDescriptor) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_render_descriptor(descriptor).map_err(to_loom_error)
}

/// Validates a full render descriptor collection.
pub fn validate_ui_render_descriptors(descriptors: &[UiRenderDescriptor]) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_render_descriptors(descriptors).map_err(to_loom_error)
}

/// Parses the `initialize` `capabilities` value into UI capabilities.
pub fn parse_client_ui_capabilities(
    capabilities: Option<&JsonValue>,
) -> Result<ClientUiCapabilities, LoomError> {
    loom_ui_contract::parse_client_ui_capabilities(capabilities).map_err(to_loom_error)
}

/// Validates one rich resource declaration: URI scheme and extension match,
/// fallback text, structured content bounds, CSP allowlist restrictions, and
/// permission list bounds.
pub fn validate_ui_resource_declaration(
    declaration: &UiResourceDeclaration,
) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resource_declaration(declaration).map_err(to_loom_error)
}

/// Validates a list of resource declarations (count, each declaration, unique
/// URIs, total bytes).
pub fn validate_ui_resources(resources: &[UiResourceDeclaration]) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resources(resources).map_err(to_loom_error)
}

/// Validates one bounded resource JSON-RPC message: JSON-RPC 2.0 version,
/// request/response shape, allowlisted methods, id shape, and total size.
pub fn validate_ui_resource_message(message: &UiResourceMessage) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resource_message(message).map_err(to_loom_error)
}

/// Validates one bounded resource JSON-RPC message for `owner_extension`,
/// allowing `ext/<owner_extension>/*` and rejecting cross-extension calls.
pub fn validate_ui_resource_message_for_extension(
    owner_extension: &str,
    message: &UiResourceMessage,
) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resource_message_for_extension(owner_extension, message)
        .map_err(to_loom_error)
}

/// Builds a structured `InvalidRequest` error indicating the host or client
/// cannot accept a rich UI declaration or message.
pub fn ui_unsupported(message: impl Into<String>) -> LoomError {
    to_loom_error(UiContractError::unsupported(message))
}
