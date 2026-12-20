//! Safe per-user materialization of the embedded bundled `loom-goal` package.
//!
//! The bundled package files are embedded in the binary and written below the
//! user config directory so every component is user-owned and never shared
//! through a world-writable temp path. Existing entries are verified before
//! they are trusted; differing or corrupt regular files are replaced through a
//! unique sibling temp file and atomic rename so concurrent sessions converge
//! on identical bytes without ever executing tampered content.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const BUNDLED_GOAL_NAME: &str = "loom-goal";
pub(crate) const BUNDLED_GOAL_VERSION: &str = "0.1.0";

const BUNDLED_DIR: &str = "bundled";

const BUNDLED_GOAL_FILES: &[(&str, &str)] = &[
    (
        "manifest.toml",
        include_str!("../../../../extensions/loom-goal/manifest.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../../../../extensions/loom-goal/config.schema.json"),
    ),
    (
        "main.lua",
        include_str!("../../../../extensions/loom-goal/main.lua"),
    ),
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deterministic per-user location of the materialized bundled goal package.
pub(crate) fn target_dir(config_dir: &Path) -> PathBuf {
    config_dir
        .join(BUNDLED_DIR)
        .join(BUNDLED_GOAL_NAME)
        .join(BUNDLED_GOAL_VERSION)
}

/// Materializes the embedded package below `config_dir` and returns its
/// version directory. Every path component below the config root is created
/// one level at a time and rejected if it is a symlink or not a directory.
pub(crate) fn materialize(config_dir: &Path) -> io::Result<PathBuf> {
    ensure_config_root(config_dir)?;
    let bundled = ensure_private_dir(config_dir, BUNDLED_DIR)?;
    let package = ensure_private_dir(&bundled, BUNDLED_GOAL_NAME)?;
    let version = ensure_private_dir(&package, BUNDLED_GOAL_VERSION)?;
    for (name, content) in BUNDLED_GOAL_FILES {
        ensure_file(&version, name, content)?;
    }
    Ok(version)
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
    let file = OpenOptions::new()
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

fn ensure_file(dir: &Path, name: &str, content: &str) -> io::Result<()> {
    let path = dir.join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::other(format!(
                    "bundled package file must not be a symbolic link: {}",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(io::Error::other(format!(
                    "bundled package path is not a regular file: {}",
                    path.display()
                )));
            }
            let file = open_regular_file(&path)?;
            let mut existing = Vec::with_capacity(content.len() + 1);
            (&file)
                .take(content.len() as u64 + 1)
                .read_to_end(&mut existing)?;
            if existing == content.as_bytes() {
                set_private_file_mode(&file)?;
                return Ok(());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    write_atomic(dir, &path, content)
}

fn open_regular_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "bundled package path is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(unix)]
fn set_private_file_mode(file: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_file_mode(_file: &File) -> io::Result<()> {
    Ok(())
}

fn write_atomic(dir: &Path, target: &Path, content: &str) -> io::Result<()> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::other(format!("invalid bundled file path: {}", target.display()))
        })?;
    let (temp_path, file) = create_temp_file(dir, name)?;
    let result = finish_temp_file(dir, &temp_path, target, file, content);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn create_temp_file(dir: &Path, target_name: &str) -> io::Result<(PathBuf, File)> {
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = dir.join(format!(
            ".{target_name}.tmp-{}-{counter}",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "failed to create a unique temporary file in {}",
        dir.display()
    )))
}

fn finish_temp_file(
    dir: &Path,
    temp_path: &Path,
    target: &Path,
    mut file: File,
    content: &str,
) -> io::Result<()> {
    file.write_all(content.as_bytes())?;
    file.flush()?;
    file.sync_all()?;
    set_private_file_mode(&file)?;
    drop(file);
    replace_file(temp_path, target)?;
    sync_directory(dir);
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(temp_path: &Path, target: &Path) -> io::Result<()> {
    fs::rename(temp_path, target)
}

#[cfg(windows)]
fn replace_file(temp_path: &Path, target: &Path) -> io::Result<()> {
    match fs::rename(temp_path, target) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            ) =>
        {
            match fs::symlink_metadata(target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(io::Error::other(format!(
                        "bundled package file must not be a symbolic link: {}",
                        target.display()
                    )));
                }
                Ok(meta) if !meta.is_file() => {
                    return Err(io::Error::other(format!(
                        "bundled package path is not a regular file: {}",
                        target.display()
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            fs::remove_file(target)?;
            fs::rename(temp_path, target)
        }
        Err(error) => Err(error),
    }
}

fn sync_directory(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)
        {
            let _ = file.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}
