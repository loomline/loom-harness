//! Sandboxed `ui://` resource declarations, CSP policy, JSON-RPC message
//! envelopes, URI parsing, and validation.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::descriptors::MAX_UI_DESCRIPTOR_BYTES;
use crate::document::{MAX_UI_ID_BYTES, MAX_UI_TEXT_BYTES};
use crate::error::UiContractError;
use crate::validate::{
    check_collection_bytes, check_extension_id, check_required_text, check_structured_content,
    check_text,
};

/// Maximum number of declared resources in one snapshot.
pub const MAX_UI_RESOURCES: usize = 64;
/// Maximum number of allowlist entries in one CSP directive.
pub const MAX_UI_CSP_ENTRIES: usize = 16;
/// Maximum byte length of one CSP origin.
pub const MAX_UI_CSP_ORIGIN_BYTES: usize = 256;
/// Maximum serialized byte length of one resource message.
pub const MAX_UI_RESOURCE_MESSAGE_BYTES: usize = 16 * 1024;
/// Maximum number of permissions requested by a single resource declaration.
pub const MAX_UI_RESOURCE_PERMISSIONS: usize = 16;

/// Structured reason for malformed resource declarations or messages.
pub const REASON_INVALID_UI_RESOURCE: &str = "invalid_ui_resource";

/// Declared Content-Security-Policy allowlist for a rich resource. Only
/// allowlisted `https://` origins are accepted; inline, eval, data, and
/// wildcard sources are rejected by validation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiCspPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_src: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connect_src: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_src: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub img_src: Vec<String>,
}

/// Declarative permission requested by a rich UI resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiResourcePermission {
    ReadSession,
    WriteSession,
    ClipboardRead,
    ClipboardWrite,
    Network,
}

/// One optional `ui://` resource declaration with plain-text fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiResourceDeclaration {
    pub uri: String,
    pub extension: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub fallback_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<JsonValue>,
    #[serde(default)]
    pub csp: UiCspPolicy,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<UiResourcePermission>,
}

/// Error object carried by a resource JSON-RPC response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiResourceError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
}

/// Bounded JSON-RPC 2.0 envelope exchanged with a rich UI resource
/// (`postMessage`). Either a request/notification (`method`) or a response
/// (`result`/`error`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiResourceMessage {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<UiResourceError>,
}

impl UiResourceMessage {
    pub fn request(id: i64, method: impl Into<String>, params: Option<JsonValue>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(JsonValue::from(id)),
            method: Some(method.into()),
            params,
            result: None,
            error: None,
        }
    }

    pub fn notification(method: impl Into<String>, params: Option<JsonValue>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: Some(method.into()),
            params,
            result: None,
            error: None,
        }
    }

    pub fn result(id: JsonValue, result: JsonValue) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: JsonValue, error: UiResourceError) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(error),
        }
    }
}

/// Parses a `ui://<extension>/<path>` URI into `(extension, path)`.
///
/// Rejects URIs missing the `ui://` scheme, exceeding [`MAX_UI_TEXT_BYTES`],
/// containing whitespace or control characters, carrying an invalid extension
/// authority, or missing a non-empty path after `/`.
pub fn parse_ui_resource_uri(uri: &str) -> Result<(&str, &str), UiContractError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    let Some(rest) = uri.strip_prefix("ui://") else {
        return Err(UiContractError::invalid(
            reason,
            "uri",
            "resource uri must start with ui://",
        ));
    };
    if uri.len() > MAX_UI_TEXT_BYTES || uri.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(UiContractError::invalid(
            reason,
            "uri",
            "resource uri is malformed",
        ));
    }
    let Some((authority, path)) = rest.split_once('/') else {
        return Err(UiContractError::invalid(
            reason,
            "uri",
            "resource uri must include a path after ui://<extension>/",
        ));
    };
    check_extension_id(authority, "uri", reason)?;
    if path.is_empty() {
        return Err(UiContractError::invalid(
            reason,
            "uri",
            "resource uri must include a path after ui://<extension>/",
        ));
    }
    Ok((authority, path))
}

fn is_valid_csp_authority(rest: &str) -> bool {
    if rest.is_empty() {
        return false;
    }
    let is_bracketed_ipv6 = rest.starts_with('[');
    let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
        let Some((ipv6, suffix)) = after_open.split_once(']') else {
            return false;
        };
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        if suffix.is_empty() {
            (ipv6, None)
        } else if let Some(port) = suffix.strip_prefix(':') {
            (ipv6, Some(port))
        } else {
            return false;
        }
    } else {
        if rest.contains('[') || rest.contains(']') {
            return false;
        }
        match rest.rsplit_once(':') {
            Some((h, port)) => (h, Some(port)),
            None => (rest, None),
        }
    };
    if let Some(port) = port_str
        && (port.is_empty()
            || port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err())
    {
        return false;
    }
    if is_bracketed_ipv6 {
        return true;
    }
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return false;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
    }
    true
}

fn check_csp_origins(entries: &[String], path: &str) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    if entries.len() > MAX_UI_CSP_ENTRIES {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("CSP directive exceeds {MAX_UI_CSP_ENTRIES} entries"),
        ));
    }
    for (index, origin) in entries.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        check_text(origin, &item_path, MAX_UI_CSP_ORIGIN_BYTES, reason)?;
        let Some(rest) = origin.strip_prefix("https://") else {
            return Err(UiContractError::invalid(
                reason,
                &item_path,
                "CSP origins must use https://",
            ));
        };
        if !is_valid_csp_authority(rest) {
            return Err(UiContractError::invalid(
                reason,
                &item_path,
                "CSP origins must be exact https://<host>[:<port>] origins",
            ));
        }
    }
    Ok(())
}

/// Validates one rich resource declaration: URI scheme and extension match,
/// fallback text, structured content bounds, CSP allowlist restrictions, and
/// permission list bounds.
pub fn validate_ui_resource_declaration(
    declaration: &UiResourceDeclaration,
) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    check_extension_id(&declaration.extension, "extension", reason)?;
    let (authority, _path) = parse_ui_resource_uri(&declaration.uri)?;
    if authority != declaration.extension {
        return Err(UiContractError::invalid(
            reason,
            "uri",
            "resource uri authority must match the declaring extension",
        ));
    }
    check_required_text(&declaration.fallback_text, "fallback_text", reason)?;
    if let Some(title) = &declaration.title {
        check_text(title, "title", MAX_UI_TEXT_BYTES, reason)?;
    }
    if let Some(content) = &declaration.structured_content {
        check_structured_content(content, "structured_content", reason)?;
    }
    check_csp_origins(&declaration.csp.script_src, "csp.script_src")?;
    check_csp_origins(&declaration.csp.connect_src, "csp.connect_src")?;
    check_csp_origins(&declaration.csp.style_src, "csp.style_src")?;
    check_csp_origins(&declaration.csp.img_src, "csp.img_src")?;
    if declaration.permissions.len() > MAX_UI_RESOURCE_PERMISSIONS {
        return Err(UiContractError::invalid(
            reason,
            "permissions",
            format!("permission list exceeds {MAX_UI_RESOURCE_PERMISSIONS} entries"),
        ));
    }
    check_collection_bytes(declaration, "ui_resource", MAX_UI_DESCRIPTOR_BYTES, reason)
}

/// Validates a list of resource declarations (count, each declaration, unique
/// URIs, total bytes).
pub fn validate_ui_resources(resources: &[UiResourceDeclaration]) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    if resources.len() > MAX_UI_RESOURCES {
        return Err(UiContractError::invalid(
            reason,
            "ui_resources",
            format!("resource count exceeds {MAX_UI_RESOURCES}"),
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, resource) in resources.iter().enumerate() {
        validate_ui_resource_declaration(resource)
            .map_err(|error| error.with_prefixed_path(format!("ui_resources[{index}]")))?;
        if !seen.insert(resource.uri.as_str()) {
            return Err(UiContractError::invalid(
                reason,
                format!("ui_resources[{index}]"),
                format!("duplicate resource uri: {}", resource.uri),
            ));
        }
    }
    check_collection_bytes(resources, "ui_resources", MAX_UI_DESCRIPTOR_BYTES, reason)
}

/// Validates one bounded resource JSON-RPC message: JSON-RPC 2.0 version,
/// request/response shape, allowlisted methods, id shape, and total size.
///
/// Without an owning extension id, all `ext/*` methods are rejected.
pub fn validate_ui_resource_message(message: &UiResourceMessage) -> Result<(), UiContractError> {
    validate_ui_resource_message_inner(None, message)
}

/// Validates one bounded resource JSON-RPC message on behalf of
/// `owner_extension`: in addition to `ui/initialize`, `tools/call`, and
/// `ui/notifications/*`, permits `ext/<owner_extension>/*` and strictly
/// rejects cross-extension `ext/<other>/*` calls.
pub fn validate_ui_resource_message_for_extension(
    owner_extension: &str,
    message: &UiResourceMessage,
) -> Result<(), UiContractError> {
    check_extension_id(owner_extension, "extension", REASON_INVALID_UI_RESOURCE)?;
    validate_ui_resource_message_inner(Some(owner_extension), message)
}

fn is_allowed_ext_method(owner_extension: &str, method: &str) -> bool {
    let Some(rest) = method.strip_prefix("ext/") else {
        return false;
    };
    let Some((target_ext, submethod)) = rest.split_once('/') else {
        return false;
    };
    target_ext == owner_extension
        && !submethod.is_empty()
        && !submethod.starts_with('/')
        && !submethod.contains("//")
        && !submethod
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

fn validate_ui_resource_message_inner(
    owner_extension: Option<&str>,
    message: &UiResourceMessage,
) -> Result<(), UiContractError> {
    let reason = REASON_INVALID_UI_RESOURCE;
    if message.jsonrpc != "2.0" {
        return Err(UiContractError::invalid(
            reason,
            "jsonrpc",
            "resource message jsonrpc must be \"2.0\"",
        ));
    }
    let has_method = message.method.is_some();
    let has_response = message.result.is_some() || message.error.is_some();
    if has_method && has_response {
        return Err(UiContractError::invalid(
            reason,
            "message",
            "resource message cannot carry both method and result/error",
        ));
    }
    if !has_method && !has_response {
        return Err(UiContractError::invalid(
            reason,
            "message",
            "resource message must carry method or result/error",
        ));
    }
    if let Some(id) = &message.id {
        match id {
            JsonValue::String(value) => {
                check_text(value, "id", MAX_UI_ID_BYTES, reason)?;
            }
            JsonValue::Number(_) | JsonValue::Null => {}
            _ => {
                return Err(UiContractError::invalid(
                    reason,
                    "id",
                    "resource message id must be a string, number, or null",
                ));
            }
        }
    }
    if let Some(method) = &message.method {
        let allowed_ext = owner_extension.is_some_and(|owner| is_allowed_ext_method(owner, method));
        let allowed = method == "ui/initialize"
            || method == "tools/call"
            || method.starts_with("ui/notifications/")
            || allowed_ext;
        if !allowed {
            return Err(UiContractError::invalid(
                reason,
                "method",
                format!("resource message method is not allowed: {method}"),
            ));
        }
        if method.starts_with("ui/notifications/") && message.id.is_some() {
            return Err(UiContractError::invalid(
                reason,
                "id",
                "resource notifications must not carry an id",
            ));
        }
    }
    if has_response {
        if message.result.is_some() && message.error.is_some() {
            return Err(UiContractError::invalid(
                reason,
                "message",
                "resource response cannot carry both result and error",
            ));
        }
        if message.id.is_none() {
            return Err(UiContractError::invalid(
                reason,
                "id",
                "resource response must carry an id",
            ));
        }
        if let Some(error) = &message.error {
            check_text(&error.message, "error.message", MAX_UI_TEXT_BYTES, reason)?;
            if let Some(data) = &error.data {
                check_structured_content(data, "error.data", reason)?;
            }
        }
    }
    if let Some(params) = &message.params {
        check_structured_content(params, "params", reason)?;
    }
    if let Some(result) = &message.result {
        check_structured_content(result, "result", reason)?;
    }
    let serialized = serde_json::to_vec(message).map_err(|error| {
        UiContractError::invalid(
            reason,
            "message",
            format!("resource message is not serializable: {error}"),
        )
    })?;
    if serialized.len() > MAX_UI_RESOURCE_MESSAGE_BYTES {
        return Err(UiContractError::invalid(
            reason,
            "message",
            format!("resource message exceeds {MAX_UI_RESOURCE_MESSAGE_BYTES} bytes"),
        ));
    }
    Ok(())
}
