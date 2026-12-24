//! Safe per-user materialization helpers for embedded bundled packages.
//!
//! Validates `config_dir` and creates the private `bundled` parent directory
//! without following symlinks, then delegates atomic package staging, byte
//! verification, and repair to [`loom_packages::materialize_bundled_package`].

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError};

pub(crate) const BUNDLED_DIR: &str = "bundled";

/// Embedded file bundle for one shipped coding-agent package.
pub(crate) struct BundledPackageSpec {
    pub(crate) name: &'static str,
    pub(crate) version: &'static str,
    pub(crate) files: &'static [(&'static str, &'static [u8])],
}

/// Deterministic per-user location of a materialized bundled package.
pub(crate) fn target_dir(config_dir: &Path, spec: &BundledPackageSpec) -> PathBuf {
    config_dir
        .join(BUNDLED_DIR)
        .join(spec.name)
        .join(spec.version)
}

/// Materializes `spec` below `config_dir` and returns its version directory.
pub(crate) fn materialize(
    config_dir: &Path,
    spec: &BundledPackageSpec,
) -> Result<PathBuf, LoomError> {
    ensure_config_root(config_dir)
        .map_err(|error| LoomError::new(ErrorKind::Internal, error.to_string()))?;
    let bundled_root = ensure_private_dir(config_dir, BUNDLED_DIR)
        .map_err(|error| LoomError::new(ErrorKind::Internal, error.to_string()))?;
    loom_packages::materialize_bundled_package(&bundled_root, spec.name, spec.version, spec.files)
}

fn ensure_config_root(config_dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(config_dir) {
        Ok(meta) => validate_directory(config_dir, &meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(config_dir)?;
            let meta = fs::symlink_metadata(config_dir)?;
            validate_directory(config_dir, &meta)
        }
        Err(error) => Err(error),
    }
}

fn ensure_private_dir(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) => validate_directory(&path, &meta)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path)?;
                validate_directory(&path, &meta)?;
            }
            Err(error) => return Err(error),
        },
        Err(error) => return Err(error),
    }
    set_private_dir_mode(&path)?;
    Ok(path)
}

fn validate_directory(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "bundled package directory must not be a symbolic link: {}",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "bundled package path is not a directory: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn set_private_dir_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(io::Error::other(format!(
            "bundled package path is not a directory: {}",
            path.display()
        )));
    }
    file.set_permissions(fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir_mode(_path: &Path) -> io::Result<()> {
    Ok(())
}
