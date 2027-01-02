//! Shared hardened regular-file opening and bounded reading helpers.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// Open `path` for reading without following a leaf symlink and verify via the
/// opened descriptor's metadata that it refers to a regular file.
///
/// On Unix, sets `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` so symlink swaps are
/// rejected atomically and FIFO swaps cannot block before `is_file()` runs.
pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "symbolic links are not allowed",
            ));
        }
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok(file)
}

/// Returns `true` when `err` indicates a leaf symlink rejection from
/// `O_NOFOLLOW` on Unix.
pub(crate) fn is_symlink_open_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(libc::ELOOP) {
            return true;
        }
    }
    let _ = err;
    false
}

/// Read a UTF-8 regular file without following symlinks, capping the read at
/// `max_bytes` so oversized files cannot cause unbounded allocation.
pub(crate) fn read_bounded_regular_file_to_string(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    let file = open_regular_nofollow(path).map_err(|err| {
        if is_symlink_open_error(&err) {
            "symbolic links are not allowed in resource directories".to_string()
        } else {
            format!("failed to read file: {err}")
        }
    })?;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read file: {err}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "{label} file exceeds maximum size of {max_bytes} bytes"
        ));
    }
    String::from_utf8(bytes).map_err(|err| format!("failed to read file: {err}"))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn open_regular_nofollow_rejects_symlink_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "secret").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();

        let err = open_regular_nofollow(&link).unwrap_err();
        assert!(is_symlink_open_error(&err), "expected ELOOP, got: {err:?}");
        assert!(open_regular_nofollow(dir.path()).is_err());

        let text = read_bounded_regular_file_to_string(&link, 16, "template").unwrap_err();
        assert!(text.contains("symbolic links are not allowed"), "{text}");

        let ok = read_bounded_regular_file_to_string(&target, 16, "template").unwrap();
        assert_eq!(ok, "secret");
        let too_big = read_bounded_regular_file_to_string(&target, 3, "template").unwrap_err();
        assert!(too_big.contains("exceeds maximum size"), "{too_big}");
    }
}
