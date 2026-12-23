//! Per-session mutexes, single-writer epoch lease registry, and Unix `flock`
//! advisory file locking for cross-process contention.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use loom_core::LoomError;

/// Shared per-path mutex registry across store instances.
pub(crate) fn session_lock(path: &Path) -> Arc<Mutex<()>> {
    let key = lock_key(path);
    let mut locks = session_locks()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

pub(crate) fn session_locks() -> &'static Mutex<HashMap<PathBuf, Weak<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct LeaseEntry {
    active_epoch: Option<u64>,
    last_epoch: u64,
    file_lock: Option<FileLockGuard>,
}

fn lease_registry() -> &'static Mutex<HashMap<PathBuf, LeaseEntry>> {
    static LEASES: OnceLock<Mutex<HashMap<PathBuf, LeaseEntry>>> = OnceLock::new();
    LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Path of the sibling advisory lock file for `session_path`.
pub(crate) fn lock_file_path(session_path: &Path) -> PathBuf {
    let mut name = session_path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    session_path.with_file_name(name)
}

/// Held OS advisory file lock (Unix `flock(LOCK_EX | LOCK_NB)`).
pub(crate) struct FileLockGuard {
    file: File,
}

impl FileLockGuard {
    fn try_acquire(lock_path: &Path) -> Result<Self, LoomError> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                LoomError::session(format!(
                    "failed to create session directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|err| {
                LoomError::session(format!(
                    "failed to open session lock file {}: {err}",
                    lock_path.display()
                ))
            })?;
        try_flock_exclusive(&file, lock_path)?;
        Ok(Self { file })
    }

    fn read_epoch(&mut self) -> u64 {
        let mut text = String::new();
        if self.file.seek(SeekFrom::Start(0)).is_ok() && self.file.read_to_string(&mut text).is_ok()
        {
            text.trim().parse::<u64>().unwrap_or(0)
        } else {
            0
        }
    }

    fn write_epoch(&mut self, epoch: u64) -> Result<(), LoomError> {
        self.file.set_len(0).map_err(|err| {
            LoomError::session(format!("failed to truncate session lock file: {err}"))
        })?;
        self.file.seek(SeekFrom::Start(0)).map_err(|err| {
            LoomError::session(format!("failed to seek session lock file: {err}"))
        })?;
        write!(self.file, "{epoch}").map_err(|err| {
            LoomError::session(format!("failed to write session lock epoch: {err}"))
        })?;
        let _ = self.file.sync_data();
        Ok(())
    }
}

#[cfg(unix)]
fn try_flock_exclusive(file: &File, lock_path: &Path) -> Result<(), LoomError> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return Err(LoomError::session_active(format!(
            "session lock is held by another process: {}",
            lock_path.display()
        )));
    }
    Err(LoomError::session(format!(
        "failed to lock session file {}: {err}",
        lock_path.display()
    )))
}

#[cfg(unix)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
fn try_flock_exclusive(_file: &File, _lock_path: &Path) -> Result<(), LoomError> {
    Ok(())
}

fn read_epoch_from_disk(lock_path: &Path) -> u64 {
    fs::read_to_string(lock_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn acquire_writer_lease(session_path: &Path, log_epoch: u64) -> Result<u64, LoomError> {
    let key = lock_key(session_path);
    let lock_path = lock_file_path(session_path);
    let mut registry = lease_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(entry) = registry.get(&key)
        && entry.active_epoch.is_some()
    {
        return Err(LoomError::session_active(format!(
            "session already has an active writer lease: {}",
            session_path.display()
        )));
    }
    let mut file_lock = FileLockGuard::try_acquire(&lock_path)?;
    let disk_epoch = file_lock.read_epoch();
    let prev = registry.get(&key).map_or(0, |entry| entry.last_epoch);
    let next_epoch = log_epoch.max(disk_epoch).max(prev).saturating_add(1);
    file_lock.write_epoch(next_epoch)?;
    registry.insert(
        key,
        LeaseEntry {
            active_epoch: Some(next_epoch),
            last_epoch: next_epoch,
            file_lock: Some(file_lock),
        },
    );
    Ok(next_epoch)
}

pub(crate) fn takeover_writer_lease(session_path: &Path, log_epoch: u64) -> Result<u64, LoomError> {
    let key = lock_key(session_path);
    let lock_path = lock_file_path(session_path);
    let mut registry = lease_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut file_lock = match registry
        .get_mut(&key)
        .and_then(|entry| entry.file_lock.take())
    {
        Some(existing) => existing,
        None => FileLockGuard::try_acquire(&lock_path)?,
    };
    let disk_epoch = file_lock.read_epoch();
    let prev_active = registry.get(&key).and_then(|entry| entry.active_epoch);
    let prev = registry.get(&key).map_or(0, |entry| entry.last_epoch);
    let next_epoch = log_epoch.max(disk_epoch).max(prev).saturating_add(1);
    if let Err(err) = file_lock.write_epoch(next_epoch) {
        registry.insert(
            key,
            LeaseEntry {
                active_epoch: prev_active,
                last_epoch: prev,
                file_lock: prev_active.map(|_| file_lock),
            },
        );
        return Err(err);
    }
    registry.insert(
        key,
        LeaseEntry {
            active_epoch: Some(next_epoch),
            last_epoch: next_epoch,
            file_lock: Some(file_lock),
        },
    );
    Ok(next_epoch)
}

pub(crate) fn release_writer_lease(session_path: &Path, lease_epoch: u64) -> Result<(), LoomError> {
    let key = lock_key(session_path);
    let mut registry = lease_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(entry) = registry.get_mut(&key) else {
        return Ok(());
    };
    if let Some(active) = entry.active_epoch
        && active != lease_epoch
    {
        return Err(LoomError::writer_fenced(format!(
            "cannot release fenced lease epoch {lease_epoch} (active epoch is {active})"
        )));
    }
    entry.active_epoch = None;
    entry.last_epoch = entry.last_epoch.max(lease_epoch);
    entry.file_lock = None;
    Ok(())
}

pub(crate) fn current_epoch(session_path: &Path, log_epoch: u64) -> u64 {
    let key = lock_key(session_path);
    let lock_path = lock_file_path(session_path);
    let disk_epoch = read_epoch_from_disk(&lock_path);
    let registry = lease_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mem_epoch = registry.get(&key).map_or(0, |entry| entry.last_epoch);
    log_epoch.max(disk_epoch).max(mem_epoch)
}

/// Validate writer ownership before a commit and return the `writer_epoch` to
/// stamp onto the `CommitRecord`.
pub(crate) fn check_commit_authority(
    session_path: &Path,
    log_epoch: u64,
    lease_epoch: Option<u64>,
) -> Result<u64, LoomError> {
    let key = lock_key(session_path);
    let lock_path = lock_file_path(session_path);
    let registry = lease_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    match lease_epoch {
        Some(epoch) => match registry.get(&key).and_then(|entry| entry.active_epoch) {
            Some(active) if active == epoch => Ok(epoch),
            Some(active) => Err(LoomError::writer_fenced(format!(
                "stale writer epoch {epoch} (active epoch is {active})"
            ))),
            None => Err(LoomError::writer_fenced(format!(
                "writer lease epoch {epoch} is no longer active"
            ))),
        },
        None => {
            if let Some(entry) = registry.get(&key)
                && let Some(active) = entry.active_epoch
            {
                return Err(LoomError::session_active(format!(
                    "session is locked by active writer epoch {active}"
                )));
            }
            // Probe cross-process flock briefly without holding a persistent lease.
            if lock_path.exists() {
                let _probe = FileLockGuard::try_acquire(&lock_path)?;
            }
            let disk_epoch = read_epoch_from_disk(&lock_path);
            let mem_epoch = registry.get(&key).map_or(0, |entry| entry.last_epoch);
            Ok(log_epoch.max(disk_epoch).max(mem_epoch))
        }
    }
}

pub(crate) fn remove_lock_file_if_idle(session_path: &Path) {
    let key = lock_key(session_path);
    let mut registry = lease_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if registry
        .get(&key)
        .is_some_and(|entry| entry.active_epoch.is_some())
    {
        return;
    }
    registry.remove(&key);
    let _ = fs::remove_file(lock_file_path(session_path));
}

/// Lock key for an explicit session path without consulting the ambient
/// process cwd.
pub(crate) fn lock_key(path: &Path) -> PathBuf {
    let normalized = normalize_lock_path(path);
    if normalized.is_absolute() {
        fs::canonicalize(&normalized).unwrap_or(normalized)
    } else {
        normalized
    }
}

fn normalize_lock_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let absolute = path.is_absolute();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !absolute {
                    normalized.push(component.as_os_str());
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    if normalized.as_os_str().is_empty() && !absolute {
        PathBuf::from(".")
    } else {
        normalized
    }
}
