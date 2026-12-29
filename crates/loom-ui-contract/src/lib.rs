//! Pure, zero-I/O UI contracts shared across extensions, wire protocol, and
//! frontends.

pub mod descriptors;
pub mod document;
pub mod error;
pub mod resources;
pub mod state;
mod validate;

pub use descriptors::{
    ClientUiCapabilities, KeybindingHint, MAX_UI_DESCRIPTOR_BYTES, MAX_UI_DESCRIPTOR_LINE_BYTES,
    MAX_UI_DESCRIPTOR_LINES, MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS,
    MAX_UI_STRUCTURED_CONTENT_BYTES, REASON_INVALID_UI_DESCRIPTOR, REASON_UI_UNSUPPORTED,
    UiCapabilitySlot, UiDescriptor, UiDescriptorLevel, UiDescriptorProgress, UiRenderDescriptor,
    UiRenderKind, UiRenderSlots, UiSlot, parse_client_ui_capabilities, validate_render_custom_type,
    validate_ui_descriptor, validate_ui_descriptor_id, validate_ui_descriptors,
    validate_ui_render_descriptor, validate_ui_render_descriptors,
};
pub use document::{
    ExtensionUiAction, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, MAX_UI_ACTIONS,
    MAX_UI_CODE_BYTES, MAX_UI_DEPTH, MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_LIST_ITEMS,
    MAX_UI_MULTI_SELECT_VALUES, MAX_UI_NODES, MAX_UI_OPTIONS, MAX_UI_TEXT_BYTES,
    MAX_UI_VALUE_BYTES, MAX_UI_VALUES, REASON_INVALID_UI_DOCUMENT, REASON_INVALID_UI_VALUES,
    UiAction, UiActionStyle, UiDocument, UiListItem, UiNode, validate_ui_document,
    validate_ui_response, validate_ui_response_for_document, validate_ui_values,
    validate_ui_values_for_document,
};
pub use error::UiContractError;
pub use resources::{
    MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES, MAX_UI_RESOURCE_MESSAGE_BYTES,
    MAX_UI_RESOURCE_PERMISSIONS, MAX_UI_RESOURCES, REASON_INVALID_UI_RESOURCE, UiCspPolicy,
    UiResourceDeclaration, UiResourceError, UiResourceMessage, UiResourcePermission,
    parse_ui_resource_uri, validate_ui_resource_declaration, validate_ui_resource_message,
    validate_ui_resource_message_for_extension, validate_ui_resources,
};
pub use state::{ExtensionStateLevel, ExtensionStateStatus};
