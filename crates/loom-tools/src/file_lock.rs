//! Process-wide per-file mutation lock shared by edit/write tools so parallel
//! subagents and concurrent batches serialize read-modify-write operations on
//! the same file while mutations of different files still run in parallel.

use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::Mutex as AsyncMutex;

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Pure lexical lock key that never touches the host filesystem.
pub(crate) fn lexical_lock_key(path: &Path) -> PathBuf {
    lexical_absolute(path)
}

/// Lock key for a target path: existing files use their canonical path (so
/// symlinks and `..` spellings agree); new files canonicalize the nearest
/// existing ancestor and append the remaining components.
pub(crate) fn canonical_mutation_key(path: &Path) -> PathBuf {
    let absolute = lexical_absolute(path);
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut cursor = absolute.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
        if cursor.as_os_str().is_empty() {
            break;
        }
        if let Ok(canonical) = std::fs::canonicalize(cursor) {
            let mut key = canonical;
            for part in tail.iter().rev() {
                key.push(part);
            }
            return key;
        }
    }
    absolute
}

/// Run `f` while holding the process-wide mutation lock for an explicit `key`.
pub async fn with_file_mutation_lock_key<T>(key: PathBuf, f: impl Future<Output = T>) -> T {
    let lock = {
        let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    };
    let guard = lock.clone().lock_owned().await;
    let result = f.await;
    drop(guard);
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&key)
        && Arc::strong_count(existing) <= 2
    {
        map.remove(&key);
    }
    result
}

/// Run `f` while holding the process-wide mutation lock for `path`. Operations
/// on the same file are serialized in arrival order; different files do not
/// block each other.
pub async fn with_file_mutation_lock<T>(path: &Path, f: impl Future<Output = T>) -> T {
    with_file_mutation_lock_key(canonical_mutation_key(path), f).await
}
