//! Shared validation, clock, and atomic file persistence helpers for `loom-collab`.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use loom_core::{ErrorKind, LoomError};
use uuid::Uuid;

/// Returns current wall-clock time as milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Validates that `id` is a safe single path segment across POSIX and Windows.
///
/// Rejects empty values, dot-prefixed names (`.`, `..`, hidden files), path
/// separators, null bytes, control characters, and any character outside
/// `[A-Za-z0-9._-]`.
pub fn validate_safe_id(kind: &str, id: &str) -> Result<(), LoomError> {
    if id.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("{kind} must not be empty"),
        ));
    }
    if id.starts_with('.') {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid {kind} `{id}`: must not start with `.`"),
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "invalid {kind} `{id}`: allowed characters are ASCII letters, digits, `-`, `_`, and `.`"
            ),
        ));
    }
    if id.contains("..") {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid {kind} `{id}`: must not contain `..`"),
        ));
    }
    Ok(())
}

/// Atomically writes `bytes` to `path` via a sibling temporary file + rename.
pub(crate) fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), LoomError> {
    let parent = path.parent().ok_or_else(|| {
        LoomError::new(
            ErrorKind::Internal,
            format!("path `{}` has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to create directory `{}`: {err}", parent.display()),
        )
    })?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("collab");
    let temp = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4().simple()));
    if let Err(err) = fs::write(&temp, bytes) {
        let _ = fs::remove_file(&temp);
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!("failed to write temporary file `{}`: {err}", temp.display()),
        ));
    }
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!(
                "failed to commit file `{}` from `{}`: {err}",
                path.display(),
                temp.display()
            ),
        ));
    }
    Ok(())
}
