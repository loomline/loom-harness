//! ACP JSON-RPC 2.0 wire envelope and newline-delimited stdio codec.
//!
//! This module is self-contained: the ACP adapter owns its wire format and
//! does not reuse the internal loom app-server protocol envelopes.

use std::fmt;
use std::io;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::error::error_codes;

pub const JSONRPC_VERSION: &str = "2.0";

/// Default maximum line payload before the line terminator (4 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

fn jsonrpc_version() -> String {
    JSONRPC_VERSION.to_string()
}

/// JSON-RPC request identifier: integer, string, or null for an error reply
/// whose request id could not be recovered.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    String(String),
    Null,
}

impl RequestId {
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(value) => write!(f, "{value}"),
            Self::String(value) => write!(f, "{value}"),
            Self::Null => write!(f, "null"),
        }
    }
}

impl From<i64> for RequestId {
    fn from(value: i64) -> Self {
        Self::Number(value)
    }
}

impl From<String> for RequestId {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for RequestId {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    pub fn new(id: impl Into<RequestId>, method: impl Into<String>) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            id: id.into(),
            method: method.into(),
            params: None,
        }
    }

    pub fn with_params(mut self, params: Value) -> Self {
        self.params = Some(params);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Notification {
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            method: method.into(),
            params: None,
        }
    }

    pub fn with_params(mut self, params: Value) -> Self {
        self.params = Some(params);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::new(error_codes::PARSE_ERROR, message)
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_REQUEST, message)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            error_codes::METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_PARAMS, message)
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(error_codes::INTERNAL_ERROR, message)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    Success { id: RequestId, result: Value },
    Error { id: RequestId, error: RpcError },
}

impl Response {
    pub fn success(id: impl Into<RequestId>, result: Value) -> Self {
        Self::Success {
            id: id.into(),
            result,
        }
    }

    pub fn error(id: impl Into<RequestId>, error: RpcError) -> Self {
        Self::Error {
            id: id.into(),
            error,
        }
    }

    pub fn id(&self) -> &RequestId {
        match self {
            Self::Success { id, .. } | Self::Error { id, .. } => id,
        }
    }
}

impl Serialize for Response {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = Map::new();
        map.insert("jsonrpc".to_string(), Value::String(jsonrpc_version()));
        match self {
            Self::Success { id, result } => {
                map.insert(
                    "id".to_string(),
                    serde_json::to_value(id).map_err(serde::ser::Error::custom)?,
                );
                map.insert("result".to_string(), result.clone());
            }
            Self::Error { id, error } => {
                map.insert(
                    "id".to_string(),
                    serde_json::to_value(id).map_err(serde::ser::Error::custom)?,
                );
                map.insert(
                    "error".to_string(),
                    serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                );
            }
        }
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Response {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut map) = value else {
            return Err(de::Error::custom("expected object for Response"));
        };
        let id: RequestId = match map.remove("id") {
            Some(value) => serde_json::from_value(value).map_err(de::Error::custom)?,
            None => return Err(de::Error::missing_field("id")),
        };
        let result = map.remove("result");
        let error = map.remove("error");
        match (result, error) {
            (Some(result), None | Some(Value::Null)) => Ok(Self::Success { id, result }),
            (None, Some(error_value)) if !error_value.is_null() => {
                let error: RpcError =
                    serde_json::from_value(error_value).map_err(de::Error::custom)?;
                Ok(Self::Error { id, error })
            }
            (Some(_), Some(_)) => Err(de::Error::custom(
                "response must contain exactly one of result or error",
            )),
            (None, _) => Err(de::Error::custom("response must contain result or error")),
        }
    }
}

/// One parsed line of JSON-RPC traffic.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request(Request),
    Notification(Notification),
    Response(Response),
    /// Malformed input that should receive a JSON-RPC error reply. `id` is
    /// preserved whenever it could be recovered from the message.
    Invalid {
        id: Option<RequestId>,
        error: RpcError,
    },
}

fn extract_id(map: &Map<String, Value>) -> Result<Option<RequestId>, &'static str> {
    match map.get("id") {
        None => Ok(None),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(id) => Ok(Some(RequestId::Number(id))),
            None => Err("request id must be an integer"),
        },
        Some(Value::String(id)) => Ok(Some(RequestId::String(id.clone()))),
        Some(Value::Null) => Ok(Some(RequestId::Null)),
        Some(_) => Err("request id must be an integer or string"),
    }
}

/// Parses one ACP wire line into a request, notification, response, or error.
/// Batches are rejected because ACP uses single messages per line.
pub fn parse_incoming(line: &str) -> Incoming {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return Incoming::Invalid {
                id: None,
                error: RpcError::parse_error(format!("invalid JSON: {error}")),
            };
        }
    };
    let Value::Object(mut map) = value else {
        let message = if value.is_array() {
            "batch requests are not supported"
        } else {
            "expected a JSON object"
        };
        return Incoming::Invalid {
            id: None,
            error: RpcError::invalid_request(message),
        };
    };

    let id = match extract_id(&map) {
        Ok(id) => id,
        Err(message) => {
            return Incoming::Invalid {
                id: None,
                error: RpcError::invalid_request(message),
            };
        }
    };

    match map.get("jsonrpc") {
        Some(Value::String(version)) if version == JSONRPC_VERSION => {}
        _ => {
            return Incoming::Invalid {
                id,
                error: RpcError::invalid_request("jsonrpc must be \"2.0\""),
            };
        }
    }

    let method = match map.remove("method") {
        Some(Value::String(method)) => Some(method),
        Some(_) => {
            return Incoming::Invalid {
                id,
                error: RpcError::invalid_request("method must be a string"),
            };
        }
        None => None,
    };

    if let Some(method) = method {
        let params = match map.remove("params") {
            None | Some(Value::Null) => None,
            Some(value @ Value::Object(_)) | Some(value @ Value::Array(_)) => Some(value),
            Some(_) => {
                return Incoming::Invalid {
                    id,
                    error: RpcError::invalid_request("params must be an object or array"),
                };
            }
        };
        return match id {
            Some(id) => Incoming::Request(Request {
                jsonrpc: jsonrpc_version(),
                id,
                method,
                params,
            }),
            None => Incoming::Notification(Notification {
                jsonrpc: jsonrpc_version(),
                method,
                params,
            }),
        };
    }

    let is_response = map.contains_key("result") || map.contains_key("error");
    if !is_response {
        return Incoming::Invalid {
            id,
            error: RpcError::invalid_request("message must contain method or result/error"),
        };
    }
    let Some(id) = id else {
        return Incoming::Invalid {
            id: None,
            error: RpcError::invalid_request("response missing id"),
        };
    };
    let result = map.remove("result");
    let error = map.remove("error");
    match (result, error) {
        (Some(result), None | Some(Value::Null)) => {
            Incoming::Response(Response::Success { id, result })
        }
        (None, Some(error_value)) if !error_value.is_null() => {
            match serde_json::from_value::<RpcError>(error_value) {
                Ok(error) => Incoming::Response(Response::Error { id, error }),
                Err(error) => Incoming::Invalid {
                    id: Some(id),
                    error: RpcError::invalid_request(format!("invalid error object: {error}")),
                },
            }
        }
        (Some(_), Some(_)) => Incoming::Invalid {
            id: Some(id),
            error: RpcError::invalid_request(
                "response must contain exactly one of result or error",
            ),
        },
        (None, _) => Incoming::Invalid {
            id: Some(id),
            error: RpcError::invalid_request("response must contain result or error"),
        },
    }
}

/// Serializes `value` as a compact JSON line terminated by a single LF.
pub fn to_line<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Strips one trailing LF and then one optional CR.
pub fn strip_line_ending(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// True when a line contains only optional line ending and ASCII whitespace.
pub fn is_blank(line: &[u8]) -> bool {
    strip_line_ending(line)
        .iter()
        .all(|byte| byte.is_ascii_whitespace())
}

/// Validates frame bytes as UTF-8 and strips the line ending.
pub fn parse_frame_bytes(bytes: &[u8]) -> Result<&str, FrameError> {
    let content = strip_line_ending(bytes);
    std::str::from_utf8(content).map_err(|_| FrameError::InvalidUtf8)
}

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame exceeds maximum size of {limit} bytes")]
    TooLarge { limit: usize },
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    #[error("frame is not valid UTF-8")]
    InvalidUtf8,
}

fn finish_frame(
    line: &mut Vec<u8>,
    limit: usize,
    at_newline: bool,
) -> Result<Option<Vec<u8>>, FrameError> {
    if at_newline && line.last() == Some(&b'\r') {
        line.pop();
    }
    if line.len() > limit {
        return Err(FrameError::TooLarge { limit });
    }
    if is_blank(line) {
        return Ok(None);
    }
    Ok(Some(std::mem::take(line)))
}

/// Reads one LF-delimited frame from an async buffered reader, skipping blank
/// lines. The accumulator is bounded so an oversized line fails before the
/// whole line is buffered. Returns `Ok(None)` on clean EOF.
pub async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    use tokio::io::AsyncBufReadExt as _;

    let mut line = Vec::new();
    loop {
        let mut done = false;
        let consume;
        {
            let available = reader.fill_buf().await.map_err(FrameError::Io)?;
            if available.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                return finish_frame(&mut line, limit, false);
            }
            match available.iter().position(|&byte| byte == b'\n') {
                Some(position) => {
                    line.extend_from_slice(&available[..position]);
                    consume = position + 1;
                    done = true;
                }
                None => {
                    line.extend_from_slice(available);
                    consume = available.len();
                }
            }
        }
        reader.consume(consume);
        if done {
            match finish_frame(&mut line, limit, true)? {
                Some(frame) => return Ok(Some(frame)),
                None => line.clear(),
            }
            continue;
        }
        if line.len() > limit.saturating_add(1) {
            return Err(FrameError::TooLarge { limit });
        }
    }
}

/// Writes one JSON line followed by a single LF and flushes the writer.
pub async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &str,
) -> io::Result<()> {
    use tokio::io::AsyncWriteExt as _;

    writer.write_all(payload.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::BufReader;

    #[test]
    fn request_roundtrips_and_preserves_ids() {
        let number = Request::new(7, "session/prompt").with_params(json!({"sessionId": "s-1"}));
        let line = to_line(&number).unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        assert_eq!(
            parse_incoming(line.trim_end()),
            Incoming::Request(number.clone())
        );

        let string = Request::new("req-abc", "initialize");
        let line = to_line(&string).unwrap();
        assert_eq!(parse_incoming(line.trim_end()), Incoming::Request(string));
    }

    #[test]
    fn notification_and_response_roundtrip() {
        let notification =
            Notification::new("session/update").with_params(json!({"sessionId": "s"}));
        let line = to_line(&notification).unwrap();
        assert_eq!(
            parse_incoming(line.trim_end()),
            Incoming::Notification(notification)
        );

        let ok = Response::success(1, json!({"sessionId": "s-1"}));
        let line = to_line(&ok).unwrap();
        assert_eq!(parse_incoming(line.trim_end()), Incoming::Response(ok));

        let error = Response::error(
            "id-1",
            RpcError::new(error_codes::UNSUPPORTED, "nope").with_data(json!({"x": 1})),
        );
        let line = to_line(&error).unwrap();
        assert_eq!(parse_incoming(line.trim_end()), Incoming::Response(error));
    }

    #[test]
    fn response_requires_result_or_error() {
        let missing = r#"{"jsonrpc":"2.0","id":7}"#;
        assert!(serde_json::from_str::<Response>(missing).is_err());
        match parse_incoming(missing) {
            Incoming::Invalid {
                id: Some(RequestId::Number(7)),
                error,
            } => assert_eq!(error.code, error_codes::INVALID_REQUEST),
            other => panic!("unexpected: {other:?}"),
        }

        let null_error = r#"{"jsonrpc":"2.0","id":7,"error":null}"#;
        assert!(serde_json::from_str::<Response>(null_error).is_err());
        match parse_incoming(null_error) {
            Incoming::Invalid {
                id: Some(RequestId::Number(7)),
                error,
            } => assert_eq!(error.code, error_codes::INVALID_REQUEST),
            other => panic!("unexpected: {other:?}"),
        }

        let both =
            r#"{"jsonrpc":"2.0","id":7,"result":null,"error":{"code":-32603,"message":"x"}}"#;
        assert!(serde_json::from_str::<Response>(both).is_err());
        match parse_incoming(both) {
            Incoming::Invalid {
                id: Some(RequestId::Number(7)),
                error,
            } => assert_eq!(error.code, error_codes::INVALID_REQUEST),
            other => panic!("unexpected: {other:?}"),
        }

        let null_result = r#"{"jsonrpc":"2.0","id":7,"result":null}"#;
        assert_eq!(
            serde_json::from_str::<Response>(null_result).unwrap(),
            Response::success(7, Value::Null)
        );
        assert_eq!(
            parse_incoming(null_result),
            Incoming::Response(Response::success(7, Value::Null))
        );
    }

    #[test]
    fn malformed_inputs_return_jsonrpc_errors() {
        match parse_incoming("not json") {
            Incoming::Invalid { id: None, error } => {
                assert_eq!(error.code, error_codes::PARSE_ERROR);
            }
            other => panic!("unexpected: {other:?}"),
        }
        for batch in ["[]", r#"[{"jsonrpc":"2.0","id":1,"method":"initialize"}]"#] {
            match parse_incoming(batch) {
                Incoming::Invalid { id: None, error } => {
                    assert_eq!(error.code, error_codes::INVALID_REQUEST);
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        match parse_incoming(r#"{"jsonrpc":"1.0","id":5,"method":"initialize"}"#) {
            Incoming::Invalid {
                id: Some(RequestId::Number(5)),
                error,
            } => assert_eq!(error.code, error_codes::INVALID_REQUEST),
            other => panic!("unexpected: {other:?}"),
        }
        match parse_incoming(r#"{"jsonrpc":"2.0","id":"x","method":"m","params":3}"#) {
            Incoming::Invalid {
                id: Some(RequestId::String(id)),
                error,
            } => {
                assert_eq!(id, "x");
                assert_eq!(error.code, error_codes::INVALID_REQUEST);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse_incoming(r#"{"jsonrpc":"2.0","id":1.5,"method":"m"}"#) {
            Incoming::Invalid { id: None, error } => {
                assert_eq!(error.code, error_codes::INVALID_REQUEST);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse_incoming(r#"{"jsonrpc":"2.0","id":1}"#) {
            Incoming::Invalid {
                id: Some(RequestId::Number(1)),
                error,
            } => assert_eq!(error.code, error_codes::INVALID_REQUEST),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn newlines_in_strings_stay_on_one_line() {
        let request = Request::new(1, "m").with_params(json!({"text": "a\nb\u{2028}c"}));
        let line = to_line(&request).unwrap();
        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn byte_frame_helpers_strip_line_endings() {
        assert_eq!(strip_line_ending(b"abc\n"), b"abc");
        assert_eq!(strip_line_ending(b"abc\r\n"), b"abc");
        assert!(is_blank(b" \t\r\n"));
        assert!(!is_blank(b"{}"));
        assert_eq!(parse_frame_bytes(b"{\"a\":1}\r\n").unwrap(), "{\"a\":1}");
        assert!(matches!(
            parse_frame_bytes(&[0xff, 0xfe, b'\n']),
            Err(FrameError::InvalidUtf8)
        ));
    }

    #[tokio::test]
    async fn reads_frames_skips_blank_lines_and_enforces_limit() {
        let input = b"\n\r\n{\"a\":1}\r\n{\"b\":2}\n";
        let mut reader = BufReader::new(&input[..]);
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"a\":1}"
        );
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"b\":2}"
        );
        assert_eq!(read_frame(&mut reader, 64).await.unwrap(), None);

        let mut too_big = vec![b'x'; 6];
        too_big.push(b'\n');
        let mut reader = BufReader::new(&too_big[..]);
        assert!(matches!(
            read_frame(&mut reader, 5).await,
            Err(FrameError::TooLarge { limit: 5 })
        ));

        let mut out = Vec::new();
        write_frame(&mut out, "{\"a\":1}").await.unwrap();
        assert_eq!(out, b"{\"a\":1}\n");
    }
}
