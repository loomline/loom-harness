use std::collections::VecDeque;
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

/// Error returned when [`try_resolve_path_with_symlinks`] cannot safely finish
/// resolving a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathResolveError {
    SymlinkLoop,
}

impl std::fmt::Display for PathResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SymlinkLoop => write!(f, "symlink resolution exceeded {MAX_SYMLINK_HOPS} hops"),
        }
    }
}

impl std::error::Error for PathResolveError {}

enum OwnedComponent {
    Prefix(std::ffi::OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(std::ffi::OsString),
}

impl From<Component<'_>> for OwnedComponent {
    fn from(comp: Component<'_>) -> Self {
        match comp {
            Component::Prefix(p) => Self::Prefix(p.as_os_str().to_os_string()),
            Component::RootDir => Self::RootDir,
            Component::CurDir => Self::CurDir,
            Component::ParentDir => Self::ParentDir,
            Component::Normal(n) => Self::Normal(n.to_os_string()),
        }
    }
}

fn push_components_front(queue: &mut VecDeque<OwnedComponent>, path: &Path) {
    for comp in path.components().rev() {
        queue.push_front(OwnedComponent::from(comp));
    }
}

/// Resolve symlinks along `path` left-to-right, including through non-existent
/// suffixes, dangling symlinks, and trailing `..` segments. Bounded to
/// `MAX_SYMLINK_HOPS` so symlink loops fail closed with
/// [`PathResolveError::SymlinkLoop`].
pub fn try_resolve_path_with_symlinks(path: &Path) -> Result<PathBuf, PathResolveError> {
    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<OwnedComponent> = VecDeque::new();
    push_components_front(&mut queue, path);
    let mut remaining_hops = MAX_SYMLINK_HOPS;

    while let Some(comp) = queue.pop_front() {
        match comp {
            OwnedComponent::Prefix(prefix) => resolved.push(prefix),
            OwnedComponent::RootDir => resolved.push(Component::RootDir.as_os_str()),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                if matches!(
                    resolved.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    resolved.pop();
                } else if !resolved.has_root() {
                    resolved.push(Component::ParentDir.as_os_str());
                }
            }
            OwnedComponent::Normal(seg) => {
                resolved.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&resolved)
                    && meta.file_type().is_symlink()
                {
                    if remaining_hops == 0 {
                        return Err(PathResolveError::SymlinkLoop);
                    }
                    remaining_hops -= 1;
                    if let Ok(target) = std::fs::read_link(&resolved) {
                        if target.is_absolute() {
                            resolved = PathBuf::new();
                        } else {
                            resolved.pop();
                        }
                        push_components_front(&mut queue, &target);
                    }
                }
            }
        }
    }
    Ok(resolved)
}

/// Resolve symlinks along `path`, including through the deepest existing
/// ancestor for non-existent target files and through dangling symlinks.
/// Bounded to `MAX_SYMLINK_HOPS` to prevent symlink loops.
///
/// Security checks should prefer [`try_resolve_path_with_symlinks`] and fail
/// closed on error.
pub fn resolve_path_with_symlinks(path: &Path) -> PathBuf {
    try_resolve_path_with_symlinks(path).unwrap_or_else(|_| normalize_pathbuf(path))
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
    // Absolutize relative roots and targets before symlink resolution so a
    // relative workspace root compared against an absolute symlink target
    // never skips the containment check.
    let abs_ws = if workspace_root.is_absolute() {
        workspace_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(workspace_root))
            .unwrap_or_else(|_| workspace_root.to_path_buf())
    };
    let abs_target = if joined.is_absolute() {
        joined
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&joined))
            .unwrap_or(joined)
    };
    let Ok(canon_ws) = try_resolve_path_with_symlinks(&abs_ws) else {
        return true;
    };
    let Ok(canon_target) = try_resolve_path_with_symlinks(&abs_target) else {
        return true;
    };
    if canon_ws.is_absolute() != canon_target.is_absolute() {
        return true;
    }
    let canon_ws_str = normalize_fs_path(&canon_ws);
    let canon_target_str = normalize_fs_path(&canon_target);
    if !lexical_within(&canon_target_str, &canon_ws_str) {
        return true;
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
) -> Result<(String, String), PathResolveError> {
    let requested = normalize_path(raw_path);
    let Some(ws) = workspace_root else {
        // Without a workspace root, only resolve absolute paths directly so
        // relative test paths that happen to share a name with repo files are
        // not rewritten to host-specific absolute paths.
        if is_absolute_normalized_path(&requested) {
            let resolved = try_resolve_path_with_symlinks(Path::new(raw_path))?;
            return Ok((requested, normalize_fs_path(&resolved)));
        }
        return Ok((requested.clone(), requested));
    };
    let joined = join_with_workspace(raw_path, Some(ws));
    let canon_ws = try_resolve_path_with_symlinks(ws)?;
    let canon_target = try_resolve_path_with_symlinks(&joined)?;
    let canon_ws_str = normalize_fs_path(&canon_ws);
    let canon_target_str = normalize_fs_path(&canon_target);
    if lexical_within(&canon_target_str, &canon_ws_str) {
        if let Some(rel) = relativize(&canon_target_str, &canon_ws_str)
            && !is_absolute_normalized_path(&requested)
        {
            return Ok((requested, rel));
        }
        return Ok((requested, canon_target_str));
    }
    Ok((requested, canon_target_str))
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

fn canonicalize_pattern_prefix(pattern: &str) -> Option<String> {
    let first_meta = pattern.find(['*', '?', '[', '\\']);
    let (prefix, suffix) = match first_meta {
        None => (pattern, ""),
        Some(idx) => {
            let cut = pattern[..idx].rfind('/').map(|pos| pos + 1)?;
            (&pattern[..cut], &pattern[cut..])
        }
    };
    let trimmed_prefix = prefix.trim_end_matches('/');
    if trimmed_prefix.is_empty() {
        return None;
    }
    let resolved_prefix = try_resolve_path_with_symlinks(Path::new(trimmed_prefix)).ok()?;
    let norm_prefix = normalize_fs_path(&resolved_prefix);
    if suffix.is_empty() {
        Some(norm_prefix)
    } else if norm_prefix == "/" {
        Some(format!("/{suffix}"))
    } else {
        Some(format!("{norm_prefix}/{suffix}"))
    }
}

/// Match a `PermissionRule.workdir` glob pattern against both lexically
/// normalized and symlink-resolved forms of `workdir`.
///
/// - `match_all = true` (used for `Allow`): BOTH lexical and resolved must match
///   (symlink resolution failure returns `false`). Relative patterns are rooted
///   against the lexical and canonical `workspace_root` respectively without
///   following symlinks inside the pattern itself.
/// - `match_all = false` (used for `Deny`/`Ask`): EITHER lexical OR resolved
///   matching returns `true` (symlink resolution failure returns `true`).
pub(crate) fn workdir_matches_rule(
    raw_pattern: &str,
    raw_workdir: &str,
    workspace_root: Option<&Path>,
    match_all: bool,
) -> bool {
    let stripped_pattern = strip_leading_escaped_dot_slash(raw_pattern);
    let lex_pattern = normalize_workdir_pattern(stripped_pattern, workspace_root);
    let lex_workdir = normalize_workdir_path(raw_workdir, workspace_root);
    let lex_match = glob_match(&lex_pattern, &lex_workdir, GlobMode::Path);

    let joined = join_with_workspace(raw_workdir, workspace_root);
    let Ok(resolved_path) = try_resolve_path_with_symlinks(&joined) else {
        return !match_all;
    };
    let resolved_workdir = normalize_fs_path(&resolved_path);
    let res_pattern = match workspace_root {
        Some(ws) => {
            let Ok(canon_ws) = try_resolve_path_with_symlinks(ws) else {
                return !match_all;
            };
            normalize_workdir_pattern(stripped_pattern, Some(&canon_ws))
        }
        None => lex_pattern.clone(),
    };
    let res_match = glob_match(&res_pattern, &resolved_workdir, GlobMode::Path);

    if match_all {
        lex_match && res_match
    } else {
        if lex_match || res_match || glob_match(&lex_pattern, &resolved_workdir, GlobMode::Path) {
            return true;
        }
        if let Some(canon_pattern) = canonicalize_pattern_prefix(&lex_pattern)
            && glob_match(&canon_pattern, &resolved_workdir, GlobMode::Path)
        {
            return true;
        }
        false
    }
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
    let Ok((requested, resolved)) = resolve_request_paths(raw_path, workspace_root) else {
        return !match_all;
    };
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
            let Ok(canon_target_path) = try_resolve_path_with_symlinks(&joined) else {
                return true;
            };
            let canon_target = normalize_fs_path(&canon_target_path);
            if glob_match(&pattern, &canon_target, GlobMode::Path) {
                return true;
            }
            let Ok(canon_ws_path) = try_resolve_path_with_symlinks(ws) else {
                return true;
            };
            let canon_ws = normalize_fs_path(&canon_ws_path);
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn try_resolve_catches_symlink_followed_by_nonexistent_parent_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, ws.join("escape")).unwrap();

        let target = ws.join("escape/newdir/sub/../file.txt");
        let resolved = try_resolve_path_with_symlinks(&target).unwrap();
        let canon_outside = std::fs::canonicalize(&outside).unwrap();
        assert_eq!(resolved, canon_outside.join("newdir/file.txt"));
        assert!(is_outside_workspace("escape/newdir/sub/../file.txt", &ws));
        assert!(!path_matches_rule(
            "escape/**",
            "escape/newdir/sub/../file.txt",
            Some(&ws),
            true
        ));
    }

    #[test]
    fn try_resolve_fails_closed_on_symlink_loop() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let loop_a = ws.join("loop_a");
        let loop_b = ws.join("loop_b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();

        assert_eq!(
            try_resolve_path_with_symlinks(&loop_a),
            Err(PathResolveError::SymlinkLoop)
        );
        assert!(is_outside_workspace("loop_a", &ws));
        assert!(!path_matches_rule("loop_a", "loop_a", Some(&ws), true));
        assert!(path_matches_rule("other/**", "loop_a", Some(&ws), false));
        assert!(!workdir_matches_rule("loop_a", "loop_a", Some(&ws), true));
        assert!(workdir_matches_rule("other/**", "loop_a", Some(&ws), false));
    }

    #[test]
    fn try_resolve_preserves_legitimate_relative_parent_under_symlinked_root() {
        let dir = tempfile::tempdir().unwrap();
        let real_root = dir.path().join("real_root");
        let link_root = dir.path().join("link_root");
        std::fs::create_dir_all(real_root.join("a/b")).unwrap();
        symlink(&real_root, &link_root).unwrap();

        let target = link_root.join("a/b/../c.txt");
        let resolved = try_resolve_path_with_symlinks(&target).unwrap();
        let canon_real = std::fs::canonicalize(&real_root).unwrap();
        assert_eq!(resolved, canon_real.join("a/c.txt"));
        assert!(!is_outside_workspace("a/b/../c.txt", &link_root));
        assert!(workdir_matches_rule(
            "a/**",
            "a/b/../b",
            Some(&link_root),
            true
        ));
    }

    fn relative_path_from(base: &Path, target: &Path) -> PathBuf {
        let base_parts: Vec<_> = base.components().collect();
        let target_parts: Vec<_> = target.components().collect();
        let common = base_parts
            .iter()
            .zip(target_parts.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rel = PathBuf::new();
        for _ in common..base_parts.len() {
            rel.push("..");
        }
        for part in &target_parts[common..] {
            rel.push(part.as_os_str());
        }
        rel
    }

    #[test]
    fn is_outside_workspace_catches_symlink_escape_with_relative_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, ws.join("escape")).unwrap();

        let cwd = std::env::current_dir().unwrap();
        let rel_ws = relative_path_from(&cwd, &ws);
        assert!(rel_ws.is_relative());
        assert!(is_outside_workspace("escape/secret.txt", &rel_ws));
        assert!(!is_outside_workspace("inside.txt", &rel_ws));
    }
}
