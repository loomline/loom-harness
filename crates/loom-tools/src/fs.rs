//! Replaceable async filesystem backend for [`crate::ReadTool`],
//! [`crate::WriteTool`], and [`crate::EditTool`].

use std::io::Read;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind};

use crate::file_lock::{canonical_mutation_key, lexical_lock_key};
use crate::path::{
    atomic_write_file, normalize_lexical, verify_path_in_workspace, verify_write_target,
};

/// File metadata returned by [`FsBackend::metadata`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsMetadata {
    pub len: u64,
    pub is_file: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
}

/// Options controlling [`FsBackend::write_atomic`] and write-target checks.
#[derive(Debug, Clone)]
pub struct FsWriteOptions {
    /// Workspace root used for symlink escape and workspace-confinement checks.
    pub root: PathBuf,
    /// User-supplied display path included in error messages.
    pub display_path: String,
    /// Create missing parent directories before writing.
    pub create_parents: bool,
    /// Refuse writes outside `root` (even for explicit absolute paths).
    pub confine_to_workspace: bool,
}

impl FsWriteOptions {
    pub fn new(root: impl Into<PathBuf>, display_path: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            display_path: display_path.into(),
            create_parents: false,
            confine_to_workspace: false,
        }
    }

    pub fn with_create_parents(mut self, create_parents: bool) -> Self {
        self.create_parents = create_parents;
        self
    }

    pub fn with_workspace_confinement(mut self, confine: bool) -> Self {
        self.confine_to_workspace = confine;
        self
    }
}

/// Structured error returned by [`FsBackend`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsError {
    pub kind: ErrorKind,
    pub message: String,
}

impl FsError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn tool_error(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ToolError, message)
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Permission, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Cancelled, message)
    }
}

/// Host-replaceable async filesystem backend for base file tools (`read`,
/// `write`, `edit`).
///
/// Only [`Self::metadata`], [`Self::read_bytes`], and [`Self::write_atomic`]
/// are required; the remaining methods have safe defaults so virtual or remote
/// backends never touch the host filesystem.
#[async_trait]
pub trait FsBackend: Send + Sync {
    /// Return metadata for `path`.
    async fn metadata(&self, path: &Path, cancel: CancellationToken)
    -> Result<FsMetadata, FsError>;

    /// Read the full contents of `path`.
    async fn read_bytes(&self, path: &Path, cancel: CancellationToken) -> Result<Vec<u8>, FsError>;

    /// Atomically write `bytes` to `path` according to `options`.
    async fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        options: FsWriteOptions,
        cancel: CancellationToken,
    ) -> Result<(), FsError>;

    /// Optional pre-write target validation run by [`crate::EditTool`] before
    /// reading the target file so symlink escapes and out-of-workspace paths
    /// are rejected without reading out-of-workspace files. The default checks
    /// lexical containment when `options.confine_to_workspace` is enabled
    /// without touching the host filesystem; [`LocalFsBackend`] also resolves
    /// symlinks.
    async fn verify_write_target(
        &self,
        path: &Path,
        options: &FsWriteOptions,
        cancel: CancellationToken,
    ) -> Result<(), FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("operation cancelled"));
        }
        if options.confine_to_workspace {
            let lex_root = normalize_lexical(&options.root);
            let lex_target = normalize_lexical(path);
            if !lex_target.starts_with(&lex_root) {
                return Err(FsError::permission(format!(
                    "refusing to write outside workspace root: {}",
                    options.display_path
                )));
            }
        }
        Ok(())
    }

    /// Optional read-target confinement check run by [`crate::ReadTool`] when
    /// workspace confinement is enabled. The default checks lexical containment
    /// without touching the host filesystem; [`LocalFsBackend`] resolves
    /// symlinks.
    async fn verify_read_target(
        &self,
        path: &Path,
        root: &Path,
        display_path: &str,
        cancel: CancellationToken,
    ) -> Result<(), FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("read cancelled"));
        }
        let lex_root = normalize_lexical(root);
        let lex_target = normalize_lexical(path);
        if !lex_target.starts_with(&lex_root) {
            return Err(FsError::permission(format!(
                "refusing to read outside workspace root: {display_path}"
            )));
        }
        Ok(())
    }

    /// Key used to serialize concurrent mutations to the same path. Defaults
    /// to a pure lexical key so virtual/remote backends never touch the host
    /// filesystem; [`LocalFsBackend`] canonicalizes existing paths.
    async fn mutation_lock_key(&self, path: &Path) -> PathBuf {
        lexical_lock_key(path)
    }

    /// Optional streaming reader for large local files so [`crate::ReadTool`]
    /// can paginate line-by-line with bounded memory. Returns `Ok(None)` by
    /// default so [`crate::ReadTool`] falls back to [`Self::read_bytes`].
    async fn open_read_stream(
        &self,
        _path: &Path,
        _cancel: CancellationToken,
    ) -> Result<Option<Box<dyn Read + Send>>, FsError> {
        Ok(None)
    }
}

/// Default local filesystem backend that executes all `std::fs` calls, symlink
/// verification, workspace confinement, and atomic writes inside
/// `tokio::task::spawn_blocking`.
#[derive(Debug, Default)]
pub struct LocalFsBackend;

impl LocalFsBackend {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl FsBackend for LocalFsBackend {
    async fn metadata(
        &self,
        path: &Path,
        cancel: CancellationToken,
    ) -> Result<FsMetadata, FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("operation cancelled"));
        }
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("operation cancelled"));
            }
            let meta =
                std::fs::metadata(&path).map_err(|err| FsError::tool_error(format!("{err}")))?;
            Ok(FsMetadata {
                len: meta.len(),
                is_file: meta.is_file(),
                is_dir: meta.is_dir(),
                is_symlink: meta.file_type().is_symlink(),
            })
        })
        .await
        .map_err(|err| FsError::tool_error(format!("metadata task failed: {err}")))?
    }

    async fn read_bytes(&self, path: &Path, cancel: CancellationToken) -> Result<Vec<u8>, FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("read cancelled"));
        }
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("read cancelled"));
            }
            std::fs::read(&path).map_err(|err| FsError::tool_error(format!("{err}")))
        })
        .await
        .map_err(|err| FsError::tool_error(format!("read task failed: {err}")))?
    }

    async fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        options: FsWriteOptions,
        cancel: CancellationToken,
    ) -> Result<(), FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("write cancelled"));
        }
        let path = path.to_path_buf();
        let data = bytes.to_vec();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("write cancelled"));
            }
            let display = &options.display_path;
            if let Err(err) =
                verify_write_target(&options.root, display, &path, options.confine_to_workspace)
            {
                return Err(FsError::permission(err));
            }
            if options.create_parents
                && let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                return Err(FsError::tool_error(format!(
                    "failed to write {display}: {err}"
                )));
            }
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("write cancelled"));
            }
            if let Err(err) =
                verify_write_target(&options.root, display, &path, options.confine_to_workspace)
            {
                return Err(FsError::permission(err));
            }
            if let Err(err) = atomic_write_file(&path, &data) {
                return Err(FsError::tool_error(format!(
                    "failed to write {display}: {err}"
                )));
            }
            Ok(())
        })
        .await
        .map_err(|err| FsError::tool_error(format!("write task failed: {err}")))?
    }

    async fn verify_write_target(
        &self,
        path: &Path,
        options: &FsWriteOptions,
        cancel: CancellationToken,
    ) -> Result<(), FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("operation cancelled"));
        }
        let path = path.to_path_buf();
        let root = options.root.clone();
        let display = options.display_path.clone();
        let confine = options.confine_to_workspace;
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("operation cancelled"));
            }
            verify_write_target(&root, &display, &path, confine).map_err(FsError::permission)
        })
        .await
        .map_err(|err| FsError::tool_error(format!("verify task failed: {err}")))?
    }

    async fn verify_read_target(
        &self,
        path: &Path,
        root: &Path,
        display_path: &str,
        cancel: CancellationToken,
    ) -> Result<(), FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("read cancelled"));
        }
        let path = path.to_path_buf();
        let root = root.to_path_buf();
        let display = display_path.to_string();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("read cancelled"));
            }
            verify_path_in_workspace(&root, &display, &path).map_err(FsError::permission)
        })
        .await
        .map_err(|err| FsError::tool_error(format!("verify task failed: {err}")))?
    }

    async fn mutation_lock_key(&self, path: &Path) -> PathBuf {
        let path = path.to_path_buf();
        let fallback = path.clone();
        tokio::task::spawn_blocking(move || canonical_mutation_key(&path))
            .await
            .unwrap_or_else(|_| lexical_lock_key(&fallback))
    }

    async fn open_read_stream(
        &self,
        path: &Path,
        cancel: CancellationToken,
    ) -> Result<Option<Box<dyn Read + Send>>, FsError> {
        if cancel.is_cancelled() {
            return Err(FsError::cancelled("read cancelled"));
        }
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(FsError::cancelled("read cancelled"));
            }
            let file =
                std::fs::File::open(&path).map_err(|err| FsError::tool_error(format!("{err}")))?;
            Ok(Some(Box::new(file) as Box<dyn Read + Send>))
        })
        .await
        .map_err(|err| FsError::tool_error(format!("read task failed: {err}")))?
    }
}
