//! Shared bounded-validation helpers for UI documents, descriptors, and
//! resources.

use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::descriptors::MAX_UI_STRUCTURED_CONTENT_BYTES;
use crate::document::{MAX_UI_ID_BYTES, MAX_UI_TEXT_BYTES};
use crate::error::UiContractError;

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn check_text(
    value: &str,
    path: &str,
    max_bytes: usize,
    reason: &'static str,
) -> Result<(), UiContractError> {
    if value.len() > max_bytes {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("text exceeds {max_bytes} bytes"),
        ));
    }
    Ok(())
}

pub(crate) fn check_required_text(
    value: &str,
    path: &str,
    reason: &'static str,
) -> Result<(), UiContractError> {
    check_text(value, path, MAX_UI_TEXT_BYTES, reason)?;
    if value.trim().is_empty() {
        return Err(UiContractError::invalid(
            reason,
            path,
            "plain-text fallback must not be empty",
        ));
    }
    Ok(())
}

pub(crate) fn check_id_syntax(
    value: &str,
    path: &str,
    label: &str,
    reason: &'static str,
) -> Result<(), UiContractError> {
    if value.is_empty() || value.len() > MAX_UI_ID_BYTES {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("{label} must be 1..={MAX_UI_ID_BYTES} bytes"),
        ));
    }
    let mut chars = value.chars();
    let first = chars.next().expect("non-empty id");
    if !first.is_ascii_alphabetic()
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("{label} must match [A-Za-z][A-Za-z0-9_-]*"),
        ));
    }
    Ok(())
}

/// Validates an extension identifier matching `loom-ext`'s manifest rules:
/// 1..=[`MAX_UI_ID_BYTES`] ASCII letters, digits, `_`, `-`, or `.`, without
/// leading/trailing dots or `..`.
pub(crate) fn check_extension_id(
    value: &str,
    path: &str,
    reason: &'static str,
) -> Result<(), UiContractError> {
    if value.is_empty() || value.len() > MAX_UI_ID_BYTES {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("extension id must be 1..={MAX_UI_ID_BYTES} bytes"),
        ));
    }
    if value.starts_with('.') || value.ends_with('.') || value.contains("..") {
        return Err(UiContractError::invalid(
            reason,
            path,
            "extension id must not start/end with `.` or contain `..`",
        ));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(UiContractError::invalid(
            reason,
            path,
            "extension id must match [A-Za-z0-9_.-]+",
        ));
    }
    Ok(())
}

pub(crate) fn check_identifier(
    value: &str,
    path: &str,
    reason: &'static str,
) -> Result<(), UiContractError> {
    if value.is_empty() || value.len() > MAX_UI_ID_BYTES {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("identifier must be 1..={MAX_UI_ID_BYTES} bytes"),
        ));
    }
    let mut chars = value.chars();
    let first = chars.next().expect("non-empty identifier");
    if !first.is_ascii_alphabetic()
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
    {
        return Err(UiContractError::invalid(
            reason,
            path,
            "identifier must match [A-Za-z][A-Za-z0-9_.:-]*",
        ));
    }
    Ok(())
}

pub(crate) fn check_collection_bytes<T: Serialize + ?Sized>(
    value: &T,
    path: &str,
    max_bytes: usize,
    reason: &'static str,
) -> Result<(), UiContractError> {
    let serialized = serde_json::to_vec(value).map_err(|error| {
        UiContractError::invalid(reason, path, format!("value is not serializable: {error}"))
    })?;
    if serialized.len() > max_bytes {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("payload exceeds {max_bytes} bytes"),
        ));
    }
    Ok(())
}

pub(crate) fn check_structured_content(
    content: &JsonValue,
    path: &str,
    reason: &'static str,
) -> Result<(), UiContractError> {
    let serialized = serde_json::to_vec(content).map_err(|error| {
        UiContractError::invalid(
            reason,
            path,
            format!("structured content is not serializable: {error}"),
        )
    })?;
    if serialized.len() > MAX_UI_STRUCTURED_CONTENT_BYTES {
        return Err(UiContractError::invalid(
            reason,
            path,
            format!("structured content exceeds {MAX_UI_STRUCTURED_CONTENT_BYTES} bytes"),
        ));
    }
    Ok(())
}
