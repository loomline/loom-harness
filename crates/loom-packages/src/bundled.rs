//! Safe atomic materialization of embedded or bundled packages.
//!
//! Files are written below a caller-supplied parent directory at
//! `<parent_dir>/<name>/<version>` using private permissions on Unix,
//! refusing symbolic links at every path component. New version directories
//! are populated in a sibling staging directory and renamed atomically into
//! place; existing version directories are verified byte-for-byte and
//! repaired atomically if any regular file differs or is missing.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use loom_core::{ErrorKind, LoomError};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Materializes `files` under `<parent_dir>/<name>/<version>` and returns the
/// version directory path.
///
/// Every component from `parent_dir` down to each target file is validated via
/// `symlink_metadata` (and opened with `O_NOFOLLOW` on Unix) so symlinks are
/// always rejected. Calling this repeatedly with identical inputs is
/// idempotent.
pub fn materialize_bundled_package(
    parent_dir: &Path,
    name: &str,
    version: &str,
    files: &[(&str, &[u8])],
) -> Result<PathBuf, LoomError> {
    validate_segment("package name", name)?;
    validate_segment("package version", version)?;
    for (relative, _) in files {
        validate_relative_file_path(relative)?;
    }

    ensure_root_dir(parent_dir)
        .map_err(|error| io_loom_error("prepare bundled root", parent_dir, error))?;
    let package_dir = ensure_private_dir(parent_dir, name)
        .map_err(|error| io_loom_error("prepare bundled package directory", parent_dir, error))?;
    let version_dir = package_dir.join(version);

    match fs::symlink_metadata(&version_dir) {
        Ok(meta) => {
            validate_directory(&version_dir, &meta)
                .map_err(|error| LoomError::new(ErrorKind::InvalidRequest, error.to_string()))?;
            set_private_dir_mode(&version_dir).map_err(|error| {
                io_loom_error("secure bundled version directory", &version_dir, error)
            })?;
            reconcile_files(&version_dir, files)?;
            Ok(version_dir)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let staging = create_staging_dir(&package_dir).map_err(|error| {
                io_loom_error("create bundled staging directory", &package_dir, error)
            })?;
            let write_result = write_all_files(&staging, files);
            if let Err(error) = write_result {
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
            match fs::rename(&staging, &version_dir) {
                Ok(()) => {
                    sync_directory(&package_dir);
                    Ok(version_dir)
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    let _ = fs::remove_dir_all(&staging);
                    let meta = fs::symlink_metadata(&version_dir).map_err(|meta_error| {
                        io_loom_error(
                            "inspect bundled version directory",
                            &version_dir,
                            meta_error,
                        )
                    })?;
                    validate_directory(&version_dir, &meta).map_err(|val_error| {
                        LoomError::new(ErrorKind::InvalidRequest, val_error.to_string())
                    })?;
                    reconcile_files(&version_dir, files)?;
                    Ok(version_dir)
                }
                Err(error) => {
                    let _ = fs::remove_dir_all(&staging);
                    Err(io_loom_error(
                        "commit bundled version directory",
                        &version_dir,
                        error,
                    ))
                }
            }
        }
        Err(error) => Err(io_loom_error(
            "inspect bundled version directory",
            &version_dir,
            error,
        )),
    }
}

fn validate_segment(label: &str, value: &str) -> Result<(), LoomError> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', '\0'])
        || value.chars().any(char::is_control)
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid bundled {label} `{value}`"),
        ));
    }
    Ok(())
}

fn validate_relative_file_path(relative: &str) -> Result<(), LoomError> {
    if relative.is_empty() || relative.contains('\0') || relative.chars().any(char::is_control) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid bundled file path `{relative}`"),
        ));
    }
    let path = Path::new(relative);
    let mut saw_component = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => saw_component = true,
            _ => {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("bundled file path `{relative}` must be strictly relative"),
                ));
            }
        }
    }
    if !saw_component {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("bundled file path `{relative}` must name a file"),
        ));
    }
    Ok(())
}

fn io_loom_error(context: &str, path: &Path, error: io::Error) -> LoomError {
    let kind = match error.kind() {
        io::ErrorKind::NotFound => ErrorKind::NotFound,
        io::ErrorKind::PermissionDenied => ErrorKind::Permission,
        _ => ErrorKind::Internal,
    };
    LoomError::new(kind, format!("{context} `{}`: {error}", path.display()))
}

fn ensure_root_dir(root: &Path) -> io::Result<()> {
    match fs::symlink_metadata(root) {
        Ok(meta) => validate_directory(root, &meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(root)?;
            let meta = fs::symlink_metadata(root)?;
            validate_directory(root, &meta)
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

fn create_staging_dir(parent: &Path) -> io::Result<PathBuf> {
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".staging-{}-{counter}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => {
                set_private_dir_mode(&path)?;
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "failed to create a unique staging directory in {}",
        parent.display()
    )))
}

fn write_all_files(root: &Path, files: &[(&str, &[u8])]) -> Result<(), LoomError> {
    for (relative, content) in files {
        let (dir, file_name) = ensure_parent_dirs(root, relative)?;
        let target = dir.join(file_name);
        write_atomic(&dir, &target, content)
            .map_err(|error| io_loom_error("write bundled file", &target, error))?;
    }
    Ok(())
}

fn reconcile_files(root: &Path, files: &[(&str, &[u8])]) -> Result<(), LoomError> {
    for (relative, content) in files {
        let (dir, file_name) = ensure_parent_dirs(root, relative)?;
        let target = dir.join(file_name);
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "bundled package file must not be a symbolic link: {}",
                            target.display()
                        ),
                    ));
                }
                if !meta.is_file() {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "bundled package path is not a regular file: {}",
                            target.display()
                        ),
                    ));
                }
                let file = open_regular_file(&target)
                    .map_err(|error| io_loom_error("read bundled file", &target, error))?;
                let mut existing = Vec::with_capacity(content.len() + 1);
                (&file)
                    .take(content.len() as u64 + 1)
                    .read_to_end(&mut existing)
                    .map_err(|error| io_loom_error("read bundled file", &target, error))?;
                if existing == *content {
                    set_private_file_mode(&file)
                        .map_err(|error| io_loom_error("secure bundled file", &target, error))?;
                    continue;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_loom_error("inspect bundled file", &target, error)),
        }
        write_atomic(&dir, &target, content)
            .map_err(|error| io_loom_error("replace bundled file", &target, error))?;
    }
    Ok(())
}

fn ensure_parent_dirs<'a>(root: &Path, relative: &'a str) -> Result<(PathBuf, &'a str), LoomError> {
    let path = Path::new(relative);
    let mut current = root.to_path_buf();
    let mut components = path.components().peekable();
    let mut last_name: Option<&'a str> = None;
    while let Some(component) = components.next() {
        let Component::Normal(segment) = component else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("bundled file path `{relative}` must be strictly relative"),
            ));
        };
        let segment_str = segment.to_str().ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("bundled file path `{relative}` is not valid UTF-8"),
            )
        })?;
        if components.peek().is_none() {
            last_name = Some(segment_str);
        } else {
            current = ensure_private_dir(&current, segment_str)
                .map_err(|error| io_loom_error("prepare bundled subdirectory", &current, error))?;
        }
    }
    let file_name = last_name.ok_or_else(|| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("bundled file path `{relative}` must name a file"),
        )
    })?;
    Ok((current, file_name))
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

fn write_atomic(dir: &Path, target: &Path, content: &[u8]) -> io::Result<()> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::other(format!("invalid bundled file path: {}", target.display()))
        })?;
    let (temp_path, mut file) = create_temp_file(dir, name)?;
    let result = (|| -> io::Result<()> {
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        set_private_file_mode(&file)?;
        drop(file);
        replace_file(&temp_path, target)?;
        sync_directory(dir);
        Ok(())
    })();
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

#[cfg(unix)]
fn set_private_file_mode(file: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_file_mode(_file: &File) -> io::Result<()> {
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
