//! MCP wire types shared by the client and the core tool adapter.

use base64::Engine as _;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{ContentBlock, LoomError, MediaKind, MediaSource};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn default_input_schema() -> Value {
    Value::Object(serde_json::Map::new())
}

fn default_server_name() -> String {
    "unknown".to_string()
}

fn protocol_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Internal, message).with_phase(ErrorPhase::Protocol)
}

/// Advisory tool annotations reported by an MCP server in `tools/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for the tool arguments; servers may omit it, so an empty
    /// object schema is the tolerant default.
    #[serde(default = "default_input_schema", rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpResource {
    pub uri: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerInfo {
    #[serde(default = "default_server_name")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl Default for McpServerInfo {
    fn default() -> Self {
        Self {
            name: default_server_name(),
            version: None,
        }
    }
}

impl McpServerInfo {
    /// Extract `serverInfo` from an `initialize` result. Missing or malformed
    /// fields fall back to defaults so a minimal server does not break handshake.
    pub(crate) fn from_initialize_result(result: &Value) -> Self {
        result
            .get("serverInfo")
            .and_then(|info| serde_json::from_value(info.clone()).ok())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCallResult {
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

/// Map an MCP `tools/call` result onto loom content blocks.
///
/// Text, image, and audio blocks map natively (media becomes a base64
/// [`ContentBlock::Media`]); embedded resources and resource links are
/// unwrapped into text or media, and other content types are preserved as
/// compact JSON text. When `content` is absent or empty and the server returns
/// non-null `structuredContent`, it is serialized as a pretty-printed JSON
/// text block so structured-only results remain visible to the model.
pub(crate) fn parse_call_result(result: Value) -> Result<McpCallResult, LoomError> {
    let obj = result
        .as_object()
        .ok_or_else(|| protocol_error("invalid tools/call result: expected an object"))?;

    let is_error = match obj.get("isError") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(other) => {
            return Err(protocol_error(format!(
                "invalid tools/call result: isError must be a boolean, got {other}"
            )));
        }
    };

    let mut content = match obj.get("content") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(map_content_item)
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => {
            return Err(protocol_error(format!(
                "invalid tools/call result: content must be an array, got {other}"
            )));
        }
    };

    let structured_content = obj
        .get("structuredContent")
        .filter(|value| !value.is_null())
        .cloned();

    if content.is_empty()
        && let Some(structured) = &structured_content
    {
        content.push(ContentBlock::text(pretty(structured)));
    }

    Ok(McpCallResult {
        content,
        is_error,
        structured_content,
    })
}

fn media_block(kind: MediaKind, item: &Value, label: &str) -> Result<ContentBlock, LoomError> {
    let data = item.get("data").and_then(Value::as_str).ok_or_else(|| {
        protocol_error(format!(
            "invalid tools/call result: {label} content missing string data: {item}"
        ))
    })?;
    let media_type = item
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            protocol_error(format!(
                "invalid tools/call result: {label} content missing string mimeType: {item}"
            ))
        })?;
    Ok(ContentBlock::media(
        kind,
        media_type,
        MediaSource::Base64 {
            data: data.to_string(),
        },
    ))
}

fn map_content_item(item: &Value) -> Result<ContentBlock, LoomError> {
    let Some(obj) = item.as_object() else {
        return Ok(ContentBlock::text(compact(item)));
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("text") => {
            let text = obj.get("text").and_then(Value::as_str).ok_or_else(|| {
                protocol_error(format!(
                    "invalid tools/call result: text content missing string text: {item}"
                ))
            })?;
            Ok(ContentBlock::text(text))
        }
        Some("image") => media_block(MediaKind::Image, item, "image"),
        Some("audio") => media_block(MediaKind::Audio, item, "audio"),
        Some("resource_link") => {
            let uri = obj.get("uri").and_then(Value::as_str).unwrap_or("");
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(uri);
            Ok(ContentBlock::text(format!("{name}: {uri}")))
        }
        Some("resource") => map_embedded_resource(item),
        _ => Ok(ContentBlock::text(compact(item))),
    }
}

fn map_embedded_resource(item: &Value) -> Result<ContentBlock, LoomError> {
    let Some(resource) = item.get("resource").and_then(Value::as_object) else {
        return Ok(ContentBlock::text(compact(item)));
    };
    if let Some(text) = resource.get("text").and_then(Value::as_str) {
        return Ok(ContentBlock::text(text));
    }
    let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
    let mime_type = resource.get("mimeType").and_then(Value::as_str);
    if let Some(data) = resource.get("blob").and_then(Value::as_str) {
        if let Some(mime_type) = mime_type
            && is_text_mime_type(mime_type)
        {
            return Ok(ContentBlock::text(decode_text_blob(
                data,
                "tools/call result",
            )?));
        }
        let media_type = mime_type.unwrap_or("application/octet-stream");
        return Ok(ContentBlock::media(
            mime_kind(media_type),
            media_type,
            MediaSource::Base64 {
                data: data.to_string(),
            },
        ));
    }
    let mime_label = mime_type.unwrap_or("unknown type");
    Ok(ContentBlock::text(format!(
        "[binary resource {uri} ({mime_label}) omitted]"
    )))
}

/// Map an MCP `resources/read` result onto loom content blocks.
///
/// Each `contents` entry carries either `text` or a base64 `blob` with an
/// optional `mimeType`; text-like blobs (`text/*`, JSON, `+json`, `+xml`) are
/// decoded into text, other blobs become [`ContentBlock::Media`] with the kind
/// selected from the MIME type prefix (`image/`, `audio/`, `video/`, otherwise
/// file), defaulting to `application/octet-stream` when `mimeType` is absent.
/// An entry with both `text` and `blob` is rejected rather than silently
/// choosing one, as is an entry with neither.
pub fn parse_resource_read_result(result: Value) -> Result<Vec<ContentBlock>, LoomError> {
    let obj = result
        .as_object()
        .ok_or_else(|| protocol_error("invalid resources/read result: expected an object"))?;

    let contents = match obj.get("contents") {
        None | Some(Value::Null) => {
            return Err(protocol_error(
                "invalid resources/read result: missing contents array",
            ));
        }
        Some(Value::Array(items)) => items,
        Some(other) => {
            return Err(protocol_error(format!(
                "invalid resources/read result: contents must be an array, got {other}"
            )));
        }
    };

    contents
        .iter()
        .map(map_resource_content)
        .collect::<Result<Vec<_>, _>>()
}

/// MIME types whose base64 blob payload is actually text and must reach the
/// model as a text block; wrapping them in `MediaKind::File` makes providers
/// reject them as unsupported media.
fn is_text_mime_type(mime_type: &str) -> bool {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.starts_with("text/")
        || base == "application/json"
        || base.ends_with("+json")
        || base.ends_with("+xml")
}

fn decode_text_blob(data: &str, label: &str) -> Result<String, LoomError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|err| {
            protocol_error(format!(
                "invalid {label}: text blob is not valid base64: {err}"
            ))
        })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn mime_kind(mime_type: &str) -> MediaKind {
    match mime_type
        .split_once('/')
        .map(|(prefix, _)| prefix.to_ascii_lowercase())
        .as_deref()
    {
        Some("image") => MediaKind::Image,
        Some("audio") => MediaKind::Audio,
        Some("video") => MediaKind::Video,
        _ => MediaKind::File,
    }
}

fn map_resource_content(entry: &Value) -> Result<ContentBlock, LoomError> {
    let Some(obj) = entry.as_object() else {
        return Err(protocol_error(format!(
            "invalid resources/read result: content entry must be an object: {entry}"
        )));
    };
    let text = obj.get("text").filter(|value| !value.is_null());
    let blob = obj.get("blob").filter(|value| !value.is_null());
    match (text, blob) {
        (Some(_), Some(_)) => Err(protocol_error(
            "invalid resources/read result: resource content has both text and blob",
        )),
        (Some(text), None) => {
            let text = text.as_str().ok_or_else(|| {
                protocol_error(format!(
                    "invalid resources/read result: text content must be a string: {entry}"
                ))
            })?;
            Ok(ContentBlock::text(text))
        }
        (None, Some(blob)) => {
            let data = blob.as_str().ok_or_else(|| {
                protocol_error(format!(
                    "invalid resources/read result: blob content must be a string: {entry}"
                ))
            })?;
            let mime_type = match obj.get("mimeType") {
                None | Some(Value::Null) => "application/octet-stream",
                Some(Value::String(mime_type)) => mime_type.as_str(),
                Some(other) => {
                    return Err(protocol_error(format!(
                        "invalid resources/read result: blob content mimeType must be a string, got {other}: {entry}"
                    )));
                }
            };
            if is_text_mime_type(mime_type) {
                return Ok(ContentBlock::text(decode_text_blob(
                    data,
                    "resources/read result",
                )?));
            }
            Ok(ContentBlock::media(
                mime_kind(mime_type),
                mime_type,
                MediaSource::Base64 {
                    data: data.to_string(),
                },
            ))
        }
        (None, None) => Err(protocol_error(
            "invalid resources/read result: resource content missing text or blob",
        )),
    }
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}
