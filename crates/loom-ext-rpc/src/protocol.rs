//! Wire types and JSON-RPC 2.0 envelope validation for the out-of-process
//! extension host.
//!
//! The protocol is newline-delimited JSON over stdio. All payload types use
//! `snake_case` field names so non-Rust extensions can implement it directly.
//! Envelope parsing is deliberately strict: malformed JSON, unknown envelope
//! shapes, and non-object messages are protocol errors, not ignored lines.

use std::fmt;

use loom_core::{
    ContentBlock, ErrorKind, ErrorPhase, ExecutionMode, LoomError, ToolAnnotations, ToolExposure,
    ToolResult, ToolScope,
};
use loom_ext::{ExecutionScope, Generation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Version of the extension JSON-RPC protocol described by this crate.
pub const RPC_PROTOCOL_VERSION: u32 = 1;
/// Default cap for one newline-delimited JSON message.
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// JSON-RPC error code used when a child cancels a request.
pub const CANCELLED_ERROR_CODE: i64 = -32800;

pub mod error_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

/// Parameters of the host-to-extension `initialize` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub api_version: u32,
    pub extension_id: String,
    pub generation: u64,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub config: Value,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ExecutionScope>,
}

/// Result of the host-to-extension `initialize` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InitializeResult {
    pub tools: Vec<ToolDescriptor>,
    pub commands: Vec<CommandDescriptor>,
    /// Reserved for future hook adapters. A non-empty value is rejected by
    /// this host rather than silently ignored.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<Value>,
    pub events: Vec<String>,
    /// Protocol version accepted by the extension. Absent means the version
    /// sent in the initialize request is accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    /// Extension API version accepted by the extension. Absent means the
    /// version sent in the initialize request is accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_version: Option<u32>,
}

/// Tool metadata advertised by an extension during initialization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_parameters")]
    pub parameters: Value,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub concurrency_safe: bool,
    #[serde(default)]
    pub scope: ToolScope,
    #[serde(default)]
    pub exposure: ToolExposure,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

fn default_parameters() -> Value {
    json!({ "type": "object", "properties": {} })
}

fn default_true() -> bool {
    true
}

const MAX_NAMESPACE_LEN: usize = 64;

impl ToolDescriptor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("tool descriptor `name` must not be empty".to_string());
        }
        if !self.parameters.is_object() {
            return Err(format!(
                "tool `{}` `parameters` must be a JSON object schema",
                self.name
            ));
        }
        if self.timeout_ms == Some(0) {
            return Err(format!(
                "tool `{}` `timeout_ms` must be greater than zero",
                self.name
            ));
        }
        if let Some(namespace) = &self.namespace {
            if namespace.is_empty() {
                return Err(format!(
                    "tool `{}` `namespace` must not be empty",
                    self.name
                ));
            }
            if namespace.chars().count() > MAX_NAMESPACE_LEN {
                return Err(format!(
                    "tool `{}` `namespace` must be at most {MAX_NAMESPACE_LEN} characters",
                    self.name
                ));
            }
            if !namespace
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
            {
                return Err(format!(
                    "tool `{}` `namespace` must contain only ASCII letters, digits, '-', '_', ':', or '.'",
                    self.name
                ));
            }
        }
        if let Some(annotations) = &self.annotations
            && annotations.read_only_hint != self.read_only
        {
            return Err(format!(
                "tool `{}` has inconsistent read-only metadata: read_only={}, annotations.read_only_hint={}",
                self.name, self.read_only, annotations.read_only_hint
            ));
        }
        Ok(())
    }

    /// Returns declared annotations, deriving `read_only_hint` from `read_only`
    /// when `annotations` is omitted.
    pub(crate) fn effective_annotations(&self) -> ToolAnnotations {
        self.annotations.clone().unwrap_or_else(|| ToolAnnotations {
            read_only_hint: self.read_only,
            ..ToolAnnotations::default()
        })
    }
}

/// Command metadata advertised by an extension during initialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDescriptor {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

impl CommandDescriptor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("command descriptor `name` must not be empty".to_string());
        }
        Ok(())
    }
}

/// Parameters of the host-to-extension `tool/call` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallParams {
    pub call_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

/// Result of the host-to-extension `tool/call` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCallResult {
    /// Either a string or an array of core content blocks.
    pub content: Value,
    pub is_error: bool,
    pub error: Option<String>,
    pub structured_output: Option<Value>,
    /// Explicit cancellation marker accepted in addition to a JSON-RPC error.
    pub cancelled: Option<bool>,
}

impl ToolCallResult {
    pub(crate) fn convert(self, tool: &str) -> Result<ToolResult, String> {
        let ToolCallResult {
            content,
            is_error,
            error,
            structured_output,
            cancelled,
        } = self;
        let structured_output = structured_output.filter(|value| !value.is_null());
        if cancelled == Some(true) {
            let mut result = ToolResult::with_error(
                LoomError::cancel().with_phase(ErrorPhase::Tool),
                format!("extension tool `{tool}` cancelled"),
            );
            result.structured_output = structured_output;
            return Ok(result);
        }
        let mut blocks = parse_content_blocks(content)?;
        let is_error = is_error || error.is_some();
        let error = if let Some(message) = error {
            Some(LoomError::tool(message))
        } else if is_error {
            Some(LoomError::tool(blocks_summary(&blocks)))
        } else {
            None
        };
        if is_error && blocks.is_empty() {
            let message = error
                .as_ref()
                .map(|error| error.message.clone())
                .unwrap_or_else(|| "tool returned an error".to_string());
            blocks.push(ContentBlock::text(message));
        }
        Ok(ToolResult {
            content: blocks,
            is_error,
            error,
            structured_output,
        })
    }
}

fn parse_content_blocks(content: Value) -> Result<Vec<ContentBlock>, String> {
    match content {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![ContentBlock::text(text)]),
        Value::Array(_) => serde_json::from_value(content)
            .map_err(|error| format!("invalid content blocks: {error}")),
        other => Err(format!(
            "content must be a string or an array of content blocks, got {}",
            json_type_name(&other)
        )),
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn blocks_summary(blocks: &[ContentBlock]) -> String {
    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.is_empty() {
        "tool returned an error".to_string()
    } else {
        text
    }
}

/// Parameters of the host-to-extension `command/call` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCallParams {
    pub command: String,
    #[serde(default)]
    pub args: String,
    /// Correlates `$/cancel` notifications with this command call.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub call_id: String,
}

/// Result of the host-to-extension `command/call` request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandCallResult {
    pub output: Option<String>,
}

/// Parameters of the host-to-extension `$/cancel` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelParams {
    pub call_id: String,
}

/// Parameters of an extension-to-host `progress` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressParams {
    pub call_id: String,
    #[serde(default)]
    pub update: Value,
}

/// Parameters of the host-to-extension `event` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventNotificationParams {
    pub kind: String,
    pub event: Value,
}

/// JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcErrorObject {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            error_codes::METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
        )
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_REQUEST, message)
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_PARAMS, message)
    }

    pub fn to_loom_error(&self, method: &str) -> LoomError {
        if self.is_cancelled() {
            return LoomError::cancel().with_details(json!({
                "method": method,
                "code": self.code,
                "message": self.message,
            }));
        }
        let mut details = json!({
            "method": method,
            "code": self.code,
            "message": self.message,
        });
        if let Some(data) = &self.data {
            details["data"] = data.clone();
        }
        LoomError::new(
            ErrorKind::Upstream,
            format!(
                "extension `{method}` failed with JSON-RPC error {}: {}",
                self.code, self.message
            ),
        )
        .with_phase(ErrorPhase::Protocol)
        .with_details(details)
    }

    pub fn is_cancelled(&self) -> bool {
        if self.code == CANCELLED_ERROR_CODE
            || self.message.eq_ignore_ascii_case("cancelled")
            || self.message.eq_ignore_ascii_case("canceled")
        {
            return true;
        }
        match &self.data {
            Some(Value::Object(map)) => {
                map.get("cancelled").and_then(Value::as_bool) == Some(true)
                    || map.get("kind").and_then(Value::as_str) == Some("cancelled")
            }
            _ => false,
        }
    }
}

/// Request id normalized for host pending-request matching. Numeric strings
/// are treated as the same id as the equivalent JSON number.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RpcId {
    Number(u64),
    String(String),
}

impl RpcId {
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Number(number) => number.as_u64().map(RpcId::Number),
            Value::String(text) => match text.parse::<u64>() {
                Ok(number) => Some(RpcId::Number(number)),
                Err(_) => Some(RpcId::String(text.clone())),
            },
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            RpcId::Number(number) => Value::from(*number),
            RpcId::String(text) => Value::String(text.clone()),
        }
    }
}

impl fmt::Display for RpcId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcId::Number(number) => write!(formatter, "{number}"),
            RpcId::String(text) => write!(formatter, "{text:?}"),
        }
    }
}

/// Validated incoming JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    Response {
        id: RpcId,
        outcome: Result<Value, RpcErrorObject>,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

fn protocol_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Upstream, message).with_phase(ErrorPhase::Protocol)
}

/// Parses and validates one incoming JSON-RPC 2.0 message.
pub fn parse_incoming(value: Value) -> Result<IncomingMessage, LoomError> {
    let Value::Object(mut object) = value else {
        return Err(protocol_error(
            "invalid JSON-RPC envelope: message must be a JSON object",
        ));
    };
    match object.get("jsonrpc") {
        Some(Value::String(version)) if version == "2.0" => {}
        _ => {
            return Err(protocol_error(
                "invalid JSON-RPC envelope: `jsonrpc` must be \"2.0\"",
            ));
        }
    }
    if object.contains_key("method") {
        if object.contains_key("result") || object.contains_key("error") {
            return Err(protocol_error(
                "invalid JSON-RPC envelope: request cannot contain result or error",
            ));
        }
        let method = match object.remove("method") {
            Some(Value::String(method)) if !method.trim().is_empty() => method,
            _ => {
                return Err(protocol_error(
                    "invalid JSON-RPC envelope: `method` must be a non-empty string",
                ));
            }
        };
        let params = object.remove("params").unwrap_or(Value::Null);
        match object.remove("id") {
            Some(id) => {
                if !matches!(id, Value::String(_) | Value::Number(_)) {
                    return Err(protocol_error(
                        "invalid JSON-RPC envelope: request `id` must be a number or string",
                    ));
                }
                Ok(IncomingMessage::Request { id, method, params })
            }
            None => Ok(IncomingMessage::Notification { method, params }),
        }
    } else {
        let Some(id_value) = object.remove("id") else {
            return Err(protocol_error(
                "invalid JSON-RPC envelope: message needs `method` or `id`",
            ));
        };
        let Some(id) = RpcId::from_value(&id_value) else {
            return Err(protocol_error(
                "invalid JSON-RPC envelope: response `id` must be a non-negative integer or string",
            ));
        };
        let result = object.remove("result");
        let error = object.remove("error");
        match (result, error) {
            (Some(result), None) => Ok(IncomingMessage::Response {
                id,
                outcome: Ok(result),
            }),
            (None, Some(error)) => {
                let error: RpcErrorObject = serde_json::from_value(error).map_err(|error| {
                    protocol_error(format!("invalid JSON-RPC error object: {error}"))
                })?;
                Ok(IncomingMessage::Response {
                    id,
                    outcome: Err(error),
                })
            }
            _ => Err(protocol_error(
                "invalid JSON-RPC envelope: response must contain exactly one of `result` or `error`",
            )),
        }
    }
}

/// Builds a JSON-RPC request envelope.
pub fn request_envelope(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

/// Builds a JSON-RPC notification envelope.
pub fn notification_envelope(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

/// Builds a JSON-RPC success response envelope.
pub fn response_envelope(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// Builds a JSON-RPC error response envelope.
pub fn error_response_envelope(id: &Value, error: &RpcErrorObject) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error,
    })
}

impl InitializeParams {
    /// Convenience constructor used by hosts and tests.
    pub fn new(
        extension_id: impl Into<String>,
        generation: Generation,
        capabilities: Vec<String>,
        config: Value,
        workspace: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: RPC_PROTOCOL_VERSION,
            api_version: loom_ext::EXTENSION_API_VERSION,
            extension_id: extension_id.into(),
            generation: generation.get(),
            capabilities,
            config,
            workspace: workspace.into(),
            session_id: None,
            scope: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_descriptor_validates_read_only_annotation_consistency() {
        let base: ToolDescriptor = serde_json::from_value(json!({
            "name": "probe",
            "read_only": true
        }))
        .unwrap();
        assert!(base.validate().is_ok());
        assert!(base.effective_annotations().read_only_hint);

        let consistent: ToolDescriptor = serde_json::from_value(json!({
            "name": "probe",
            "read_only": true,
            "annotations": { "read_only_hint": true }
        }))
        .unwrap();
        assert!(consistent.validate().is_ok());

        let contradictory: ToolDescriptor = serde_json::from_value(json!({
            "name": "probe",
            "read_only": true,
            "annotations": { "read_only_hint": false }
        }))
        .unwrap();
        let err = contradictory.validate().unwrap_err();
        assert!(err.contains("inconsistent read-only metadata"), "{err}");

        let reverse: ToolDescriptor = serde_json::from_value(json!({
            "name": "probe",
            "read_only": false,
            "annotations": { "read_only_hint": true }
        }))
        .unwrap();
        let err = reverse.validate().unwrap_err();
        assert!(err.contains("inconsistent read-only metadata"), "{err}");
    }
}
