use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::RpcError;

/// True when a backend/store error means "no such session", which maps to the
/// domain `session_not_found` code instead of a generic internal error.
pub fn is_session_not_found(error: &LoomError) -> bool {
    error.kind == ErrorKind::NotFound
        || (error.kind == ErrorKind::Session && error.message.starts_with("session not found"))
}

/// True when an error originated in the session store, journal, or another
/// storage layer and should surface as `storage_error`.
pub fn is_storage_failure(error: &LoomError) -> bool {
    error.kind == ErrorKind::Session || error.phase == Some(ErrorPhase::Session)
}

pub fn map_session_error(error: LoomError) -> RpcError {
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

/// Maps a classified core error onto a JSON-RPC error, preserving the full
/// `LoomError` in `data` so clients can branch on `kind`.
pub fn map_loom_error(error: LoomError, default_code: i64) -> RpcError {
    if is_session_not_found(&error) {
        return RpcError::with_error_info(error_codes::SESSION_NOT_FOUND, error);
    }
    let code = if is_storage_failure(&error) {
        error_codes::STORAGE_ERROR
    } else {
        match error.kind {
            ErrorKind::UnsupportedMedia => error_codes::UNSUPPORTED_MEDIA,
            ErrorKind::Cancelled => error_codes::CANCELLED,
            ErrorKind::Timeout | ErrorKind::ApprovalTimeout => error_codes::TIMED_OUT,
            ErrorKind::InvalidRequest => error_codes::INVALID_PARAMS,
            ErrorKind::Conflict => error_codes::CONFLICT,
            _ => default_code,
        }
    };
    RpcError::with_error_info(code, error)
}

pub fn storage_error(error: LoomError) -> RpcError {
    RpcError::with_error_info(error_codes::STORAGE_ERROR, error)
}

/// Maps store failures so missing sessions keep the domain `session_not_found`
/// code while other storage failures surface as `storage_error`.
pub fn map_store_error(error: LoomError) -> RpcError {
    if is_session_not_found(&error) {
        RpcError::with_error_info(error_codes::SESSION_NOT_FOUND, error)
    } else {
        storage_error(error)
    }
}

pub fn internal_error(message: impl Into<String>) -> RpcError {
    RpcError::new(error_codes::INTERNAL_ERROR, message)
}

/// Returns the canonical read-only rejection error for mutating RPCs targeting
/// a permanently killed session (`-32003 INVALID_STATE`, `reason = "session_killed"`).
pub fn session_killed_error(session_id: &str) -> RpcError {
    let error = LoomError::new(
        ErrorKind::InvalidRequest,
        format!("session {session_id} has been killed and is read-only"),
    )
    .with_details(serde_json::json!({ "reason": "session_killed" }));
    RpcError::with_error_info(error_codes::INVALID_STATE, error)
}

/// Returns the canonical read-only rejection error for mutating RPCs targeting
/// a non-interactive child session (`-32003 INVALID_STATE`, `reason = "session_read_only"`).
pub fn session_non_interactive_error(session_id: &str) -> RpcError {
    let error = LoomError::new(
        ErrorKind::InvalidRequest,
        format!("session {session_id} is non-interactive and read-only"),
    )
    .with_details(serde_json::json!({ "reason": "session_read_only" }));
    RpcError::with_error_info(error_codes::INVALID_STATE, error)
}
