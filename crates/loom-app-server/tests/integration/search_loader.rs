use std::path::Path;
use std::time::Duration;

use loom_app_server::search::{SearchLimits, search_workspace};
use loom_core::{CancellationToken, ErrorKind};
use tempfile::tempdir;

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn paths(root: &Path, query: &str, limit: usize) -> Vec<String> {
    paths_with_limits(root, query, limit, &SearchLimits::default())
}

fn paths_with_limits(root: &Path, query: &str, limit: usize, limits: &SearchLimits) -> Vec<String> {
    let token = CancellationToken::new();
    let outcome = search_workspace(root, query, limit, &token, limits).unwrap();
    outcome.matches.into_iter().map(|m| m.path).collect()
}

#[test]
fn ranking_prefers_prefix_basename_and_reports_char_indices() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(root, "main.rs", "fn main() {}");
    write(root, "src/main.rs", "fn main() {}");
    write(root, "src/domain.rs", "mod domain;");
    write(root, "docs/readme.md", "# readme");

    let token = CancellationToken::new();
    let outcome = search_workspace(root, "main", 10, &token, &SearchLimits::default()).unwrap();
    let paths: Vec<&str> = outcome.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["main.rs", "src/main.rs", "src/domain.rs"]);
    assert!(!outcome.truncated);
    for pair in outcome.matches.windows(2) {
        assert!(pair[0].score > pair[1].score);
    }
    let root_match = &outcome.matches[0];
    assert_eq!(root_match.indices, vec![0, 1, 2, 3]);
    let nested = &outcome.matches[1];
    assert_eq!(nested.indices, vec![4, 5, 6, 7]);
    let domain = &outcome.matches[2];
    assert_eq!(domain.indices, vec![6, 7, 8, 9]);

    // Cross-separator subsequence matching still reports path character
    // indices, and matching is case-insensitive.
    let crossed = search_workspace(root, "srcmain", 10, &token, &SearchLimits::default()).unwrap();
    let nested_crossed = crossed
        .matches
        .iter()
        .find(|m| m.path == "src/main.rs")
        .expect("cross-separator match");
    assert_eq!(nested_crossed.indices, vec![0, 1, 2, 4, 5, 6, 7]);
    let upper = search_workspace(root, "MAIN", 10, &token, &SearchLimits::default()).unwrap();
    let upper_paths: Vec<&str> = upper.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(upper_paths, paths);
}

#[test]
fn hidden_entries_and_ignored_directories_are_skipped() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(root, "visible.txt", "x");
    write(root, ".hidden-file", "x");
    write(root, ".hidden-dir/inside.txt", "x");
    write(root, ".git/HEAD", "ref");
    write(root, ".loom/config.toml", "x");
    write(root, "node_modules/pkg/inside.txt", "x");
    write(root, "target/inside.txt", "x");

    assert!(paths(root, "inside", 50).is_empty());
    assert_eq!(paths(root, "visible", 50), vec!["visible.txt"]);

    // Queries starting with `.` expose dotfiles, but the built-in skips stay
    // skipped and configured ignored names such as a state dir are too.
    let limits = SearchLimits {
        ignored_names: vec![".loom".to_string()],
        ..SearchLimits::default()
    };
    let dot_paths = paths_with_limits(root, ".", 50, &limits);
    assert!(dot_paths.contains(&".hidden-file".to_string()));
    assert!(dot_paths.contains(&".hidden-dir/inside.txt".to_string()));
    for path in &dot_paths {
        assert!(!path.starts_with(".git/"), "{path}");
        assert!(!path.starts_with(".loom/"), "{path}");
        assert!(!path.starts_with("node_modules/"), "{path}");
        assert!(!path.starts_with("target/"), "{path}");
    }
}

#[test]
fn configured_custom_state_dir_name_is_skipped() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(root, ".agent-state/sessions/s.jsonl", "x");
    write(root, ".agent-state/config.toml", "x");
    write(root, "visible.txt", "x");

    let limits = SearchLimits {
        ignored_names: vec![".agent-state".to_string()],
        ..SearchLimits::default()
    };
    assert!(paths_with_limits(root, "config", 50, &limits).is_empty());
    assert!(paths_with_limits(root, "sessions", 50, &limits).is_empty());
    assert_eq!(
        paths_with_limits(root, "visible", 50, &limits),
        vec!["visible.txt"]
    );
    let dot_paths = paths_with_limits(root, ".", 50, &limits);
    assert!(
        dot_paths
            .iter()
            .all(|path| !path.starts_with(".agent-state/"))
    );
}

#[test]
fn gitignore_honors_negation_anchors_nesting_and_directory_patterns() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        ".gitignore",
        "*.log\n!keep.log\n/root-only.txt\nbuild/\ndocs/draft.md\n**/temp-*.txt\n",
    );
    write(root, "sub/.gitignore", "!nested.log\n/local.txt\n");
    write(root, "app.log", "x");
    write(root, "keep.log", "x");
    write(root, "sub/nested.log", "x");
    write(root, "sub/other.log", "x");
    write(root, "root-only.txt", "x");
    write(root, "sub/root-only.txt", "x");
    write(root, "build/out.rs", "x");
    write(root, "nested/build/out.rs", "x");
    write(root, "docs/draft.md", "x");
    write(root, "sub/docs/draft.md", "x");
    write(root, "temp-root.txt", "x");
    write(root, "a/temp-x.txt", "x");
    write(root, "local.txt", "x");
    write(root, "sub/local.txt", "x");
    write(root, "sub/deeper/local.txt", "x");
    write(root, "sub/build", "not a directory");

    let mut logs = paths(root, "log", 50);
    logs.sort();
    assert_eq!(logs, vec!["keep.log", "sub/nested.log"]);

    assert_eq!(paths(root, "root-only", 50), vec!["sub/root-only.txt"]);
    assert!(paths(root, "out.rs", 50).is_empty());
    assert_eq!(paths(root, "draft", 50), vec!["sub/docs/draft.md"]);
    assert!(paths(root, "temp-", 50).is_empty());

    let mut locals = paths(root, "local.txt", 50);
    locals.sort();
    assert_eq!(locals, vec!["local.txt", "sub/deeper/local.txt"]);
    // Directory-only `build/` does not hide a regular file named `build`.
    assert_eq!(paths(root, "sub/build", 50), vec!["sub/build"]);
}

#[cfg(unix)]
#[test]
fn symlinked_files_and_directories_are_not_followed() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    write(&outside, "secret-outside.txt", "x");
    std::os::unix::fs::symlink(&outside, root.join("linked-dir")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("secret-outside.txt"),
        root.join("linked-file.txt"),
    )
    .unwrap();
    write(&root, "real.txt", "x");

    assert!(paths(&root, "secret", 50).is_empty());
    assert!(paths(&root, "linked", 50).is_empty());
    assert_eq!(paths(&root, "real", 50), vec!["real.txt"]);
}

#[test]
fn limits_and_truncation_are_bounded() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for index in 0..5 {
        write(root, &format!("file{index}.txt"), "x");
    }

    let token = CancellationToken::new();
    let limited = search_workspace(root, "file", 2, &token, &SearchLimits::default()).unwrap();
    assert_eq!(limited.matches.len(), 2);
    assert!(limited.truncated);

    let all = search_workspace(root, "file", 10, &token, &SearchLimits::default()).unwrap();
    assert_eq!(all.matches.len(), 5);
    assert!(!all.truncated);
    let exact = search_workspace(root, "file", 5, &token, &SearchLimits::default()).unwrap();
    assert_eq!(exact.matches.len(), 5);
    assert!(!exact.truncated);

    let entry_bounded = search_workspace(
        root,
        "file",
        10,
        &token,
        &SearchLimits {
            max_entries: 2,
            ..SearchLimits::default()
        },
    )
    .unwrap();
    assert!(entry_bounded.truncated);
    assert_eq!(entry_bounded.matches.len(), 2);

    let time_bounded = search_workspace(
        root,
        "file",
        10,
        &token,
        &SearchLimits {
            max_duration: Duration::ZERO,
            ..SearchLimits::default()
        },
    )
    .unwrap();
    assert!(time_bounded.truncated);
    assert!(time_bounded.matches.is_empty());

    write(root, "sub/nested.txt", "x");
    let shallow = search_workspace(
        root,
        "nested",
        10,
        &token,
        &SearchLimits {
            max_depth: 0,
            ..SearchLimits::default()
        },
    )
    .unwrap();
    assert!(shallow.truncated);
    assert!(shallow.matches.is_empty());
    let deeper = search_workspace(
        root,
        "nested",
        10,
        &token,
        &SearchLimits {
            max_depth: 1,
            ..SearchLimits::default()
        },
    )
    .unwrap();
    assert!(!deeper.truncated);
    assert_eq!(deeper.matches.len(), 1);
}

#[test]
fn whitespace_queries_return_empty_without_walking() {
    let token = CancellationToken::new();
    let missing = Path::new("/nonexistent-loom-workspace-root");
    let outcome =
        search_workspace(missing, "   \t\n", 50, &token, &SearchLimits::default()).unwrap();
    assert!(outcome.matches.is_empty());
    assert!(!outcome.truncated);
}

#[test]
fn pre_cancelled_token_returns_cancelled_error() {
    let dir = tempdir().unwrap();
    write(dir.path(), "main.rs", "x");
    let token = CancellationToken::new();
    token.cancel();
    let error = search_workspace(dir.path(), "main", 50, &token, &SearchLimits::default())
        .expect_err("cancelled search must fail");
    assert_eq!(error.kind, ErrorKind::Cancelled);
}
