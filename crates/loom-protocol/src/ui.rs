//! Declarative, bounded UI documents and responses for extension custom UI.
//!
//! Contract types and validation live in `loom-ui-contract`; this module adds
//! the protocol RPC envelopes and maps validation errors to `LoomError`.

use std::collections::BTreeMap;

use loom_core::{ErrorKind, LoomError};
use loom_ui_contract::UiContractError;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

pub use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiResponse, MAX_UI_ACTIONS, MAX_UI_CODE_BYTES, MAX_UI_DEPTH,
    MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_LIST_ITEMS, MAX_UI_MULTI_SELECT_VALUES,
    MAX_UI_NODES, MAX_UI_OPTIONS, MAX_UI_TEXT_BYTES, MAX_UI_VALUE_BYTES, MAX_UI_VALUES,
    REASON_INVALID_UI_DOCUMENT, REASON_INVALID_UI_VALUES, UiAction, UiActionStyle, UiDocument,
    UiListItem, UiNode,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiShowParams {
    pub session_id: String,
    pub request_id: String,
    pub extension: String,
    pub generation: u64,
    pub document: UiDocument,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiUpdateParams {
    pub request_id: String,
    pub document: UiDocument,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiCloseParams {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiResolveParams {
    pub session_id: String,
    pub request_id: String,
    pub action: ExtensionUiAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionUiResolveResult {
    pub request_id: String,
    pub resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiResourceMessageParams {
    pub session_id: String,
    pub uri: String,
    pub message: loom_ui_contract::UiResourceMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionUiResourceMessageResult {
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<loom_ui_contract::UiResourceMessage>,
}

pub(crate) fn to_loom_error(err: UiContractError) -> LoomError {
    let details = match err.path {
        Some(path) => serde_json::json!({
            "reason": err.reason,
            "path": path,
        }),
        None => serde_json::json!({
            "reason": err.reason,
        }),
    };
    LoomError::new(ErrorKind::InvalidRequest, err.message).with_details(details)
}

/// Validates a UI document against the protocol bounds: serialized size, node
/// count, nesting depth, text sizes, link schemes, interactive id syntax and
/// uniqueness, select defaults, and progress bounds. Errors are structured
/// `InvalidRequest` with `details.reason` and `details.path`.
pub fn validate_ui_document(document: &UiDocument) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_document(document).map_err(to_loom_error)
}

/// Validates response values: bounded key count, id-shaped keys, scalar JSON
/// values, bounded string lengths, and bounded total serialized size.
pub fn validate_ui_values(values: &BTreeMap<String, JsonValue>) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_values(values).map_err(to_loom_error)
}

/// Validates a complete extension UI response (action, optional `action_id`,
/// and scalar or bounded string-array values).
pub fn validate_ui_response(response: &ExtensionUiResponse) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_response(response).map_err(to_loom_error)
}

/// Validates response values against `document`'s declared `multi_select`
/// options.
pub fn validate_ui_values_for_document(
    document: &UiDocument,
    values: &BTreeMap<String, JsonValue>,
) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_values_for_document(document, values).map_err(to_loom_error)
}

/// Validates a complete extension UI response against `document`'s declared
/// `actions` and `multi_select` options.
pub fn validate_ui_response_for_document(
    document: &UiDocument,
    response: &ExtensionUiResponse,
) -> Result<(), LoomError> {
    loom_ui_contract::validate_ui_response_for_document(document, response).map_err(to_loom_error)
}
