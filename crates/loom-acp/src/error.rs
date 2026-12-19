//! Adapter error taxonomy and JSON-RPC error codes.

use thiserror::Error;

use crate::wire::RpcError;

/// JSON-RPC and adapter error codes used on the ACP wire.
pub mod error_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;

    pub const NOT_INITIALIZED: i64 = -32001;
    pub const SESSION_NOT_FOUND: i64 = -32002;
    pub const INVALID_STATE: i64 = -32003;
    pub const UNSUPPORTED: i64 = -32004;
    pub const BACKEND_ERROR: i64 = -32010;
    pub const TRANSPORT_ERROR: i64 = -32011;
}

/// Error raised by the ACP adapter, backends, and codec.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AcpError {
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("method not found: {0}")]
    MethodNotFound(String),
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("not initialized: {0}")]
    NotInitialized(String),
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("{0} is not supported")]
    Unsupported(String),
    #[error("backend error: {0}")]
    Backend(String),
    #[error("transport error: {0}")]
    Transport(String),
}

impl AcpError {
    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::ParseError(message.into())
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::InvalidRequest(message.into())
    }

    pub fn method_not_found(method: impl Into<String>) -> Self {
        Self::MethodNotFound(method.into())
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::InvalidParams(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn not_initialized() -> Self {
        Self::NotInitialized("send initialize first".to_string())
    }

    pub fn session_not_found(session_id: impl Into<String>) -> Self {
        Self::SessionNotFound(session_id.into())
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::InvalidState(message.into())
    }

    pub fn unsupported(feature: impl Into<String>) -> Self {
        Self::Unsupported(feature.into())
    }

    pub fn backend(message: impl Into<String>) -> Self {
        Self::Backend(message.into())
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::Transport(message.into())
    }

    pub fn code(&self) -> i64 {
        use error_codes::*;
        match self {
            Self::ParseError(_) => PARSE_ERROR,
            Self::InvalidRequest(_) => INVALID_REQUEST,
            Self::MethodNotFound(_) => METHOD_NOT_FOUND,
            Self::InvalidParams(_) => INVALID_PARAMS,
            Self::Internal(_) => INTERNAL_ERROR,
            Self::NotInitialized(_) => NOT_INITIALIZED,
            Self::SessionNotFound(_) => SESSION_NOT_FOUND,
            Self::InvalidState(_) => INVALID_STATE,
            Self::Unsupported(_) => UNSUPPORTED,
            Self::Backend(_) => BACKEND_ERROR,
            Self::Transport(_) => TRANSPORT_ERROR,
        }
    }

    pub fn to_rpc_error(&self) -> RpcError {
        RpcError::new(self.code(), self.to_string())
    }
}
