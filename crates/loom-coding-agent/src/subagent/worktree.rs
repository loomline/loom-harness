use std::path::{Path, PathBuf};
use std::process::Command;

use loom_core::{ErrorKind, LoomError};
use loom_subagent::ChildRunResult;

use crate::config::WorktreeCleanup;

pub(crate) const WORKTREE_DIFF_LIMIT: usize = 4000;

fn git_output(workspace: &Path, args: &[&str]) -> Result<String, LoomError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to run git {}: {error}", args.join(" ")),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("git {} failed: {stderr}", args.join(" ")),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_output_with_index(
    workspace: &Path,
    args: &[&str],
    index: &str,
) -> Result<String, LoomError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .output()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to run git {}: {error}", args.join(" ")),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("git {} failed: {stderr}", args.join(" ")),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) fn worktree_path_for(
    workspace: &Path,
    child_session_id: &str,
) -> Result<PathBuf, LoomError> {
    // `git -C` changes into the workspace before resolving later arguments, so
    // a relative workspace would otherwise make the worktree path relative to
    // the workspace itself instead of the process working directory.
    let workspace = std::path::absolute(workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve workspace path {}: {error}",
                workspace.display()
            ),
        )
    })?;
    Ok(crate::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(child_session_id))
}

pub(crate) fn create_worktree(
    workspace: &Path,
    child_session_id: &str,
) -> Result<PathBuf, LoomError> {
    let workspace = std::path::absolute(workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve workspace path {}: {error}",
                workspace.display()
            ),
        )
    })?;
    let repo_root = git_output(&workspace, &["rev-parse", "--show-toplevel"])?;
    if repo_root.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            "failed to resolve git repository root for worktree",
        ));
    }
    let worktree_path = worktree_path_for(&workspace, child_session_id)?;
    if let Some(parent) = worktree_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!(
                    "failed to create worktree directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .arg("worktree")
        .arg("add")
        .arg("--detach")
        .arg(&worktree_path)
        .arg("HEAD")
        .output()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to run git worktree add: {error}"),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to create git worktree at {}: {stderr}",
                worktree_path.display()
            ),
        ));
    }
    Ok(worktree_path)
}

pub(crate) fn remove_worktree(workspace: &Path, worktree: &Path) -> Result<(), LoomError> {
    let workspace = std::path::absolute(workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve workspace path {}: {error}",
                workspace.display()
            ),
        )
    })?;
    let worktree = std::path::absolute(worktree).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve worktree path {}: {error}",
                worktree.display()
            ),
        )
    })?;
    git_output(
        &workspace,
        &["worktree", "remove", "--force", &worktree.to_string_lossy()],
    )?;
    Ok(())
}

fn write_warning(error: &LoomError) -> String {
    format!("warning: {error}; untracked files may be missing from the diff summary")
}

pub(crate) fn worktree_diff_summary(worktree: &Path) -> Result<String, LoomError> {
    // Stage into a temporary index under the worktree's git directory so
    // untracked files appear in the summary without mutating the real index.
    let git_dir = git_output(worktree, &["rev-parse", "--absolute-git-dir"])?;
    let index_path = PathBuf::from(git_dir.trim()).join("loom-diff-index");
    let _ = std::fs::remove_file(&index_path);
    let index = index_path.to_string_lossy().into_owned();
    let _ = git_output_with_index(worktree, &["read-tree", "HEAD"], &index);
    let add_result = git_output_with_index(worktree, &["add", "-A"], &index);
    let diff_result = match &add_result {
        Ok(_) => git_output_with_index(worktree, &["diff", "--cached", "--stat", "HEAD"], &index),
        Err(_) => git_output(worktree, &["diff", "--stat", "HEAD"]),
    };
    let _ = std::fs::remove_file(&index_path);
    let diff = diff_result?;
    let summary = truncate_diff_summary(diff.trim_end());
    match add_result {
        Ok(_) => Ok(summary),
        Err(error) => {
            let warning = write_warning(&error);
            if summary.is_empty() {
                Ok(warning)
            } else {
                Ok(format!("{warning}\n{summary}"))
            }
        }
    }
}

pub(crate) fn format_worktree_diff(worktree: &Path, diff: &str) -> String {
    if diff.is_empty() {
        format!("worktree: {}", worktree.display())
    } else {
        format!("worktree: {}\n{diff}", worktree.display())
    }
}

pub(crate) fn combine_warning_diff(
    warning: Option<String>,
    diff: Option<String>,
) -> Option<String> {
    match (warning, diff) {
        (Some(warning), Some(diff)) => Some(format!("{warning}\n{diff}")),
        (Some(warning), None) => Some(warning),
        (None, Some(diff)) => Some(diff),
        (None, None) => None,
    }
}

pub(crate) fn truncate_diff_summary(trimmed: &str) -> String {
    if trimmed.len() <= WORKTREE_DIFF_LIMIT {
        return trimmed.to_string();
    }
    let mut end = WORKTREE_DIFF_LIMIT;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... (diff summary truncated)", &trimmed[..end])
}

pub(crate) fn cleanup_warning(
    cleanup: WorktreeCleanup,
    success: bool,
    workspace: &Path,
    worktree: Option<&Path>,
) -> Option<String> {
    let path = worktree?;
    let remove = match cleanup {
        WorktreeCleanup::Keep => false,
        WorktreeCleanup::CleanOnSuccess => success,
        WorktreeCleanup::Clean => true,
    };
    if !remove || !path.exists() {
        return None;
    }
    remove_worktree(workspace, path)
        .err()
        .map(|error| format!("warning: {error}"))
}

pub(crate) fn apply_cleanup_warning(
    result: Result<ChildRunResult, LoomError>,
    warning: Option<String>,
) -> Result<ChildRunResult, LoomError> {
    match (result, warning) {
        (Ok(mut run_result), Some(warning)) => {
            run_result.diff_summary = Some(match run_result.diff_summary.take() {
                Some(diff) => format!("{warning}\n{diff}"),
                None => warning,
            });
            Ok(run_result)
        }
        (Ok(run_result), None) => Ok(run_result),
        (Err(mut error), Some(warning)) => {
            error.message = format!("{warning}; {}", error.message);
            Err(error)
        }
        (Err(error), None) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_diff_summary_caps_bytes_on_char_boundary() {
        // 1500 three-byte characters are under the character limit but over
        // the byte limit.
        let summary = "文".repeat(1500);
        let truncated = truncate_diff_summary(&summary);
        let body = truncated
            .strip_suffix("\n... (diff summary truncated)")
            .expect("truncated summary carries a marker");
        assert!(body.len() <= WORKTREE_DIFF_LIMIT);
        assert!(body.len() > WORKTREE_DIFF_LIMIT - 4);
        assert_eq!(body, "文".repeat(body.len() / 3));
        assert!(std::str::from_utf8(body.as_bytes()).is_ok());
    }

    #[test]
    fn truncate_diff_summary_keeps_short_summary() {
        assert_eq!(truncate_diff_summary("a.txt | 1 +"), "a.txt | 1 +");
    }

    #[test]
    fn cleanup_warning_skips_already_removed_worktree() {
        let workspace = Path::new("/nonexistent/loom-workspace");
        let worktree = PathBuf::from("/nonexistent/loom-worktree");
        assert_eq!(
            cleanup_warning(
                WorktreeCleanup::Clean,
                true,
                workspace,
                Some(worktree.as_path()),
            ),
            None
        );
    }
}
