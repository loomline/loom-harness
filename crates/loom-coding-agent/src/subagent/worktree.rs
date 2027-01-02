use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use loom_core::{ErrorKind, LoomError};

pub(crate) const WORKTREE_DIFF_LIMIT: usize = 4000;

/// Outcome of attempting to land changes from a child git worktree back into
/// its parent workspace without overwriting conflicting edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeLandingOutcome {
    CleanNoChanges,
    Landed {
        files_changed: Vec<String>,
        diff_summary: String,
    },
    Conflict {
        conflicted_files: Vec<String>,
        detail: String,
    },
}

fn git_raw_output(workspace: &Path, args: &[&str]) -> Result<Vec<u8>, LoomError> {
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
    Ok(output.stdout)
}

fn git_output(workspace: &Path, args: &[&str]) -> Result<String, LoomError> {
    Ok(String::from_utf8_lossy(&git_raw_output(workspace, args)?).into_owned())
}

fn git_apply_stdin(workspace: &Path, args: &[&str], patch: &[u8]) -> Result<(), String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to spawn git {}: {error}", args.join(" ")))?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(patch)
    {
        let _ = child.wait();
        return Err(format!(
            "failed to write patch to git {}: {error}",
            args.join(" ")
        ));
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("failed to wait on git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Err(format!("git {} failed", args.join(" ")))
        } else {
            Err(stderr)
        }
    }
}

fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

fn is_safe_relative_path(rel: &str) -> bool {
    let path = Path::new(rel);
    let mut saw_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
}

fn extract_apply_conflict_files(stderr: &str, tracked_files: &[String]) -> Vec<String> {
    let mut found = BTreeSet::new();
    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("error: ") else {
            continue;
        };
        if let Some(after) = rest.strip_prefix("patch failed: ") {
            let candidate = after
                .rsplit_once(':')
                .map(|(path, _line)| path)
                .unwrap_or(after)
                .trim();
            if !candidate.is_empty() {
                found.insert(candidate.to_string());
            }
            continue;
        }
        if let Some(after) = rest.strip_prefix("cannot read the current contents of '")
            && let Some(candidate) = after.strip_suffix('\'')
            && !candidate.is_empty()
        {
            found.insert(candidate.to_string());
            continue;
        }
        for suffix in [
            ": patch does not apply",
            ": No such file or directory",
            ": already exists in working directory",
            ": does not exist in index",
        ] {
            if let Some(candidate) = rest.strip_suffix(suffix) {
                let candidate = candidate.trim();
                if !candidate.is_empty() {
                    found.insert(candidate.to_string());
                }
                break;
            }
        }
    }
    if found.is_empty() {
        found.extend(tracked_files.iter().cloned());
    }
    found.into_iter().collect()
}

fn has_blocking_ancestor(root: &Path, rel: &Path) -> Result<bool, LoomError> {
    let mut current = root.to_path_buf();
    let components: Vec<_> = rel.components().collect();
    if components.len() <= 1 {
        return Ok(false);
    }
    for component in &components[..components.len() - 1] {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(LoomError::new(
                    ErrorKind::ToolError,
                    format!(
                        "failed to inspect parent directory {}: {error}",
                        current.display()
                    ),
                ));
            }
        }
    }
    Ok(false)
}

fn files_identical(src: &Path, dst: &Path) -> Result<bool, LoomError> {
    let src_meta = std::fs::symlink_metadata(src).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!("failed to stat worktree file {}: {error}", src.display()),
        )
    })?;
    let dst_meta = std::fs::symlink_metadata(dst).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!("failed to stat parent file {}: {error}", dst.display()),
        )
    })?;
    if src_meta.file_type().is_symlink() && dst_meta.file_type().is_symlink() {
        let src_target = std::fs::read_link(src).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to read symlink {}: {error}", src.display()),
            )
        })?;
        let dst_target = std::fs::read_link(dst).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to read symlink {}: {error}", dst.display()),
            )
        })?;
        return Ok(src_target == dst_target);
    }
    if !src_meta.is_file() || !dst_meta.is_file() {
        return Ok(false);
    }
    if src_meta.len() != dst_meta.len() {
        return Ok(false);
    }
    let src_bytes = std::fs::read(src).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!("failed to read worktree file {}: {error}", src.display()),
        )
    })?;
    let dst_bytes = std::fs::read(dst).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!("failed to read parent file {}: {error}", dst.display()),
        )
    })?;
    Ok(src_bytes == dst_bytes)
}

fn copy_untracked_file(src: &Path, dst: &Path) -> Result<(), LoomError> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!(
                    "failed to create parent directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    let src_meta = std::fs::symlink_metadata(src).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!("failed to stat worktree file {}: {error}", src.display()),
        )
    })?;
    #[cfg(unix)]
    if src_meta.file_type().is_symlink() {
        let target = std::fs::read_link(src).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to read symlink {}: {error}", src.display()),
            )
        })?;
        std::os::unix::fs::symlink(&target, dst).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to create symlink {}: {error}", dst.display()),
            )
        })?;
        return Ok(());
    }
    let _ = src_meta;
    std::fs::copy(src, dst).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to copy untracked file {} to {}: {error}",
                src.display(),
                dst.display()
            ),
        )
    })?;
    Ok(())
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

#[allow(dead_code)]
pub(crate) fn worktree_path_for(
    workspace: &Path,
    child_session_id: &str,
) -> Result<PathBuf, LoomError> {
    worktree_path_for_config_dir(workspace, None, child_session_id)
}

pub(crate) fn worktree_path_for_config_dir(
    workspace: &Path,
    config_dir: Option<&Path>,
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
    Ok(crate::config::workspace_layout_for(&workspace, config_dir)
        .state_dir()
        .join("worktrees")
        .join(child_session_id))
}

#[allow(dead_code)]
pub(crate) fn create_worktree(
    workspace: &Path,
    child_session_id: &str,
) -> Result<PathBuf, LoomError> {
    create_worktree_with_config_dir(workspace, None, child_session_id)
}

pub(crate) fn create_worktree_with_config_dir(
    workspace: &Path,
    config_dir: Option<&Path>,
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
    let worktree_path = worktree_path_for_config_dir(&workspace, config_dir, child_session_id)?;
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

/// Attempts to apply tracked and untracked changes from `worktree_path` into
/// `parent_workspace` without overwriting conflicting edits.
///
/// If any conflict is detected, `parent_workspace` and `worktree_path` are left
/// untouched and [`WorktreeLandingOutcome::Conflict`] is returned.
pub fn land_worktree_changes(
    parent_workspace: &Path,
    worktree_path: &Path,
) -> Result<WorktreeLandingOutcome, LoomError> {
    let parent_workspace = std::path::absolute(parent_workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve parent workspace {}: {error}",
                parent_workspace.display()
            ),
        )
    })?;
    let worktree_path = std::path::absolute(worktree_path).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve worktree path {}: {error}",
                worktree_path.display()
            ),
        )
    })?;
    if !parent_workspace.is_dir() {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!(
                "parent workspace is not a directory: {}",
                parent_workspace.display()
            ),
        ));
    }
    if !worktree_path.is_dir() {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("worktree is not a directory: {}", worktree_path.display()),
        ));
    }

    let tracked_patch = git_raw_output(&worktree_path, &["diff", "--binary", "HEAD"])?;
    let tracked_files = parse_nul_paths(&git_raw_output(
        &worktree_path,
        &["diff", "--name-only", "-z", "HEAD"],
    )?);
    let untracked_files = parse_nul_paths(&git_raw_output(
        &worktree_path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?);

    for rel in &untracked_files {
        if !is_safe_relative_path(rel) {
            return Err(LoomError::new(
                ErrorKind::ToolError,
                format!("refusing unsafe untracked path from worktree: `{rel}`"),
            ));
        }
    }

    if tracked_patch.is_empty() && untracked_files.is_empty() {
        return Ok(WorktreeLandingOutcome::CleanNoChanges);
    }

    let mut conflicted = BTreeSet::new();
    let mut details = Vec::new();

    if !tracked_patch.is_empty()
        && let Err(stderr) = git_apply_stdin(
            &parent_workspace,
            &["apply", "--check", "--whitespace=nowarn", "-"],
            &tracked_patch,
        )
    {
        for file in extract_apply_conflict_files(&stderr, &tracked_files) {
            conflicted.insert(file);
        }
        details.push(stderr);
    }

    let mut untracked_to_copy = Vec::new();
    for rel in &untracked_files {
        let rel_path = Path::new(rel);
        let src = worktree_path.join(rel_path);
        let dst = parent_workspace.join(rel_path);
        match std::fs::symlink_metadata(&dst) {
            Ok(_) => {
                if !files_identical(&src, &dst)? {
                    conflicted.insert(rel.clone());
                    details.push(format!(
                        "untracked file `{rel}` conflicts with an existing differing entry in parent workspace"
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if has_blocking_ancestor(&parent_workspace, rel_path)? {
                    conflicted.insert(rel.clone());
                    details.push(format!(
                        "untracked file `{rel}` conflicts with a non-directory parent path in parent workspace"
                    ));
                } else {
                    untracked_to_copy.push((rel.clone(), src, dst));
                }
            }
            Err(error) => {
                return Err(LoomError::new(
                    ErrorKind::ToolError,
                    format!("failed to inspect parent path {}: {error}", dst.display()),
                ));
            }
        }
    }

    if !conflicted.is_empty() || !details.is_empty() {
        return Ok(WorktreeLandingOutcome::Conflict {
            conflicted_files: conflicted.into_iter().collect(),
            detail: details.join("\n"),
        });
    }

    let diff_summary = worktree_diff_summary(&worktree_path).unwrap_or_default();
    if !tracked_patch.is_empty()
        && let Err(stderr) = git_apply_stdin(
            &parent_workspace,
            &["apply", "--whitespace=nowarn", "-"],
            &tracked_patch,
        )
    {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("failed to apply worktree patch to parent workspace: {stderr}"),
        ));
    }

    for (_rel, src, dst) in untracked_to_copy {
        copy_untracked_file(&src, &dst)?;
    }

    let mut changed = BTreeSet::new();
    changed.extend(tracked_files);
    changed.extend(untracked_files);
    Ok(WorktreeLandingOutcome::Landed {
        files_changed: changed.into_iter().collect(),
        diff_summary,
    })
}

/// Lands worktree changes into `parent_workspace` and removes `worktree_path`
/// only when the outcome is [`WorktreeLandingOutcome::CleanNoChanges`] or
/// [`WorktreeLandingOutcome::Landed`].
///
/// On [`WorktreeLandingOutcome::Conflict`], `worktree_path` is preserved so no
/// work is lost.
pub fn land_and_remove_worktree(
    parent_workspace: &Path,
    worktree_path: &Path,
) -> Result<WorktreeLandingOutcome, LoomError> {
    let outcome = land_worktree_changes(parent_workspace, worktree_path)?;
    match &outcome {
        WorktreeLandingOutcome::CleanNoChanges | WorktreeLandingOutcome::Landed { .. } => {
            remove_worktree(parent_workspace, worktree_path)?;
        }
        WorktreeLandingOutcome::Conflict { .. } => {}
    }
    Ok(outcome)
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
}
