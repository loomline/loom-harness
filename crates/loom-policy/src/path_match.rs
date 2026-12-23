use std::path::{Component, Path, PathBuf};

use crate::glob::{GlobMode, glob_match};

/// Default authority-bearing path patterns that ordinary `Allow` rules and
/// `accept-edits` mode never pre-approve for mutating calls.
pub const DEFAULT_PROTECTED_PATH_PATTERNS: &[&str] = &[".git", ".git/**", "**/.git", "**/.git/**"];

const MAX_SYMLINK_HOPS: usize = 40;

pub(crate) fn is_absolute_normalized_path(raw: &str) -> bool {
    raw.starts_with('/')
        || (raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':')
}

/// Lexically normalize a path before glob matching so duplicate separators,
/// `.` segments, and `..` segments cannot dodge deny rules or escape allow
/// globs (`src/../secrets/key` normalizes to `secrets/key`).
/// Backslashes are preserved because glob patterns use `\` to escape
/// metacharacters (`\*`, `\?`, `\\`).
pub(crate) fn normalize_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => match segments.last() {
                Some(last) if *last != ".." => {
                    segments.pop();
                }
                _ if absolute => {}
                _ => segments.push(".."),
            },
            other => segments.push(other),
        }
    }
    if absolute {
        format!("/{}", segments.join("/"))
    } else if segments.is_empty() {
        ".".to_string()
    } else {
        segments.join("/")
    }
}

fn normalize_fs_path(path: &Path) -> String {
    normalize_path(&path.to_string_lossy().replace('\\', "/"))
}

/// Hand-written glob patterns may escape the literal dot as `\./`; normalize it
/// the same way as an unescaped leading `./` so the rule still round-trips.
pub(crate) fn strip_leading_escaped_dot_slash(pattern: &str) -> &str {
    pattern.strip_prefix("\\./").unwrap_or(pattern)
}

/// Normalize a working directory path lexically, resolving relative paths
/// against `workspace_root` when supplied.
pub(crate) fn normalize_workdir_path(raw: &str, workspace_root: Option<&Path>) -> String {
    let raw = raw.replace('\\', "/");
    let raw = raw.as_str();
    if let Some(root) = workspace_root
        && !is_absolute_normalized_path(raw)
    {
        let root_str = root.to_string_lossy().replace('\\', "/");
        let joined = format!("{}/{}", root_str.trim_end_matches('/'), raw);
        return normalize_path(&joined);
    }
    normalize_path(raw)
}

/// Normalize a `PermissionRule.workdir` glob pattern without rooting
/// unanchored wildcards (such as `*` or `**/*`) under `workspace_root`.
pub(crate) fn normalize_workdir_pattern(raw: &str, workspace_root: Option<&Path>) -> String {
    let normalized = raw.replace('\\', "/");
    if normalized == "*" || normalized == "**" || normalized.starts_with("**/") {
        return normalized;
    }
    normalize_workdir_path(&normalized, workspace_root)
}

pub(crate) fn lexical_within(target: &str, root: &str) -> bool {
    if target == root {
        return true;
    }
    if root == "/" {
        return target.starts_with('/');
    }
    target
        .strip_prefix(root)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn normalize_pathbuf(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::ParentDir) | Some(Component::RootDir)
                ) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve symlinks along `path`, including through the deepest existing
/// ancestor for non-existent target files and through dangling symlinks.
/// Bounded to `MAX_SYMLINK_HOPS` to prevent symlink loops.
pub fn resolve_path_with_symlinks(path: &Path) -> PathBuf {
    resolve_with_depth(path, MAX_SYMLINK_HOPS)
}

fn resolve_with_depth(path: &Path, remaining: usize) -> PathBuf {
    if remaining == 0 {
        return normalize_pathbuf(path);
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut current = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&current) {
            let mut resolved = canon;
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return normalize_pathbuf(&resolved);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
            && let Ok(target) = std::fs::read_link(&current)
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
            return resolve_with_depth(&combined, remaining - 1);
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
    normalize_pathbuf(path)
}

/// Join `raw_path` with `workspace_root` when relative.
fn join_with_workspace(raw_path: &str, workspace_root: Option<&Path>) -> PathBuf {
    let p = Path::new(raw_path);
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(root) = workspace_root {
        root.join(p)
    } else {
        p.to_path_buf()
    }
}

/// True when the requested target path itself (not just an ancestor) is a symlink.
pub fn is_target_symlink(raw_path: &str, workspace_root: Option<&Path>) -> bool {
    let full = join_with_workspace(raw_path, workspace_root);
    std::fs::symlink_metadata(&full).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// True when `raw_path` resolves outside `workspace_root` lexically or
/// (after symlink resolution) canonically.
pub(crate) fn is_outside_workspace(raw_path: &str, workspace_root: &Path) -> bool {
    let raw_normalized = raw_path.replace('\\', "/");
    let ws_str = workspace_root.to_string_lossy().replace('\\', "/");
    let lexical_ws = normalize_path(&ws_str);
    let lexical_target = normalize_workdir_path(&raw_normalized, Some(workspace_root));
    if !lexical_within(&lexical_target, &lexical_ws) {
        return true;
    }
    let joined = join_with_workspace(raw_path, Some(workspace_root));
    let canon_ws = resolve_path_with_symlinks(workspace_root);
    let canon_target = resolve_path_with_symlinks(&joined);
    if canon_ws.is_absolute() && canon_target.is_absolute() {
        let canon_ws_str = normalize_fs_path(&canon_ws);
        let canon_target_str = normalize_fs_path(&canon_target);
        if !lexical_within(&canon_target_str, &canon_ws_str) {
            return true;
        }
    }
    false
}

/// Compute `(requested_normalized, resolved_for_matching)` for a path argument.
///
/// When `workspace_root` is supplied and the symlink-resolved target stays
/// inside the canonical workspace root, `resolved_for_matching` is relativized
/// against the workspace root (for relative requests) so relative glob rules
/// like `src/**` or `secrets/**` continue to match. Targets that escape the
/// workspace via symlinks remain absolute so relative `Allow` rules reject them
/// and absolute `Deny` rules catch them.
pub(crate) fn resolve_request_paths(
    raw_path: &str,
    workspace_root: Option<&Path>,
) -> (String, String) {
    let requested = normalize_path(raw_path);
    let Some(ws) = workspace_root else {
        // Without a workspace root, only resolve absolute paths directly so
        // relative test paths that happen to share a name with repo files are
        // not rewritten to host-specific absolute paths.
        if is_absolute_normalized_path(&requested) {
            let resolved = resolve_path_with_symlinks(Path::new(raw_path));
            return (requested, normalize_fs_path(&resolved));
        }
        return (requested.clone(), requested);
    };
    let joined = join_with_workspace(raw_path, Some(ws));
    let canon_ws = resolve_path_with_symlinks(ws);
    let canon_target = resolve_path_with_symlinks(&joined);
    let canon_ws_str = normalize_fs_path(&canon_ws);
    let canon_target_str = normalize_fs_path(&canon_target);
    if lexical_within(&canon_target_str, &canon_ws_str) {
        if let Some(rel) = relativize(&canon_target_str, &canon_ws_str)
            && !is_absolute_normalized_path(&requested)
        {
            return (requested, rel);
        }
        return (requested, canon_target_str);
    }
    (requested, canon_target_str)
}

fn relativize(target: &str, root: &str) -> Option<String> {
    if target == root {
        return Some(".".to_string());
    }
    let rest = if root == "/" {
        target.strip_prefix('/')?
    } else {
        target.strip_prefix(root)?.strip_prefix('/')?
    };
    Some(rest.to_string())
}

/// Match a path glob rule against both requested and symlink-resolved forms.
///
/// - `match_all = true` (used for `Allow`): BOTH requested and resolved must match.
/// - `match_all = false` (used for `Deny`/`Ask`): EITHER requested OR resolved matches.
pub(crate) fn path_matches_rule(
    raw_pattern: &str,
    raw_path: &str,
    workspace_root: Option<&Path>,
    match_all: bool,
) -> bool {
    let pattern = normalize_path(strip_leading_escaped_dot_slash(raw_pattern));
    let (requested, resolved) = resolve_request_paths(raw_path, workspace_root);
    let req_match = glob_match(&pattern, &requested, GlobMode::Path);
    let res_match = glob_match(&pattern, &resolved, GlobMode::Path);
    if match_all {
        req_match && res_match
    } else {
        if req_match || res_match {
            return true;
        }
        // Also check the canonical absolute path against absolute deny/ask
        // patterns (e.g. `/outside/**` or `/ws/secrets/**`) and relativized
        // path against relative patterns when the request itself was absolute.
        if let Some(ws) = workspace_root {
            let joined = join_with_workspace(raw_path, Some(ws));
            let canon_target = normalize_fs_path(&resolve_path_with_symlinks(&joined));
            if glob_match(&pattern, &canon_target, GlobMode::Path) {
                return true;
            }
            let canon_ws = normalize_fs_path(&resolve_path_with_symlinks(ws));
            if let Some(rel) = relativize(&canon_target, &canon_ws)
                && glob_match(&pattern, &rel, GlobMode::Path)
            {
                return true;
            }
            let lexical_ws = normalize_fs_path(ws);
            let lexical_full = normalize_workdir_path(raw_path, Some(ws));
            if let Some(rel) = relativize(&lexical_full, &lexical_ws)
                && glob_match(&pattern, &rel, GlobMode::Path)
            {
                return true;
            }
        }
        false
    }
}

/// True when `raw_path` (either requested or symlink-resolved) matches any
/// default or host-configured protected authority-bearing path pattern.
pub fn is_protected_path(
    raw_path: &str,
    workspace_root: Option<&Path>,
    extra_patterns: &[String],
) -> bool {
    DEFAULT_PROTECTED_PATH_PATTERNS
        .iter()
        .copied()
        .chain(extra_patterns.iter().map(String::as_str))
        .any(|pattern| path_matches_rule(pattern, raw_path, workspace_root, false))
}
