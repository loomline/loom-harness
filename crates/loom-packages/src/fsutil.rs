//! Filesystem helpers: hashing, unique temp names, staging directories, and
//! atomic file writes.

use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ring::digest::{Context, SHA256};

use crate::error::{PackageResult, invalid_request, io_error};

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Lowercase hexadecimal SHA-256 digest of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&SHA256, bytes);
    hex_encode(digest.as_ref())
}

/// Lowercase hexadecimal SHA-256 digest of a file's contents.
pub(crate) fn sha256_file_hex(path: &Path) -> PackageResult<String> {
    let mut file = fs::File::open(path).map_err(|error| io_error("open", path, error))?;
    let mut context = Context::new(&SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| io_error("read", path, error))?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    Ok(hex_encode(context.finish().as_ref()))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Validates and normalizes an expected SHA-256 hex string.
pub(crate) fn normalize_sha256(value: &str, label: &str) -> PackageResult<String> {
    let trimmed = value.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid_request(format!(
            "{label} must be a 64-character hexadecimal sha256, got `{value}`"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Makes `path` absolute lexically without resolving symlink components.
pub(crate) fn absolute_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A uniquely named directory under a caller-supplied parent. Dropping it
/// removes the tree unless [`StagingDir::keep`] transferred ownership to the
/// caller (used after renaming it into its final install location).
pub(crate) struct StagingDir {
    path: PathBuf,
    kept: bool,
}

impl StagingDir {
    pub(crate) fn new_in(parent: &Path) -> PackageResult<Self> {
        for _ in 0..1024 {
            let path = parent.join(format!(".staging-{}", next_suffix()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self { path, kept: false });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io_error("create staging directory", &path, error)),
            }
        }
        Err(crate::error::internal_error(
            "failed to allocate a unique staging directory",
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn keep(mut self) -> PathBuf {
        self.kept = true;
        self.path.clone()
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Allocates an unused sibling path for moving an old install aside.
pub(crate) fn unique_sibling(parent: &Path, prefix: &str) -> PackageResult<PathBuf> {
    for _ in 0..1024 {
        let path = parent.join(format!(".{prefix}-{}", next_suffix()));
        if fs::symlink_metadata(&path).is_err() {
            return Ok(path);
        }
    }
    Err(crate::error::internal_error(
        "failed to allocate a unique sibling path",
    ))
}

/// Removes a file, symlink, or directory tree. A missing path is success.
pub(crate) fn remove_path(path: &Path) -> PackageResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let result = if meta.file_type().is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            };
            result.map_err(|error| io_error("remove", path, error))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error("inspect", path, error)),
    }
}

/// Best-effort removal used for cleaned-up backups and superseded versions.
pub(crate) fn remove_path_best_effort(path: &Path) {
    let _ = remove_path(path);
}

/// Writes `bytes` to a sibling temp file and renames it over `path`.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> PackageResult<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| io_error("create directory", parent, error))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| invalid_request(format!("path `{}` has no file name", path.display())))?;
    let mut temp_name = OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".tmp-{}", next_suffix()));
    let temp_path = parent.join(temp_name);
    let result = (|| -> PackageResult<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|error| io_error("create temporary file", &temp_path, error))?;
        file.write_all(bytes)
            .map_err(|error| io_error("write temporary file", &temp_path, error))?;
        file.sync_all()
            .map_err(|error| io_error("sync temporary file", &temp_path, error))?;
        drop(file);
        fs::rename(&temp_path, path).map_err(|error| io_error("rename temporary file", path, error))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}
