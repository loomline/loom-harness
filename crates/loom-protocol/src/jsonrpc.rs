use std::fmt;

use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use loom_core::LoomError;

use crate::error_codes;

pub const JSONRPC_VERSION: &str = "2.0";

fn jsonrpc_version() -> String {
    JSONRPC_VERSION.to_string()
}

/// JSON-RPC request identifier: a number, a string, or `Null` for error
/// responses to requests whose id could not be recovered.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    String(String),
    Null,
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestId::Number(n) => write!(f, "{n}"),
            RequestId::String(s) => write!(f, "{s}"),
            RequestId::Null => write!(f, "null"),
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

/// JSON-RPC error object. `data` carries the structured core [`LoomError`]
/// classification so clients can branch without parsing messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<LoomError>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_error_info(code: i64, info: LoomError) -> Self {
        Self {
            code,
            message: info.message.clone(),
            data: Some(info),
        }
    }

    pub fn with_data(mut self, info: LoomError) -> Self {
        self.data = Some(info);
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

    pub fn not_initialized() -> Self {
        Self::new(
            error_codes::NOT_INITIALIZED,
            "server not initialized: send initialize first",
        )
    }

    pub fn session_not_found(session_id: &str) -> Self {
        Self::new(
            error_codes::SESSION_NOT_FOUND,
            format!("session not found: {session_id}"),
        )
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_STATE, message)
    }

    pub fn cancelled() -> Self {
        Self::new(error_codes::CANCELLED, "cancelled")
    }

    pub fn timed_out() -> Self {
        Self::new(error_codes::TIMED_OUT, "timed out")
    }

    pub fn unsupported_media(message: impl Into<String>) -> Self {
        Self::new(error_codes::UNSUPPORTED_MEDIA, message)
    }

    pub fn attachment_error(message: impl Into<String>) -> Self {
        Self::new(error_codes::ATTACHMENT_ERROR, message)
    }

    pub fn storage_error(message: impl Into<String>) -> Self {
        Self::new(error_codes::STORAGE_ERROR, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(error_codes::CONFLICT, message)
    }
}

/// JSON-RPC response: exactly one of `result` or `error`, discriminated by
/// which key is present on deserialization.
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
            Response::Success { id, .. } | Response::Error { id, .. } => id,
        }
    }
}

impl Serialize for Response {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = Map::new();
        map.insert("jsonrpc".into(), JSONRPC_VERSION.into());
        match self {
            Response::Success { id, result } => {
                map.insert(
                    "id".into(),
                    serde_json::to_value(id).map_err(serde::ser::Error::custom)?,
                );
                map.insert("result".into(), result.clone());
            }
            Response::Error { id, error } => {
                map.insert(
                    "id".into(),
                    serde_json::to_value(id).map_err(serde::ser::Error::custom)?,
                );
                map.insert(
                    "error".into(),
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
        parse_response_fields(id, &mut map).map_err(de::Error::custom)
    }
}

/// Builds a response from an object's remaining fields. JSON-RPC responses
/// carry exactly one of a non-null `error` object or a `result` field (which
/// may itself be null); responses missing both are rejected instead of being
/// accepted as a success-with-null result.
fn parse_response_fields(id: RequestId, map: &mut Map<String, Value>) -> Result<Response, String> {
    let has_result = map.contains_key("result");
    let error_value = map.remove("error");
    let has_error = error_value.is_some();
    if has_error && has_result {
        return Err("response must carry either result or error, not both".to_string());
    }
    if let Some(error_value) = error_value {
        if error_value.is_null() {
            return Err("response error must be an object".to_string());
        }
        let error: RpcError =
            serde_json::from_value(error_value).map_err(|error| error.to_string())?;
        return Ok(Response::Error { id, error });
    }
    if has_result {
        let result = map.remove("result").unwrap_or(Value::Null);
        return Ok(Response::Success { id, result });
    }
    Err("response must carry result or error".to_string())
}

/// A single parsed wire line.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request(Request),
    Notification(Notification),
    Response(Response),
    /// Malformed input that still deserves a JSON-RPC error reply. `id` is
    /// `None` when it could not be recovered (the reply then uses a null id).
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
        // A null id appears on error replies to unparseable requests; keeping
        // it as `Some(Null)` lets those responses round-trip.
        Some(Value::Null) => Ok(Some(RequestId::Null)),
        Some(_) => Err("request id must be an integer or string"),
    }
}

/// Parses one line of JSON-RPC traffic into a request, notification, response,
/// or error. JSON arrays (batches) are rejected because the protocol has no
/// batch semantics.
pub fn parse_incoming(line: &str) -> Incoming {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(e) => {
            return Incoming::Invalid {
                id: None,
                error: RpcError::parse_error(format!("invalid JSON: {e}")),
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

    let has_result = map.contains_key("result");
    let has_error = map.contains_key("error");
    if !has_result && !has_error {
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
    if has_result && has_error {
        return Incoming::Invalid {
            id: Some(id),
            error: RpcError::invalid_request("response must carry either result or error"),
        };
    }
    match map.remove("error") {
        Some(error_value) if !error_value.is_null() => {
            match serde_json::from_value::<RpcError>(error_value) {
                Ok(error) => Incoming::Response(Response::Error { id, error }),
                Err(e) => Incoming::Invalid {
                    id: Some(id),
                    error: RpcError::invalid_request(format!("invalid error object: {e}")),
                },
            }
        }
        Some(_) => Incoming::Invalid {
            id: Some(id),
            error: RpcError::invalid_request("response error must be an object"),
        },
        None => {
            let result = map.remove("result").unwrap_or(Value::Null);
            Incoming::Response(Response::Success { id, result })
        }
    }
}

/// Serializes a value as one compact JSON line terminated by a single LF.
/// Serialization failure is a programmer error for protocol-owned types.
pub fn to_line<T: Serialize + ?Sized>(value: &T) -> String {
    let mut line = serde_json::to_string(value).expect("loom-protocol value is serializable");
    line.push('\n');
    line
}

pub fn try_to_line<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_roundtrips_and_serializes_jsonrpc_version() {
        let request =
            Request::new(7, crate::methods::SESSION_CREATE).with_params(json!({"model": "claude"}));
        let line = to_line(&request);
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let parsed = parse_incoming(line.trim_end());
        assert_eq!(parsed, Incoming::Request(request));
    }

    #[test]
    fn string_request_ids_are_preserved() {
        let parsed = parse_incoming(r#"{"jsonrpc":"2.0","id":"abc","method":"initialize"}"#);
        match parsed {
            Incoming::Request(request) => {
                assert_eq!(request.id, RequestId::String("abc".into()));
                assert_eq!(request.params, None);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn notification_has_no_id() {
        let line =
            to_line(&Notification::new(crate::methods::SESSION_EVENT).with_params(json!({})));
        let parsed = parse_incoming(line.trim_end());
        assert!(matches!(parsed, Incoming::Notification(n) if n.method == "session/event"));
    }

    #[test]
    fn responses_roundtrip() {
        let ok = Response::success(1, json!({"session_id": "s"}));
        let parsed = parse_incoming(to_line(&ok).trim_end());
        assert_eq!(parsed, Incoming::Response(ok));

        let err = Response::error(
            "req-1",
            RpcError::not_initialized().with_data(LoomError::config("not ready")),
        );
        let line = to_line(&err);
        assert!(line.contains("\"jsonrpc\":\"2.0\""));
        let parsed = parse_incoming(line.trim_end());
        assert_eq!(parsed, Incoming::Response(err));
        let value: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["error"]["code"], error_codes::NOT_INITIALIZED);
        assert_eq!(value["error"]["data"]["kind"], "config");
    }

    #[test]
    fn invalid_inputs_produce_invalid() {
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
            } => {
                assert_eq!(error.code, error_codes::INVALID_REQUEST);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse_incoming(r#"{"jsonrpc":"2.0","id":1,"method":"x","params":3}"#) {
            Incoming::Invalid {
                id: Some(RequestId::Number(1)),
                error,
            } => {
                assert_eq!(error.code, error_codes::INVALID_REQUEST);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse_incoming(r#"{"jsonrpc":"2.0","id":1.5,"method":"x"}"#) {
            Incoming::Invalid { id: None, error } => {
                assert_eq!(error.code, error_codes::INVALID_REQUEST);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse_incoming(r#"{"jsonrpc":"2.0","id":1}"#) {
            Incoming::Invalid { id: Some(_), error } => {
                assert_eq!(error.code, error_codes::INVALID_REQUEST);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn convenience_constructors_use_domain_codes() {
        let cases = [
            (RpcError::parse_error("x"), error_codes::PARSE_ERROR),
            (RpcError::invalid_request("x"), error_codes::INVALID_REQUEST),
            (
                RpcError::method_not_found("x"),
                error_codes::METHOD_NOT_FOUND,
            ),
            (RpcError::invalid_params("x"), error_codes::INVALID_PARAMS),
            (RpcError::internal_error("x"), error_codes::INTERNAL_ERROR),
            (RpcError::not_initialized(), error_codes::NOT_INITIALIZED),
            (
                RpcError::session_not_found("s"),
                error_codes::SESSION_NOT_FOUND,
            ),
            (RpcError::invalid_state("x"), error_codes::INVALID_STATE),
            (RpcError::cancelled(), error_codes::CANCELLED),
            (RpcError::timed_out(), error_codes::TIMED_OUT),
            (
                RpcError::unsupported_media("x"),
                error_codes::UNSUPPORTED_MEDIA,
            ),
            (
                RpcError::attachment_error("x"),
                error_codes::ATTACHMENT_ERROR,
            ),
            (RpcError::storage_error("x"), error_codes::STORAGE_ERROR),
        ];
        for (error, code) in cases {
            assert_eq!(error.code, code);
            assert!(error.data.is_none());
        }
        let info = LoomError::new(loom_core::ErrorKind::UnsupportedMedia, "nope");
        let error = RpcError::with_error_info(error_codes::UNSUPPORTED_MEDIA, info.clone());
        assert_eq!(error.message, "nope");
        assert_eq!(error.data, Some(info));
    }

    #[test]
    fn responses_without_result_or_error_are_rejected() {
        for bad in [
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":null}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":null,"error":null}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"a":1},"error":{"code":-1,"message":"x"}}"#,
        ] {
            match parse_incoming(bad) {
                Incoming::Invalid {
                    id: Some(RequestId::Number(1)),
                    error,
                } => assert_eq!(error.code, error_codes::INVALID_REQUEST, "{bad}"),
                other => panic!("expected invalid response for {bad}: {other:?}"),
            }
            assert!(
                serde_json::from_str::<Response>(bad).is_err(),
                "direct Response decode must reject {bad}"
            );
        }
        let null_result = parse_incoming(r#"{"jsonrpc":"2.0","id":1,"result":null}"#);
        assert_eq!(
            null_result,
            Incoming::Response(Response::success(1, Value::Null))
        );
    }

    #[test]
    fn newlines_in_strings_stay_on_one_line() {
        let request = Request::new(1, "x").with_params(json!({"text": "a\nb\u{2028}c"}));
        let line = to_line(&request);
        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.ends_with('\n'));
    }
}
