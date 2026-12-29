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
/// Maximum number of entries in a multi-select response array.
pub const MAX_UI_MULTI_SELECT_VALUES: usize = MAX_UI_OPTIONS;
/// Maximum number of explicit action buttons on a UI document.
pub const MAX_UI_ACTIONS: usize = 16;
/// Maximum byte length of a code or diff block body.
pub const MAX_UI_CODE_BYTES: usize = 32 * 1024;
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

/// Visual emphasis hint for a [`UiAction`] button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiActionStyle {
    #[default]
    Default,
    Primary,
    Danger,
}

/// Explicit action button attached to a [`UiDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub style: UiActionStyle,
}

/// Declarative UI request shown to the user. `body` is a bounded tree of
/// nodes; interactive nodes carry unique ids that map to response values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: Vec<UiNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<UiAction>,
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
    Code {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        code: String,
    },
    Diff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        diff: String,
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
    MultiSelect {
        id: String,
        label: String,
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default: Vec<String>,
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
/// ids to scalar JSON values or bounded string arrays (for `multi_select`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionUiResponse {
    pub action: ExtensionUiAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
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
            UiNode::Code { language, code } => {
                if let Some(language) = language {
                    check_text(
                        language,
                        &format!("{path}.language"),
                        MAX_UI_ID_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
                check_text(
                    code,
                    &format!("{path}.code"),
                    MAX_UI_CODE_BYTES,
                    REASON_INVALID_UI_DOCUMENT,
                )?;
            }
            UiNode::Diff {
                path: diff_path,
                diff,
            } => {
                if let Some(diff_path) = diff_path {
                    check_text(
                        diff_path,
                        &format!("{path}.path"),
                        MAX_UI_TEXT_BYTES,
                        REASON_INVALID_UI_DOCUMENT,
                    )?;
                }
                check_text(
                    diff,
                    &format!("{path}.diff"),
                    MAX_UI_CODE_BYTES,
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
            UiNode::MultiSelect {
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
                        format!("multi_select must have 1..={MAX_UI_OPTIONS} options"),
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
                if default.len() > MAX_UI_MULTI_SELECT_VALUES {
                    return Err(UiContractError::invalid(
                        REASON_INVALID_UI_DOCUMENT,
                        format!("{path}.default"),
                        format!("multi_select default exceeds {MAX_UI_MULTI_SELECT_VALUES} items"),
                    ));
                }
                let mut seen_defaults = HashSet::new();
                for (index, value) in default.iter().enumerate() {
                    if !options.iter().any(|option| option == value) {
                        return Err(UiContractError::invalid(
                            REASON_INVALID_UI_DOCUMENT,
                            format!("{path}.default[{index}]"),
                            "multi_select default entries must match declared options",
                        ));
                    }
                    if !seen_defaults.insert(value.as_str()) {
                        return Err(UiContractError::invalid(
                            REASON_INVALID_UI_DOCUMENT,
                            format!("{path}.default[{index}]"),
                            format!("duplicate multi_select default: {value}"),
                        ));
                    }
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
    if document.actions.len() > MAX_UI_ACTIONS {
        return Err(UiContractError::invalid(
            REASON_INVALID_UI_DOCUMENT,
            "actions",
            format!("document exceeds {MAX_UI_ACTIONS} actions"),
        ));
    }
    let mut action_ids = HashSet::new();
    for (index, action) in document.actions.iter().enumerate() {
        check_id_syntax(
            &action.id,
            &format!("actions[{index}].id"),
            "action id",
            REASON_INVALID_UI_DOCUMENT,
        )?;
        if !action_ids.insert(action.id.as_str()) {
            return Err(UiContractError::invalid(
                REASON_INVALID_UI_DOCUMENT,
                format!("actions[{index}].id"),
                format!("duplicate action id: {}", action.id),
            ));
        }
        check_text(
            &action.label,
            &format!("actions[{index}].label"),
            MAX_UI_TEXT_BYTES,
            REASON_INVALID_UI_DOCUMENT,
        )?;
        if action.label.trim().is_empty() {
            return Err(UiContractError::invalid(
                REASON_INVALID_UI_DOCUMENT,
                format!("actions[{index}].label"),
                "action label must not be empty",
            ));
        }
    }
    Ok(())
}

/// Validates response values: bounded key count, id-shaped keys, scalar JSON
/// values or bounded string arrays (for `multi_select`), bounded string
/// lengths, and bounded total serialized size.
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
            JsonValue::Array(items) => {
                if items.len() > MAX_UI_MULTI_SELECT_VALUES {
                    return Err(UiContractError::invalid(
                        REASON_INVALID_UI_VALUES,
                        &path,
                        format!("array value exceeds {MAX_UI_MULTI_SELECT_VALUES} entries"),
                    ));
                }
                for (index, item) in items.iter().enumerate() {
                    let item_path = format!("{path}[{index}]");
                    let Some(text) = item.as_str() else {
                        return Err(UiContractError::invalid(
                            REASON_INVALID_UI_VALUES,
                            &item_path,
                            "array value entries must be strings",
                        ));
                    };
                    check_text(
                        text,
                        &item_path,
                        MAX_UI_VALUE_BYTES,
                        REASON_INVALID_UI_VALUES,
                    )?;
                }
            }
            JsonValue::Object(_) => {
                return Err(UiContractError::invalid(
                    REASON_INVALID_UI_VALUES,
                    &path,
                    "value must be a scalar or string array",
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

fn collect_multi_select_options<'a>(
    nodes: &'a [UiNode],
    out: &mut BTreeMap<&'a str, &'a [String]>,
) {
    for node in nodes {
        match node {
            UiNode::MultiSelect { id, options, .. } => {
                out.insert(id.as_str(), options.as_slice());
            }
            UiNode::Row { children } => collect_multi_select_options(children, out),
            UiNode::Form { fields, .. } => collect_multi_select_options(fields, out),
            UiNode::Text { .. }
            | UiNode::Markdown { .. }
            | UiNode::Code { .. }
            | UiNode::Diff { .. }
            | UiNode::Select { .. }
            | UiNode::Confirm { .. }
            | UiNode::Input { .. }
            | UiNode::List { .. }
            | UiNode::Progress { .. } => {}
        }
    }
}

/// Validates response values against `document`'s declared `multi_select`
/// options (and rejects arrays for non-`multi_select` keys).
pub fn validate_ui_values_for_document(
    document: &UiDocument,
    values: &BTreeMap<String, JsonValue>,
) -> Result<(), UiContractError> {
    validate_ui_values(values)?;
    let mut multi_selects = BTreeMap::new();
    collect_multi_select_options(&document.body, &mut multi_selects);
    for (key, value) in values {
        let Some(items) = value.as_array() else {
            continue;
        };
        let path = format!("values.{key}");
        let Some(options) = multi_selects.get(key.as_str()) else {
            return Err(UiContractError::invalid(
                REASON_INVALID_UI_VALUES,
                &path,
                "array values are only allowed for multi_select nodes",
            ));
        };
        let mut seen = HashSet::new();
        for (index, item) in items.iter().enumerate() {
            let text = item.as_str().expect("checked by validate_ui_values");
            if !options.iter().any(|option| option == text) {
                return Err(UiContractError::invalid(
                    REASON_INVALID_UI_VALUES,
                    format!("{path}[{index}]"),
                    format!("multi_select value is not in declared options: {text}"),
                ));
            }
            if !seen.insert(text) {
                return Err(UiContractError::invalid(
                    REASON_INVALID_UI_VALUES,
                    format!("{path}[{index}]"),
                    format!("duplicate multi_select value: {text}"),
                ));
            }
        }
    }
    Ok(())
}

/// Validates a complete extension UI response (optional `action_id` syntax and
/// value bounds).
pub fn validate_ui_response(response: &ExtensionUiResponse) -> Result<(), UiContractError> {
    if let Some(action_id) = &response.action_id {
        check_id_syntax(
            action_id,
            "action_id",
            "action_id",
            REASON_INVALID_UI_VALUES,
        )?;
    }
    validate_ui_values(&response.values)
}

/// Validates a complete extension UI response against `document`'s declared
/// `actions` and `multi_select` options.
pub fn validate_ui_response_for_document(
    document: &UiDocument,
    response: &ExtensionUiResponse,
) -> Result<(), UiContractError> {
    if let Some(action_id) = &response.action_id {
        check_id_syntax(
            action_id,
            "action_id",
            "action_id",
            REASON_INVALID_UI_VALUES,
        )?;
        if !document
            .actions
            .iter()
            .any(|action| action.id == *action_id)
        {
            return Err(UiContractError::invalid(
                REASON_INVALID_UI_VALUES,
                "action_id",
                format!("unknown action_id: {action_id}"),
            ));
        }
    }
    validate_ui_values_for_document(document, &response.values)
}
