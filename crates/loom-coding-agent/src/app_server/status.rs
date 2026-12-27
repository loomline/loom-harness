//! Compact workspace path and git status labels for the coding-agent footer.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default character budget for the workspace path segment in the footer.
pub(crate) const MAX_WORKSPACE_LABEL_CHARS: usize = 32;

const MAX_BRANCH_CHARS: usize = 24;
const GIT_CACHE_TTL: Duration = Duration::from_secs(2);

/// Cached git status lookup so repeated snapshot/info calls do not spawn a
/// `git` subprocess on every render or event.
#[derive(Debug, Default)]
pub(crate) struct FooterStatusCache {
    git: Mutex<Option<(PathBuf, Instant, Option<String>)>>,
}

impl FooterStatusCache {
    pub(crate) fn git_label(&self, workspace: &Path) -> Option<String> {
        let now = Instant::now();
        {
            let guard = self.git.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_path, fetched_at, label)) = guard.as_ref()
                && cached_path == workspace
                && now.duration_since(*fetched_at) < GIT_CACHE_TTL
            {
                return label.clone();
            }
        }
        let label = read_git_status_label(workspace);
        let mut guard = self.git.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((workspace.to_path_buf(), now, label.clone()));
        label
    }
}

/// Format a workspace directory for a compact footer, keeping the trailing
/// project name visible as width shrinks:
///
/// 1. Replace `home` prefix with `~`.
/// 2. If it fits within `max_chars`, return the `~`-shortened path verbatim.
/// 3. Otherwise fish-abbreviate parent directories to their first character,
///    preserving the trailing directory name.
/// 4. If still too long, return the basename alone.
/// 5. If the basename itself exceeds `max_chars`, keep its trailing characters
///    with a leading ellipsis (`…`).
pub(crate) fn format_workspace_label(
    workspace: &Path,
    home: Option<&Path>,
    max_chars: usize,
) -> String {
    let (prefix, segments) = split_display_path(workspace, home);
    if segments.is_empty() {
        return if prefix.is_empty() {
            ".".to_string()
        } else {
            prefix
        };
    }

    let full = join_display_path(&prefix, &segments);
    if char_len(&full) <= max_chars {
        return full;
    }

    if segments.len() >= 2 {
        let abbreviated: Vec<String> = segments
            .iter()
            .enumerate()
            .map(|(index, segment)| {
                if index + 1 == segments.len() {
                    segment.clone()
                } else {
                    first_char(segment)
                }
            })
            .collect();
        let fish = join_display_path(&prefix, &abbreviated);
        if char_len(&fish) <= max_chars {
            return fish;
        }
    }

    let basename = segments.last().map(String::as_str).unwrap_or(".");
    if char_len(basename) <= max_chars {
        return basename.to_string();
    }

    tail_ellipsis(basename, max_chars)
}

fn split_display_path(workspace: &Path, home: Option<&Path>) -> (String, Vec<String>) {
    if let Some(home) = home
        && let Ok(relative) = workspace.strip_prefix(home)
    {
        let segments = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        return ("~".to_string(), segments);
    }

    let mut prefix = String::new();
    let mut segments = Vec::new();
    for component in workspace.components() {
        match component {
            Component::Prefix(p) => prefix.push_str(&p.as_os_str().to_string_lossy()),
            Component::RootDir => {
                if prefix.is_empty() {
                    prefix.push('/');
                } else {
                    prefix.push(std::path::MAIN_SEPARATOR);
                }
            }
            Component::Normal(part) => segments.push(part.to_string_lossy().into_owned()),
            Component::CurDir | Component::ParentDir => {}
        }
    }
    (prefix, segments)
}

fn join_display_path(prefix: &str, segments: &[String]) -> String {
    if segments.is_empty() {
        return prefix.to_string();
    }
    let body = segments.join("/");
    match prefix {
        "" => body,
        "/" => format!("/{body}"),
        "~" => format!("~/{body}"),
        other => format!("{other}{body}"),
    }
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn first_char(text: &str) -> String {
    text.chars()
        .next()
        .map(|ch| ch.to_string())
        .unwrap_or_default()
}

fn head_ellipsis(text: &str, max_chars: usize) -> String {
    if char_len(text) <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn tail_ellipsis(text: &str, max_chars: usize) -> String {
    if char_len(text) <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let keep = chars.len().saturating_sub(max_chars - 1);
    let mut out = String::from("…");
    out.extend(&chars[keep..]);
    out
}

fn read_git_status_label(workspace: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["status", "--porcelain=v2", "--branch"])
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_git_status_porcelain_v2(&stdout)
}

/// Parse `git status --porcelain=v2 --branch` output into a compact footer
/// string such as `main* ↑1` or `@a1b2c3d`.
pub(crate) fn parse_git_status_porcelain_v2(output: &str) -> Option<String> {
    let mut branch: Option<String> = None;
    let mut oid: Option<String> = None;
    let mut ahead: u64 = 0;
    let mut behind: u64 = 0;
    let mut dirty = false;

    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            let trimmed = rest.trim();
            if trimmed != "(detached)" && !trimmed.is_empty() {
                branch = Some(trimmed.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.oid ") {
            let trimmed = rest.trim();
            if trimmed != "(initial)" && !trimmed.is_empty() {
                oid = Some(trimmed.chars().take(7).collect());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for part in rest.split_whitespace() {
                if let Some(value) = part.strip_prefix('+') {
                    ahead = value.parse().unwrap_or(0);
                } else if let Some(value) = part.strip_prefix('-') {
                    behind = value.parse().unwrap_or(0);
                }
            }
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            dirty = true;
        }
    }

    let mut label = if let Some(name) = branch {
        head_ellipsis(&name, MAX_BRANCH_CHARS)
    } else {
        let short = oid?;
        format!("@{short}")
    };

    if dirty {
        label.push('*');
    }
    if ahead > 0 {
        label.push_str(&format!(" ↑{ahead}"));
    }
    if behind > 0 {
        label.push_str(&format!(" ↓{behind}"));
    }
    Some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_label_shortens_progressively_with_fish_style() {
        let home = Path::new("/Users/nic");
        let path = Path::new("/Users/nic/workspace/deep/projects/loom-harness");

        assert_eq!(
            format_workspace_label(path, Some(home), 60),
            "~/workspace/deep/projects/loom-harness"
        );
        assert_eq!(
            format_workspace_label(path, Some(home), 24),
            "~/w/d/p/loom-harness"
        );
        assert_eq!(format_workspace_label(path, Some(home), 14), "loom-harness");
        assert_eq!(format_workspace_label(path, Some(home), 8), "…harness");
    }

    #[test]
    fn workspace_label_handles_home_and_non_home_paths() {
        let home = Path::new("/Users/nic");
        assert_eq!(format_workspace_label(home, Some(home), 32), "~");
        assert_eq!(
            format_workspace_label(Path::new("/opt/services/api"), Some(home), 32),
            "/opt/services/api"
        );
        assert_eq!(
            format_workspace_label(Path::new("/opt/very-long-directory/api"), Some(home), 16),
            "/o/v/api"
        );
    }

    #[test]
    fn parse_git_status_formats_branch_dirty_and_divergence() {
        let out = "\
# branch.oid 0123456789abcdef\n\
# branch.head feat/tui\n\
# branch.ab +2 -1\n\
1 .M N... 100644 100644 100644 abc def src/lib.rs\n";
        assert_eq!(
            parse_git_status_porcelain_v2(out).as_deref(),
            Some("feat/tui* ↑2 ↓1")
        );
    }

    #[test]
    fn parse_git_status_formats_detached_head_and_clean_branch() {
        let detached = "\
# branch.oid deadbeef1234\n\
# branch.head (detached)\n";
        assert_eq!(
            parse_git_status_porcelain_v2(detached).as_deref(),
            Some("@deadbee")
        );

        let clean = "\
# branch.oid 0123456789abcdef\n\
# branch.head main\n\
# branch.ab +0 -0\n";
        assert_eq!(
            parse_git_status_porcelain_v2(clean).as_deref(),
            Some("main")
        );
    }
}
