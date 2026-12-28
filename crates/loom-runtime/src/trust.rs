//! Domain-agnostic persistent project-trust store.
//!
//! Stores canonicalized directory paths mapped to `bool` (`true` = trusted,
//! `false` = denied) in a pretty-printed JSON file at a host-supplied path.
//! Reads walk upward through parent directories so trusting a parent folder
//! covers its children and a child entry can override its parent.
//!
//! Writes serialize across processes via an advisory file lock (`flock` on
//! Unix; exclusive create lockfile with bounded retry and stale-lock recovery
//! elsewhere) and commit atomically with `0600` permissions on Unix.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use uuid::Uuid;

/// One persisted directory-trust decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustEntry {
    pub path: PathBuf,
    pub trusted: bool,
}

/// One atomic update passed to [`ProjectTrustStore::set_many`].
///
/// `decision = Some(true)` trusts `path`, `Some(false)` explicitly denies it,
/// and `None` removes any exact entry for `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustUpdate {
    pub path: PathBuf,
    pub decision: Option<bool>,
}

/// Outcome of an atomic [`ProjectTrustStore::revoke`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeResult {
    /// Removed the exact entry; no ancestor grants trust.
    Removed,
    /// Removed any exact entry and persisted an explicit `false` override
    /// because `overridden_parent` grants trust.
    DeniedOverParent { overridden_parent: PathBuf },
    /// No exact entry was removed and an existing denial at `entry_path`
    /// already keeps the workspace untrusted.
    AlreadyDenied { entry_path: PathBuf },
    /// Neither an exact entry nor an ancestor entry existed.
    NotTrusted,
}

impl TrustUpdate {
    pub fn set(path: impl Into<PathBuf>, trusted: bool) -> Self {
        Self {
            path: path.into(),
            decision: Some(trusted),
        }
    }

    pub fn remove(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            decision: None,
        }
    }
}

/// Persistent mapping of canonical directory paths to trust decisions.
#[derive(Debug, Clone)]
pub struct ProjectTrustStore {
    trust_path: PathBuf,
}

impl ProjectTrustStore {
    /// Construct a store backed by the explicit JSON file at `trust_path`.
    pub fn new(trust_path: impl Into<PathBuf>) -> Self {
        Self {
            trust_path: trust_path.into(),
        }
    }

    /// Backing file path supplied by the host.
    pub fn path(&self) -> &Path {
        &self.trust_path
    }

    /// Resolve the nearest trust entry for `workspace` by walking canonical
    /// `workspace` and its parent directories upward.
    pub fn get_entry(&self, workspace: &Path) -> Result<Option<TrustEntry>, LoomError> {
        let map = self.load_map()?;
        let canonical = canonicalize_or_self(workspace);
        for ancestor in canonical.ancestors() {
            let key = path_key(ancestor);
            if let Some(&trusted) = map.get(&key) {
                return Ok(Some(TrustEntry {
                    path: ancestor.to_path_buf(),
                    trusted,
                }));
            }
        }
        Ok(None)
    }

    /// Resolve the effective trust decision for `workspace`, honoring upward
    /// directory inheritance and child overrides.
    pub fn get(&self, workspace: &Path) -> Result<Option<bool>, LoomError> {
        Ok(self.get_entry(workspace)?.map(|entry| entry.trusted))
    }

    /// Persist a trust decision for canonical `workspace`.
    pub fn set(&self, workspace: &Path, trusted: bool) -> Result<(), LoomError> {
        self.set_many(&[TrustUpdate::set(workspace, trusted)])
    }

    /// Apply multiple trust additions, overrides, or removals atomically under
    /// a single cross-process lock and file write.
    pub fn set_many(&self, updates: &[TrustUpdate]) -> Result<(), LoomError> {
        if updates.is_empty() {
            return Ok(());
        }
        let _lock = self.acquire_lock()?;
        let mut map = self.load_map()?;
        for update in updates {
            let key = canonical_key(&update.path);
            match update.decision {
                Some(trusted) => {
                    map.insert(key, trusted);
                }
                None => {
                    map.remove(&key);
                }
            }
        }
        self.save_map(&map)
    }

    /// Remove the exact trust entry for canonical `workspace`, returning `true`
    /// when an entry existed.
    pub fn remove(&self, workspace: &Path) -> Result<bool, LoomError> {
        let _lock = self.acquire_lock()?;
        let mut map = self.load_map()?;
        let key = canonical_key(workspace);
        let removed = map.remove(&key).is_some();
        if removed {
            self.save_map(&map)?;
        }
        Ok(removed)
    }

    /// Atomically revoke trust for canonical `workspace` under a single lock.
    ///
    /// Removes any exact entry and, if an ancestor directory still grants
    /// trust, persists an explicit `false` override for `workspace`.
    pub fn revoke(&self, workspace: &Path) -> Result<RevokeResult, LoomError> {
        let _lock = self.acquire_lock()?;
        let mut map = self.load_map()?;
        let canonical = canonicalize_or_self(workspace);
        let key = path_key(&canonical);
        if map.get(&key) == Some(&false) {
            return Ok(RevokeResult::AlreadyDenied {
                entry_path: canonical,
            });
        }
        let removed = map.remove(&key).is_some();
        let remaining = canonical.ancestors().find_map(|ancestor| {
            let ancestor_key = path_key(ancestor);
            map.get(&ancestor_key).copied().map(|trusted| TrustEntry {
                path: ancestor.to_path_buf(),
                trusted,
            })
        });
        match remaining {
            Some(TrustEntry {
                path: overridden_parent,
                trusted: true,
            }) => {
                map.insert(key, false);
                self.save_map(&map)?;
                Ok(RevokeResult::DeniedOverParent { overridden_parent })
            }
            Some(TrustEntry {
                path: entry_path,
                trusted: false,
            }) if !removed => Ok(RevokeResult::AlreadyDenied { entry_path }),
            _ if removed => {
                self.save_map(&map)?;
                Ok(RevokeResult::Removed)
            }
            _ => Ok(RevokeResult::NotTrusted),
        }
    }

    /// Return all persisted trust entries in deterministic path order.
    pub fn list(&self) -> Result<Vec<TrustEntry>, LoomError> {
        let map = self.load_map()?;
        Ok(map
            .into_iter()
            .map(|(path, trusted)| TrustEntry {
                path: PathBuf::from(path),
                trusted,
            })
            .collect())
    }

    fn load_map(&self) -> Result<BTreeMap<String, bool>, LoomError> {
        let raw = match std::fs::read_to_string(&self.trust_path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new());
            }
            Err(error) => {
                return Err(LoomError::config(format!(
                    "failed to read trust store {}: {error}",
                    self.trust_path.display()
                )));
            }
        };
        if raw.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        serde_json::from_str(&raw).map_err(|error| {
            LoomError::config(format!(
                "invalid trust store {}: {error}",
                self.trust_path.display()
            ))
        })
    }

    fn save_map(&self, map: &BTreeMap<String, bool>) -> Result<(), LoomError> {
        let json = serde_json::to_string_pretty(map).map_err(|error| {
            LoomError::config(format!("failed to serialize trust store: {error}"))
        })?;
        write_private_atomic(&self.trust_path, format!("{json}\n").as_bytes())
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self
            .trust_path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "trust.json".into());
        name.push(".lock");
        match self.trust_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
            _ => PathBuf::from(name),
        }
    }

    fn acquire_lock(&self) -> Result<TrustFileLock, LoomError> {
        let lock_path = self.lock_path();
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                LoomError::config(format!(
                    "failed to create trust store directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        acquire_file_lock(&lock_path)
    }
}

/// Return the canonical parent directory of `workspace`, excluding filesystem
/// roots so hosts never offer to trust the entire filesystem.
pub fn parent_folder(workspace: &Path) -> Option<PathBuf> {
    let canonical = canonicalize_or_self(workspace);
    let parent = canonical.parent()?;
    // Exclude filesystem roots (e.g. `/` or `C:\`).
    parent.parent()?;
    Some(parent.to_path_buf())
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    // Walk up until the deepest existing ancestor canonicalizes, then append
    // remaining components with lexical `.` / `..` normalization so callers
    // never store or match raw `..` traversal segments.
    let mut suffix = Vec::new();
    let mut cursor = path;
    let base = loop {
        if let Some(name) = cursor.components().next_back() {
            match cursor.parent() {
                Some(parent) => {
                    suffix.push(name.as_os_str().to_os_string());
                    cursor = parent;
                    if !cursor.as_os_str().is_empty()
                        && let Ok(canonical) = std::fs::canonicalize(cursor)
                    {
                        break Some(canonical);
                    }
                }
                None => {
                    suffix.push(name.as_os_str().to_os_string());
                    break None;
                }
            }
        } else {
            break None;
        }
    };
    let mut normalized = base.unwrap_or_default();
    let mut has_root = normalized.has_root();
    for part in suffix.into_iter().rev() {
        for component in Path::new(&part).components() {
            match component {
                std::path::Component::Prefix(prefix) => {
                    normalized.push(prefix.as_os_str());
                }
                std::path::Component::RootDir => {
                    normalized.push(component.as_os_str());
                    has_root = true;
                }
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    if matches!(
                        normalized.components().next_back(),
                        Some(std::path::Component::Normal(_))
                    ) {
                        normalized.pop();
                    } else if !has_root {
                        // Never retain raw `..` in trust keys or ancestor walks.
                    }
                }
                std::path::Component::Normal(normal) => {
                    normalized.push(normal);
                }
            }
        }
    }
    normalized
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn canonical_key(path: &Path) -> String {
    path_key(&canonicalize_or_self(path))
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), LoomError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent).map_err(|error| {
        LoomError::config(format!(
            "failed to create trust store directory {}: {error}",
            parent.display()
        ))
    })?;
    let tmp_path = parent.join(format!(".tmp-{}.trust.json", Uuid::new_v4()));
    let mut file = open_private_new(&tmp_path)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            let _ = std::fs::remove_file(&tmp_path);
            LoomError::config(format!(
                "failed to write temporary trust file {}: {error}",
                tmp_path.display()
            ))
        })?;
    drop(file);
    std::fs::rename(&tmp_path, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp_path);
        LoomError::config(format!(
            "failed to commit trust store {}: {error}",
            path.display()
        ))
    })
}

fn open_private_new(path: &Path) -> Result<std::fs::File, LoomError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|error| {
        LoomError::config(format!(
            "failed to create temporary trust file {}: {error}",
            path.display()
        ))
    })
}

#[cfg(unix)]
struct TrustFileLock {
    _file: std::fs::File,
}

#[cfg(unix)]
fn acquire_file_lock(lock_path: &Path) -> Result<TrustFileLock, LoomError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
        .map_err(|error| {
            LoomError::config(format!(
                "failed to open trust lock file {}: {error}",
                lock_path.display()
            ))
        })?;
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: `fd` is a valid open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            return Ok(TrustFileLock { _file: file });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(LoomError::config(format!(
            "failed to lock trust store {}: {err}",
            lock_path.display()
        )));
    }
}

#[cfg(not(unix))]
struct TrustFileLock {
    path: PathBuf,
    token: String,
}

#[cfg(not(unix))]
impl Drop for TrustFileLock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).ok().as_deref() == Some(self.token.as_str()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(unix))]
fn acquire_file_lock(lock_path: &Path) -> Result<TrustFileLock, LoomError> {
    const MAX_ATTEMPTS: usize = 500;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(10);
    const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

    let token = format!("{}:{}", std::process::id(), Uuid::new_v4());
    for attempt in 0..MAX_ATTEMPTS {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                if let Err(error) = file
                    .write_all(token.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    drop(file);
                    let _ = std::fs::remove_file(lock_path);
                    return Err(LoomError::config(format!(
                        "failed to write trust lock file {}: {error}",
                        lock_path.display()
                    )));
                }
                return Ok(TrustFileLock {
                    path: lock_path.to_path_buf(),
                    token,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = std::fs::metadata(lock_path)
                    && let Ok(modified) = meta.modified()
                    && modified.elapsed().is_ok_and(|age| age > STALE_AFTER)
                {
                    // Reclaim via atomic rename so racing peers cannot unlink a
                    // lockfile freshly created by another owner.
                    let reclaim_path =
                        lock_path.with_extension(format!("reclaim-{}", Uuid::new_v4()));
                    if std::fs::rename(lock_path, &reclaim_path).is_ok() {
                        let _ = std::fs::remove_file(&reclaim_path);
                        continue;
                    }
                }
                if attempt + 1 == MAX_ATTEMPTS {
                    return Err(LoomError::config(format!(
                        "timed out acquiring trust lock file {}",
                        lock_path.display()
                    )));
                }
                std::thread::sleep(RETRY_DELAY);
            }
            Err(error) => {
                return Err(LoomError::config(format!(
                    "failed to create trust lock file {}: {error}",
                    lock_path.display()
                )));
            }
        }
    }
    Err(LoomError::config(format!(
        "timed out acquiring trust lock file {}",
        lock_path.display()
    )))
}
