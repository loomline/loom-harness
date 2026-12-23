//! JSON-RPC 2.0 helpers and the transport trait shared by stdio and HTTP.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

pub use crate::http::{HttpConfig, HttpTransport, OAuthConfig, OAuthToken, OAuthTokenStore};
pub use crate::oauth_store::{JsonFileOAuthTokenStore, MemoryOAuthTokenStore};
pub use crate::stdio::{StdioConfig, StdioTransport};

/// Default idle timeout for one MCP request, reset by progress notifications
/// and shared by stdio and HTTP transports.
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 120_000;

pub(crate) const PROTOCOL_VERSION: &str = "2025-06-18";

/// MCP revisions this client accepts from a server's `initialize` result.
pub(crate) const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Parse a JSON-RPC id that is either a non-negative integer or a canonical
/// decimal numeric string. Strings with leading zeros or signs are not
/// integer echoes and normalize to `None`.
pub(crate) fn normalize_rpc_id(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => {
            let bytes = text.as_bytes();
            if bytes.is_empty() || (bytes.len() > 1 && bytes[0] == b'0') {
                return None;
            }
            if !bytes.iter().all(u8::is_ascii_digit) {
                return None;
            }
            text.parse::<u64>().ok()
        }
        _ => None,
    }
}

/// Compare two JSON-RPC ids/tokens, treating a canonical numeric string as
/// equal to its integer value (`"7"` matches `7` but `"07"` does not).
pub(crate) fn ids_match(left: &Value, right: &Value) -> bool {
    match (normalize_rpc_id(left), normalize_rpc_id(right)) {
        (Some(left), Some(right)) => left == right,
        _ => left == right,
    }
}

/// Validate an `initialize` result's `protocolVersion` and return the
/// negotiated version. Missing, empty, or unsupported versions fail closed.
pub(crate) fn validate_initialize_protocol_version(result: &Value) -> Result<String, LoomError> {
    let Some(version) = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|version| !version.is_empty())
    else {
        return Err(LoomError::new(
            ErrorKind::Internal,
            "invalid initialize result: missing string protocolVersion",
        )
        .with_phase(ErrorPhase::Protocol));
    };
    if !SUPPORTED_PROTOCOL_VERSIONS.contains(&version) {
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!("unsupported protocol version `{version}`"),
        )
        .with_phase(ErrorPhase::Protocol));
    }
    Ok(version.to_string())
}

/// Initialize request parameters shared by the initial handshake and HTTP
/// transport reconnection.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": "loom-mcp",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

/// Callback invoked with the `params` object of each `notifications/progress`
/// message whose `progressToken` matches the outstanding request.
pub type ProgressSink = Arc<dyn Fn(Value) + Send + Sync>;

/// A server-initiated JSON-RPC notification (no `id`, has `method`).
#[derive(Debug, Clone, PartialEq)]
pub struct ServerNotification {
    pub method: String,
    pub params: Value,
}

#[async_trait]
pub trait Transport: Send + Sync {
    /// Send a JSON-RPC request and wait for the response matching its id.
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError>;

    /// Send a JSON-RPC request while forwarding matching
    /// `notifications/progress` messages to `sink`. The caller is expected to
    /// have placed `_meta.progressToken` in `params`; transports that cannot
    /// stream progress ignore the sink and delegate to [`Self::request`].
    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        _sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        self.request(method, params).await
    }

    /// Send a JSON-RPC notification (no id, no response expected).
    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError>;

    /// Update the transport-level request timeout. Transports that enforce
    /// timeouts only in the client wrapper ignore this.
    fn set_request_timeout(&self, _timeout: Duration) {}

    /// Best-effort graceful shutdown (reap child processes, terminate HTTP
    /// sessions). Transports without resources to release ignore this.
    async fn close(&self) {}

    /// True once the underlying transport has permanently closed (for example a
    /// stdio child exited or closed stdout).
    fn is_closed(&self) -> bool {
        false
    }

    /// Take the stream of server-initiated JSON-RPC notifications when the
    /// transport can deliver them; returns `None` (or `None` again once taken)
    /// otherwise.
    fn take_notifications(&self) -> Option<UnboundedReceiver<ServerNotification>> {
        None
    }

    /// Optional recent diagnostic excerpt (such as bounded subprocess stderr)
    /// useful for surfacing startup or crash context.
    fn recent_diagnostics(&self) -> Option<String> {
        None
    }
}

/// True when `value` is a server-initiated JSON-RPC request carrying both a
/// string `method` and a non-null `id`.
pub fn is_server_request(value: &Value) -> bool {
    value.get("method").and_then(Value::as_str).is_some()
        && value.get("id").is_some_and(|id| !id.is_null())
}

/// Build the JSON-RPC response for a server-initiated request. Returns `None`
/// when `value` is not a server-initiated request.
pub fn handle_server_request(value: &Value) -> Option<Value> {
    if !is_server_request(value) {
        return None;
    }
    let id = value.get("id")?.clone();
    let method = value.get("method").and_then(Value::as_str).unwrap_or("");
    let response = match method {
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": []}}),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"},
        }),
    };
    Some(response)
}

/// Recognize a server-initiated notification: no `id`, string `method`.
pub(crate) fn parse_server_notification(value: &Value) -> Option<ServerNotification> {
    if value.get("id").is_some() {
        return None;
    }
    let method = value.get("method").and_then(Value::as_str)?;
    let params = value.get("params").cloned().unwrap_or(Value::Null);
    Some(ServerNotification {
        method: method.to_string(),
        params,
    })
}

pub fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

pub fn rpc_notification(method: &str, params: Option<Value>) -> Value {
    let mut obj = Map::new();
    obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    obj.insert("method".to_string(), Value::String(method.to_string()));
    if let Some(params) = params {
        obj.insert("params".to_string(), params);
    }
    Value::Object(obj)
}

/// The `_meta.progressToken` value a request carries, if any.
pub(crate) fn progress_token(params: &Value) -> Option<Value> {
    params
        .get("_meta")
        .and_then(|meta| meta.get("progressToken"))
        .filter(|token| !token.is_null())
        .cloned()
}

/// If `value` is a progress notification for `expected`, hand its params to
/// `sink` and return true. Notifications for other requests are dropped.
pub(crate) fn dispatch_progress(
    value: &Value,
    expected: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> bool {
    if value.get("method").and_then(Value::as_str) != Some("notifications/progress") {
        return false;
    }
    let Some(params) = value.get("params") else {
        return false;
    };
    let matches = expected.is_some_and(|expected| {
        params
            .get("progressToken")
            .is_some_and(|token| ids_match(token, expected))
    });
    if !matches {
        return false;
    }
    if let Some(sink) = sink {
        sink(params.clone());
    }
    true
}

/// True when the value is a JSON-RPC error response with a null id, the only
/// reply JSON-RPC permits when the request id could not be determined (for
/// example a server parse error).
pub(crate) fn is_null_id_error(value: &Value) -> bool {
    value.get("method").is_none()
        && value.get("id").is_some_and(Value::is_null)
        && value.get("error").is_some_and(|error| !error.is_null())
}

/// True when the JSON value is a JSON-RPC response carrying the given id.
/// Requests from the server also carry an `id`, so a `method` field means the
/// message is not a response even on an id collision. A null-id error reply is
/// accepted because it cannot carry the request id.
pub(crate) fn response_matches(value: &Value, id: u64) -> bool {
    if value.get("method").is_some() {
        return false;
    }
    if is_null_id_error(value) {
        return true;
    }
    value
        .get("id")
        .and_then(normalize_rpc_id)
        .is_some_and(|response_id| response_id == id)
}

/// Parse a JSON-RPC response for `expected_id` into its result value.
///
/// JSON-RPC errors become non-retryable [`ErrorKind::ToolError`] errors
/// rendered as `mcp error {code}: {message}` with the code and data kept in
/// structured fields.
pub fn parse_response(expected_id: u64, value: Value) -> Result<Value, LoomError> {
    let Some(obj) = value.as_object() else {
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!(
                "invalid JSON-RPC response: expected an object, got {}",
                truncate(&value.to_string(), 200)
            ),
        )
        .with_phase(ErrorPhase::Protocol));
    };

    // A JSON-RPC response must not carry a server request's `method` field,
    // must declare `jsonrpc: "2.0"`, and must echo the request id. The only
    // ambiguous id JSON-RPC allows is a null id on an error response.
    if obj.contains_key("method") {
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!(
                "invalid JSON-RPC response: message carries a method ({})",
                truncate(&value.to_string(), 200)
            ),
        )
        .with_phase(ErrorPhase::Protocol));
    }
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!(
                "invalid JSON-RPC response: expected jsonrpc version 2.0 ({})",
                truncate(&value.to_string(), 200)
            ),
        )
        .with_phase(ErrorPhase::Protocol));
    }
    let response_id = obj.get("id");
    if let Some(response_id) = response_id
        && response_id.is_null()
        && obj.get("error").is_some_and(|error| !error.is_null())
    {
        // Null-id error responses are valid JSON-RPC parse-error replies.
    } else if response_id.and_then(normalize_rpc_id) != Some(expected_id) {
        let detail = match response_id {
            Some(response_id) => format!("id mismatch: expected {expected_id}, got {response_id}"),
            None => format!("missing id (expected {expected_id})"),
        };
        return Err(
            LoomError::new(ErrorKind::Internal, format!("mcp response {detail}"))
                .with_phase(ErrorPhase::Protocol),
        );
    }

    if let Some(error) = obj.get("error").filter(|err| !err.is_null()) {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        let mut details = json!({ "code": code });
        let mut rendered = format!("mcp error {code}: {message}");
        if let Some(data) = error.get("data").filter(|data| !data.is_null()) {
            let data = serde_json::to_string(data).unwrap_or_else(|_| data.to_string());
            rendered.push_str(&format!(" (data: {})", truncate(&data, 200)));
            details["data"] = error["data"].clone();
        }
        return Err(LoomError::new(ErrorKind::ToolError, rendered)
            .with_retryable(false)
            .with_provider_code(code.to_string())
            .with_phase(ErrorPhase::Protocol)
            .with_details(details));
    }

    match obj.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err(LoomError::new(
            ErrorKind::Internal,
            format!(
                "invalid JSON-RPC response: missing result ({})",
                truncate(&value.to_string(), 200)
            ),
        )
        .with_phase(ErrorPhase::Protocol)),
    }
}

/// Bound error bodies so a huge HTML error page does not flood the transcript.
pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...");
    out
}
