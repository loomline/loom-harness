//! Extension-facing UI descriptors, client capability negotiation, and
//! optional sandboxed `ui://` resource declarations.
//!
//! Shared data types, limits, and validation rules live in [`loom_ui_contract`].
//! This module re-exports them, adapts [`UiContractError`] into [`LoomError`]
//! with structured `details`, and defines the generation-aware
//! [`UiDescriptorSink`] host seam.

use loom_core::{ErrorKind, LoomError};
use loom_ui_contract::UiContractError;
use serde_json::Value as JsonValue;

use crate::event::Generation;

pub use loom_ui_contract::{
    ClientUiCapabilities, MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES, MAX_UI_DESCRIPTOR_BYTES,
    MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS, MAX_UI_RESOURCE_MESSAGE_BYTES, MAX_UI_RESOURCES,
    MAX_UI_STRUCTURED_CONTENT_BYTES, REASON_INVALID_UI_DESCRIPTOR, REASON_INVALID_UI_RESOURCE,
    REASON_UI_UNSUPPORTED, UiCapabilitySlot, UiCspPolicy, UiDescriptor, UiDescriptorLevel,
    UiDescriptorProgress, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiResourceError,
    UiResourceMessage, UiResourcePermission, UiSlot,
};

fn map_ui_error(error: UiContractError) -> LoomError {
    let details = match error.path {
        Some(path) => serde_json::json!({
            "reason": error.reason,
            "path": path,
        }),
        None => serde_json::json!({
            "reason": error.reason,
        }),
    };
    LoomError::new(ErrorKind::InvalidRequest, error.message).with_details(details)
}

/// Builds the structured error returned when a host or client lacks the
/// optional rich UI resource surface.
pub fn ui_unsupported(message: impl Into<String>) -> LoomError {
    map_ui_error(UiContractError::unsupported(message))
}

/// Host sink for extension UI descriptors and structured render descriptors.
///
/// Implementations own per-session presentation state and enforce collection
/// limits and generation liveness; contexts stamp and validate descriptors
/// before calling the sink so scripts cannot spoof another extension.
pub trait UiDescriptorSink: Send + Sync {
    fn set_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiDescriptor,
    ) -> Result<(), LoomError>;

    fn remove_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        id: &str,
    ) -> Result<bool, LoomError>;

    fn set_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError>;

    fn remove_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, LoomError>;

    fn clear(&self, extension: &str, generation: Generation) -> Result<(), LoomError>;
}

/// Validates a descriptor identifier for removal and lookup paths.
pub(crate) fn validate_ui_descriptor_id(id: &str) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_descriptor_id(id).map_err(map_ui_error)
}

/// Validates a render descriptor custom type for removal and lookup paths.
pub(crate) fn validate_render_custom_type(custom_type: &str) -> Result<(), LoomError> {
    loom_ui_contract::validate_render_custom_type(custom_type).map_err(map_ui_error)
}

/// Validates one descriptor against protocol bounds.
pub fn validate_ui_descriptor(descriptor: &UiDescriptor) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_descriptor(descriptor).map_err(map_ui_error)
}

/// Validates a full descriptor collection: count, per-descriptor bounds,
/// unique `(extension, id)` keys, and total serialized bytes.
pub fn validate_ui_descriptors(descriptors: &[UiDescriptor]) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_descriptors(descriptors).map_err(map_ui_error)
}

/// Validates one render descriptor against protocol bounds.
pub fn validate_ui_render_descriptor(descriptor: &UiRenderDescriptor) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_render_descriptor(descriptor).map_err(map_ui_error)
}

/// Validates a full render descriptor collection.
pub fn validate_ui_render_descriptors(descriptors: &[UiRenderDescriptor]) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_render_descriptors(descriptors).map_err(map_ui_error)
}

/// Parses the `initialize` `capabilities` value into UI capabilities.
///
/// Structured capability objects fail closed: omitted `slots` yield no slots
/// rather than inheriting every slot. Only the legacy boolean `extension_ui:
/// true` enables all descriptor slots.
pub fn parse_client_ui_capabilities(
    capabilities: Option<&JsonValue>,
) -> Result<ClientUiCapabilities, LoomError> {
    loom_ui_contract::parse_client_ui_capabilities(capabilities).map_err(map_ui_error)
}

/// Validates one rich resource declaration: URI scheme and extension match,
/// fallback text, structured content bounds, CSP allowlist restrictions, and
/// permission list bounds.
pub fn validate_ui_resource_declaration(
    declaration: &UiResourceDeclaration,
) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resource_declaration(declaration).map_err(map_ui_error)
}

/// Validates a list of resource declarations (count, each declaration, unique
/// URIs, total bytes).
pub fn validate_ui_resources(resources: &[UiResourceDeclaration]) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resources(resources).map_err(map_ui_error)
}

/// Validates one bounded resource JSON-RPC message: JSON-RPC 2.0 version,
/// request/response shape, allowlisted methods, id shape, and total size.
pub fn validate_ui_resource_message(message: &UiResourceMessage) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_resource_message(message).map_err(map_ui_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_ui_contract_error_with_exact_loom_error_details() {
        let error = validate_ui_descriptor(&UiDescriptor {
            extension: "ext".to_string(),
            id: "1bad".to_string(),
            slot: UiSlot::Status,
            text: "ok".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
        })
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert_eq!(
            error.details,
            Some(json!({
                "reason": REASON_INVALID_UI_DESCRIPTOR,
                "path": "id",
            }))
        );

        let unsupported = ui_unsupported("no rich ui");
        assert_eq!(unsupported.kind, ErrorKind::InvalidRequest);
        assert_eq!(unsupported.message, "no rich ui");
        assert_eq!(
            unsupported.details,
            Some(json!({ "reason": REASON_UI_UNSUPPORTED }))
        );
    }

    #[test]
    fn parse_client_ui_capabilities_fails_closed_when_slots_omitted() {
        let omitted = parse_client_ui_capabilities(Some(&json!({
            "extension_ui": { "rich_ui": false }
        })))
        .unwrap();
        assert_eq!(omitted, ClientUiCapabilities::none());
        assert!(omitted.slots.is_empty());

        let empty_object = parse_client_ui_capabilities(Some(&json!({
            "ui": {}
        })))
        .unwrap();
        assert_eq!(empty_object, ClientUiCapabilities::none());

        let rich_only = parse_client_ui_capabilities(Some(&json!({
            "extension_ui": { "rich_ui": true }
        })))
        .unwrap();
        assert!(rich_only.slots.is_empty());
        assert!(rich_only.rich_ui);
        assert!(!rich_only.ui_resources);
    }
}
