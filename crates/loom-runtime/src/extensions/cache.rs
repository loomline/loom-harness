//! Session-layout-backed persistent cache for extension packages.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use loom_core::{ErrorKind, LoomError};
use loom_ext::CacheSink;
use loom_layout::WorkspaceLayout;
use serde_json::Value;

const MAX_KEY_LEN: usize = 128;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Stores one JSON value per `(extension, key)` under
/// `<state_dir>/cache/extensions/<extension>/<key>.json` for a session layout.
pub struct ExtensionCacheSink {
    root: PathBuf,
}

impl ExtensionCacheSink {
    /// Root the cache under the session's explicit `WorkspaceLayout` state
    /// directory; the runtime never derives an application state-dir name.
    pub fn new(layout: &WorkspaceLayout) -> Self {
        Self::with_root(layout.state_dir().join("cache").join("extensions"))
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn extension_dir(&self, extension: &str) -> Result<PathBuf, LoomError> {
        let segment = encode_extension_segment(extension)?;
        Ok(self.root.join(segment))
    }

    fn entry_path(&self, extension: &str, key: &str) -> Result<PathBuf, LoomError> {
        validate_cache_key(key)?;
        Ok(self.extension_dir(extension)?.join(format!("{key}.json")))
    }
}

impl CacheSink for ExtensionCacheSink {
    fn cache_get(&self, extension: &str, key: &str) -> Result<Option<Value>, LoomError> {
        let path = self.entry_path(extension, key)?;
        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(io_error("read extension cache entry", error));
            }
        };
        serde_json::from_str(&contents).map(Some).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to parse extension cache entry: {error}"),
            )
        })
    }

    fn cache_set(&self, extension: &str, key: &str, value: &Value) -> Result<(), LoomError> {
        let path = self.entry_path(extension, key)?;
        let bytes = serde_json::to_vec(value).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize extension cache value: {error}"),
            )
        })?;
        let parent = path.parent().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                "extension cache entry path has no parent directory",
            )
        })?;
        std::fs::create_dir_all(parent)
            .map_err(|error| io_error("create extension cache directory", error))?;
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let temp_path = parent.join(format!(".{key}.{}.{}.tmp", std::process::id(), counter));
        if let Err(error) = std::fs::write(&temp_path, bytes) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(io_error("write extension cache entry", error));
        }
        if let Err(error) = std::fs::rename(&temp_path, &path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(io_error("replace extension cache entry", error));
        }
        Ok(())
    }

    fn cache_delete(&self, extension: &str, key: &str) -> Result<bool, LoomError> {
        let path = self.entry_path(extension, key)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(io_error("delete extension cache entry", error)),
        }
    }

    fn cache_list(&self, extension: &str) -> Result<Vec<String>, LoomError> {
        let dir = self.extension_dir(extension)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(io_error("read extension cache directory", error));
            }
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| io_error("read extension cache directory", error))?;
            if !entry.path().is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(key) = name.strip_suffix(".json") else {
                continue;
            };
            if !key.is_empty() {
                keys.push(key.to_string());
            }
        }
        keys.sort();
        Ok(keys)
    }
}

fn encode_extension_segment(extension: &str) -> Result<String, LoomError> {
    if extension.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "extension id must not be empty",
        ));
    }
    if extension.contains('\0') {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "extension id must not contain NUL",
        ));
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(extension.len());
    for byte in extension.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    Ok(encoded)
}

fn validate_cache_key(key: &str) -> Result<(), LoomError> {
    if key.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "cache key must not be empty",
        ));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("cache key must be at most {MAX_KEY_LEN} bytes"),
        ));
    }
    if key == "." || key == ".." {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "cache key must not be `.` or `..`",
        ));
    }
    if key.contains('/') || key.contains('\\') || key.contains('\0') {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "cache key must not contain path separators or NUL",
        ));
    }
    Ok(())
}

fn io_error(action: &str, error: std::io::Error) -> LoomError {
    LoomError::new(ErrorKind::Internal, format!("failed to {action}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sink(root: &Path) -> ExtensionCacheSink {
        ExtensionCacheSink::with_root(root.to_path_buf())
    }

    #[test]
    fn set_get_list_delete_round_trip_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let first = sink(&root);
        first.cache_set("ext", "b", &json!({"n": 2})).unwrap();
        first.cache_set("ext", "a", &json!("one")).unwrap();
        first
            .cache_set("other", "a", &json!({"isolated": true}))
            .unwrap();

        let second = sink(&root);
        assert_eq!(second.cache_get("ext", "a").unwrap(), Some(json!("one")));
        assert_eq!(second.cache_get("ext", "b").unwrap(), Some(json!({"n": 2})));
        assert_eq!(second.cache_list("ext").unwrap(), vec!["a", "b"]);
        assert_eq!(second.cache_list("other").unwrap(), vec!["a"]);
        assert_eq!(second.cache_get("ext", "missing").unwrap(), None);
        assert!(second.cache_delete("ext", "a").unwrap());
        assert!(!second.cache_delete("ext", "a").unwrap());
        assert_eq!(second.cache_list("ext").unwrap(), vec!["b"]);
        assert_eq!(
            second.cache_get("other", "a").unwrap(),
            Some(json!({"isolated": true}))
        );
        assert!(second.cache_list("absent").unwrap().is_empty());
        assert!(
            !dir.path().join("cache").join("absent").exists(),
            "listing does not create directories"
        );
    }

    #[test]
    fn disambiguated_and_special_extension_ids_round_trip_safely() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let cache = sink(&root);

        for (id, value) in [
            ("ext@/tmp/a:1", json!({"n": 1})),
            ("../evil", json!({"n": 2})),
            ("ext/sub", json!({"n": 3})),
        ] {
            cache.cache_set(id, "k", &value).unwrap();
            assert_eq!(cache.cache_get(id, "k").unwrap(), Some(value.clone()));
            assert_eq!(cache.cache_list(id).unwrap(), vec!["k"]);
            let entry_dir = cache.extension_dir(id).unwrap();
            assert_eq!(
                entry_dir.parent(),
                Some(root.as_path()),
                "encoded segment must stay directly under cache root for {id}"
            );
        }
        assert!(cache.cache_delete("ext@/tmp/a:1", "k").unwrap());
        assert_eq!(cache.cache_get("ext@/tmp/a:1", "k").unwrap(), None);
        assert_eq!(
            cache.cache_get("ext/sub", "k").unwrap(),
            Some(json!({"n": 3}))
        );
    }

    #[test]
    fn invalid_ids_and_keys_are_rejected_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let cache = sink(&root);
        for (extension, key) in [
            ("", "key"),
            ("bad\0ext", "key"),
            ("ext", ""),
            ("ext", "../x"),
            ("ext", "a/b"),
            ("ext", "a\\b"),
            ("ext", "."),
            ("ext", ".."),
            ("ext", "bad\0key"),
        ] {
            let error = cache.cache_set(extension, key, &json!(1)).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidRequest, "{extension}/{key}");
        }
        let long_key = "x".repeat(MAX_KEY_LEN + 1);
        let error = cache.cache_get("ext", &long_key).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(!root.exists(), "rejected writes must not create the root");
    }

    #[test]
    fn layout_root_uses_explicit_state_dir() {
        let dir = tempfile::tempdir().unwrap();
        let layout = WorkspaceLayout::new(dir.path().join("ws"), ".host-state");
        let cache = ExtensionCacheSink::new(&layout);
        assert_eq!(
            cache.root(),
            dir.path()
                .join("ws")
                .join(".host-state")
                .join("cache")
                .join("extensions")
        );
    }
}
