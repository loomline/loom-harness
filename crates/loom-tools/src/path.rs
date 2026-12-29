use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Lexically normalize a path without touching the filesystem.
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Check whether `path` is lexically contained within `root` without touching
/// the host filesystem. When `root` normalizes to an empty relative path
/// (such as `"."` or `"./"`), reject any target that climbs above the root
/// (`..`) or switches to an absolute/prefixed path.
pub(crate) fn lexical_within_root(path: &Path, root: &Path) -> bool {
    let lex_root = normalize_lexical(root);
    let lex_target = normalize_lexical(path);
    if lex_root.as_os_str().is_empty() {
        return !matches!(
            lex_target.components().next(),
            Some(Component::ParentDir | Component::RootDir | Component::Prefix(_))
        );
    }
    lex_target.starts_with(&lex_root)
}

/// Resolve symlinks along `path`, canonicalizing the deepest existing ancestor
/// and appending any non-existent suffix segments.
fn resolve_with_symlinks(path: &Path) -> PathBuf {
    const MAX_HOPS: usize = 40;
    fn inner(path: &Path, remaining: usize) -> PathBuf {
        if remaining == 0 {
            return normalize_lexical(path);
        }
        if let Ok(canon) = fs::canonicalize(path) {
            return canon;
        }
        let mut current = path.to_path_buf();
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if let Ok(canon) = fs::canonicalize(&current) {
                let mut resolved = canon;
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return normalize_lexical(&resolved);
            }
            if let Ok(meta) = fs::symlink_metadata(&current)
                && meta.file_type().is_symlink()
                && let Ok(target) = fs::read_link(&current)
            {
                let mut combined = if target.is_absolute() {
                    target
                } else if let Some(parent) = current.parent() {
                    parent.join(target)
                } else {
                    target
                };
                for part in suffix.into_iter().rev() {
                    combined.push(part);
                }
                return inner(&combined, remaining - 1);
            }
            let Some(name) = current.file_name().map(|n| n.to_os_string()) else {
                break;
            };
            let Some(parent) = current.parent() else {
                break;
            };
            if parent == current {
                break;
            }
            suffix.push(name);
            current = parent.to_path_buf();
        }
        normalize_lexical(path)
    }
    inner(path, MAX_HOPS)
}

/// Write-time symlink verification executed immediately before mutating a file:
///
/// 1. Refuses any target path that is itself a symlink.
/// 2. Refuses any target that escapes `root` via a symlinked ancestor when the
///    lexical path lies within `root` (or unconditionally when
///    `confine_to_workspace` is true).
///
/// Explicit absolute writes whose lexical path is already outside `root` are
/// permitted when `confine_to_workspace` is false (policy enforces those).
pub fn verify_write_target(
    root: &Path,
    display_path: &str,
    full_path: &Path,
    confine_to_workspace: bool,
) -> Result<(), String> {
    if fs::symlink_metadata(full_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "refusing to write to symlink target {display_path}"
        ));
    }
    let abs_root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(root))
            .unwrap_or_else(|_| root.to_path_buf())
    };
    let abs_target = if full_path.is_absolute() {
        full_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(full_path))
            .unwrap_or_else(|_| full_path.to_path_buf())
    };
    let lexical_root = normalize_lexical(&abs_root);
    let lexical_target = normalize_lexical(&abs_target);
    let should_check_containment =
        confine_to_workspace || lexical_target.starts_with(&lexical_root);
    if should_check_containment {
        let canon_root = resolve_with_symlinks(&abs_root);
        let canon_target = resolve_with_symlinks(&abs_target);
        if !canon_target.starts_with(&canon_root) {
            return Err(format!(
                "refusing to write through symlink escaping workspace root: {display_path}"
            ));
        }
    }
    Ok(())
}

/// Verify that `full_path` resolves (following symlinks) within `root`.
pub fn verify_path_in_workspace(
    root: &Path,
    display_path: &str,
    full_path: &Path,
) -> Result<(), String> {
    let abs_root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(root))
            .unwrap_or_else(|_| root.to_path_buf())
    };
    let abs_target = if full_path.is_absolute() {
        full_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(full_path))
            .unwrap_or_else(|_| full_path.to_path_buf())
    };
    let canon_root = resolve_with_symlinks(&abs_root);
    let canon_target = resolve_with_symlinks(&abs_target);
    if !canon_target.starts_with(&canon_root) {
        return Err(format!(
            "refusing to read outside workspace root: {display_path}"
        ));
    }
    Ok(())
}

/// Resolve a user-supplied path: relative paths join `root`, absolute paths
/// are used as-is.
pub fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    }
}

/// Render a path relative to the workspace root when it lies under it, else
/// display it as-is.
pub fn display_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// Truncate UTF-8 text to at most `max_bytes` without splitting a scalar value.
pub fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

/// Atomically write `bytes` to `target` via a unique sibling temporary file,
/// preserving existing file permissions, flushing to disk, and renaming into
/// place. Cleans up the temporary file on any error before rename succeeds.
pub fn atomic_write_file(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| std::borrow::Cow::Borrowed("file"));
    let existing_perms = fs::metadata(target).ok().map(|meta| meta.permissions());

    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if let Some(perms) = existing_perms {
            fs::set_permissions(&tmp_path, perms)?;
        }
        fs::rename(&tmp_path, target)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}
