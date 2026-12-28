//! Declarative, bounded UI documents, responses, handles, and validation.
//!
//! Only bounded declarative trees and scalar response values cross this
//! contract; protocol RPC envelopes live in `loom-protocol`.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::UiContractError;
use crate::validate::{check_id_syntax, check_text, is_false};

/// Maximum serialized document or response size in bytes.
pub const MAX_UI_DOCUMENT_BYTES: usize = 64 * 1024;
/// Maximum number of nodes in one document tree.
pub const MAX_UI_NODES: usize = 256;
/// Maximum nesting depth of row/form containers.
pub const MAX_UI_DEPTH: usize = 8;
/// Maximum byte length of any single text field.
pub const MAX_UI_TEXT_BYTES: usize = 4096;
/// Maximum byte length of an interactive field id, descriptor id, or value key.
pub const MAX_UI_ID_BYTES: usize = 64;
/// Maximum number of strings in a select `options` list.
pub const MAX_UI_OPTIONS: usize = 64;
/// Maximum number of entries in a list node.
pub const MAX_UI_LIST_ITEMS: usize = 128;
/// Maximum number of keys in a response `values` map.
pub const MAX_UI_VALUES: usize = 64;
/// Maximum byte length of a string response value.
pub const MAX_UI_VALUE_BYTES: usize = 4096;

/// Structured reason for malformed UI documents.
pub const REASON_INVALID_UI_DOCUMENT: &str = "invalid_ui_document";
/// Structured reason for malformed UI response values.
pub const REASON_INVALID_UI_VALUES: &str = "invalid_ui_values";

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
    Markdown {
        text: String,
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

/// One entry in a [`UiNode::List`] node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiListItem {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// Terminal user action for an interactive extension UI request.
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

/// Request context passed when an extension shows an interactive UI document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionUiRequest {
    pub extension: String,
    pub generation: u64,
    pub document: UiDocument,
}

/// Opaque handle returned when showing an extension UI request and required for
/// update, close, and wait. Binds the request to the originating extension and
/// generation so brokers can reject foreign handles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionUiHandle {
    pub request_id: String,
    pub extension: String,
    pub generation: u64,
}

fn check_link(link: &str, path: &str) -> Result<(), UiContractError> {
    let after_scheme = link
        .strip_prefix("http://")
        .or_else(|| link.strip_prefix("https://"));
    let Some(rest) = after_scheme else {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            path,
            "link must start with http:// or https://",
        ));
    };
    if rest.is_empty() {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            path,
            "link must include a host",
        ));
    }
    if link.len() > MAX_UI_TEXT_BYTES {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            path,
            format!("link exceeds {MAX_UI_TEXT_BYTES} bytes"),
        ));
    }
    if link.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            path,
            "link must not contain whitespace or control characters",
        ));
    }
    Ok(())
}

fn check_unique_id(
    id: &str,
    path: &str,
    seen: &mut HashSet<String>,
) -> Result<(), UiContractError> {
    check_id_syntax(id, path, "id", REASON_INVALID_UI_DOCUMENT)?;
    if !seen.insert(id.to_string()) {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            path,
            format!("duplicate interactive id: {id}"),
        ));
    }
    Ok(())
}

struct DocValidator {
    nodes: usize,
    ids: HashSet<String>,
}

impl DocValidator {
    fn node(&mut self, node: &UiNode, path: &str, depth: usize) -> Result<(), UiContractError> {
        if depth > MAX_UI_DEPTH {
            return Err(UiContractError::invalid(
                REASON_INVALID_UI_DOCUMENT,
                path,
                format!("nesting exceeds depth {MAX_UI_DEPTH}"),
            ));
        }
        self.nodes += 1;
        if self.nodes > MAX_UI_NODES {
            return Err(UiContractError::invalid(
                REASON_INVALID_UI_DOCUMENT,
                path,
                format!("document exceeds {MAX_UI_NODES} nodes"),
            ));
        }
        match node {
            UiNode::Text { text, link } => {
                check_text(
                    text,
                    &format!("{path}.text"),
                    MAX_UI_TEXT_BYTES,
                    REASON_INVALID_UI_DOCUMENT,
                )?;
                if let Some(link) = link {
                    check_link(link, &format!("{path}.link"))?;
                }
            }
            UiNode::Markdown { text } => {
                check_text(
                    text,
                    &format!("{path}.text"),
                    MAX_UI_TEXT_BYTES,
                    REASON_INVALID_UI_DOCUMENT,
                )?;
            }
            UiNode::Row { children } => {
                for (index, child) in children.iter().enumerate() {
                    self.node(child, &format!("{path}.children[{index}]"), depth + 1)?;
                }
            }
            UiNode::Select {
                id,
                label,
                options,
                default,
            } => {
                check_unique_id(id, &format!("{path}.id"), &mut self.ids)?;
                check_text(
                    label,
                    &format!("{path}.label"),
                    MAX_UI_TEXT_BYTES,
                    REASON_INVALID_UI_DOCUMENT,
                )?;
                if options.is_empty() || options.len() > MAX_UI_OPTIONS {
                    return Err(UiContractError::invalid(
                        REASON_INVALID_UI_DOCUMENT,
                        format!("{path}.options"),
                        format!("select must have 1..={MAX_UI_OPTIONS} options"),
                    ));
                }
                for (index, option) in options.iter().enumerate() {
                    check_text(
                        option,
                        &format!("{path}.options[{index}]"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
                if let Some(default) = default
                    && !options.iter().any(|option| option == default)
                {
                    return Err(UiContractError::invalid(
                        REASON_INVALID_UI_DOCUMENT,
                        format!("{path}.default"),
                        "select default must match one of the options",
                    ));
                }
            }
            UiNode::Confirm { id, label, .. } => {
                check_unique_id(id, &format!("{path}.id"), &mut self.ids)?;
                check_text(
                    label,
                    &format!("{path}.label"),
                    MAX_UI_TEXT_BYTES,
                    REASON_INVALID_UI_DOCUMENT,
                )?;
            }
            UiNode::Input {
                id,
                label,
                placeholder,
                default,
                ..
            } => {
                check_unique_id(id, &format!("{path}.id"), &mut self.ids)?;
                check_text(
                    label,
                    &format!("{path}.label"),
                    MAX_UI_TEXT_BYTES,
                    REASON_INVALID_UI_DOCUMENT,
                )?;
                if let Some(placeholder) = placeholder {
                    check_text(
                        placeholder,
                        &format!("{path}.placeholder"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
                if let Some(default) = default {
                    check_text(
                        default,
                        &format!("{path}.default"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
            }
            UiNode::Form {
                fields,
                submit_label,
            } => {
                if let Some(submit_label) = submit_label {
                    check_text(
                        submit_label,
                        &format!("{path}.submit_label"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
                for (index, field) in fields.iter().enumerate() {
                    self.node(field, &format!("{path}.fields[{index}]"), depth + 1)?;
                }
            }
            UiNode::List { items } => {
                if items.len() > MAX_UI_LIST_ITEMS {
                    return Err(UiContractError::invalid(
                        REASON_INVALID_UI_DOCUMENT,
                        format!("{path}.items"),
                        format!("list exceeds {MAX_UI_LIST_ITEMS} items"),
                    ));
                }
                for (index, item) in items.iter().enumerate() {
                    check_text(
                        &item.label,
                        &format!("{path}.items[{index}].label"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                    if let Some(detail) = &item.detail {
                        check_text(
                            detail,
                            &format!("{path}.items[{index}].detail"),
                            MAX_UI_TEXT_BYTES,
                            REASON_INVALID_UI_DOCUMENT,
                        )?;
                    }
                    if let Some(link) = &item.link {
                        check_link(link, &format!("{path}.items[{index}].link"))?;
                    }
                }
            }
            UiNode::Progress {
                label,
                current,
                total,
            } => {
                if let Some(label) = label {
                    check_text(
                        label,
                        &format!("{path}.label"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
                if let Some(total) = total {
                    if *total == 0 {
                        return Err(UiContractError::invalid(
                            REASON_INVALID_UI_DOCUMENT,
                            format!("{path}.total"),
                            "progress total must be positive",
                        ));
                    }
                    if *current > *total {
                        return Err(UiContractError::invalid(
                            REASON_INVALID_UI_DOCUMENT,
                            format!("{path}.current"),
                            "progress current must not exceed total",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Validates a UI document against contract bounds: serialized size, node
/// count, nesting depth, text sizes, link schemes, interactive id syntax and
/// uniqueness, select defaults, and progress bounds.
pub fn validate_ui_document(document: &UiDocument) -> Result<(), UiContractError> {
    let serialized = serde_json::to_vec(document).map_err(|error| {
        UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            "document",
            format!("document is not serializable: {error}"),
        )
    })?;
    if serialized.len() > MAX_UI_DOCUMENT_BYTES {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            "document",
            format!("document exceeds {MAX_UI_DOCUMENT_BYTES} bytes"),
        ));
    }
    if let Some(title) = &document.title {
        check_text(
            title,
            "title",
            MAX_UI_TEXT_BYTES,
            REASON_INVALID_UI_DOCUMENT,
        )?;
    }
    let mut validator = DocValidator {
        nodes: 0,
        ids: HashSet::new(),
    };
    for (index, node) in document.body.iter().enumerate() {
        validator.node(node, &format!("body[{index}]"), 1)?;
    }
    Ok(())
}

/// Validates response values: bounded key count, id-shaped keys, scalar JSON
/// values, bounded string lengths, and bounded total serialized size.
pub fn validate_ui_values(values: &BTreeMap<String, JsonValue>) -> Result<(), UiContractError> {
    if values.len() > MAX_UI_VALUES {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_VALUES,
            "values",
            format!("values exceeds {MAX_UI_VALUES} entries"),
        ));
    }
    for (key, value) in values {
        let path = format!("values.{key}");
        check_id_syntax(key, &path, "value key", REASON_INVALID_UI_VALUES)?;
        match value {
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
            JsonValue::String(text) => {
                check_text(text, &path, MAX_UI_VALUE_BYTES, REASON_INVALID_UI_VALUES)?;
            }
            JsonValue::Array(_) | JsonValue::Object(_) => {
                return Err(UiContractError::invalid(
                    REASON_INVALID_UI_VALUES,
                    &path,
                    "value must be a scalar (string, bool, number, or null)",
                ));
            }
        }
    }
    let serialized = serde_json::to_vec(values).map_err(|error| {
        UiContractError::invalid(
            REASON_INVALID_UI_VALUES,
            "values",
            format!("values are not serializable: {error}"),
        )
    })?;
    if serialized.len() > MAX_UI_DOCUMENT_BYTES {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_VALUES,
            "values",
            format!("values exceeds {MAX_UI_DOCUMENT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Validates a complete extension UI response (action and scalar values).
pub fn validate_ui_response(response: &ExtensionUiResponse) -> Result<(), UiContractError> {
    validate_ui_values(&response.values)
}
