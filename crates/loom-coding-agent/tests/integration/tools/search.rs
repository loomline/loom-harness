use super::*;

#[tokio::test]
async fn glob_matches_files_sorted_and_relative_to_root() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("b.rs"), "").unwrap();
    fs::write(dir.path().join("a.rs"), "").unwrap();
    fs::write(dir.path().join("c.txt"), "").unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let tool = GlobTool::new(dir.path());
    let result = tool.execute(json!({"pattern": "*.rs"}), ctx("glob")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "a.rs\nb.rs");
}

#[tokio::test]
async fn glob_path_option_and_recursive_pattern() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/one.rs"), "").unwrap();
    fs::write(dir.path().join("root.rs"), "").unwrap();
    let tool = GlobTool::new(dir.path());

    let result = tool
        .execute(json!({"pattern": "*.rs", "path": "sub"}), ctx("glob"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "sub/one.rs");

    let result = tool
        .execute(json!({"pattern": "**/*.rs"}), ctx("glob"))
        .await;
    assert!(!result.is_error);
    let text = text_of(&result);
    assert!(text.contains("sub/one.rs"), "got: {text}");
}

#[tokio::test]
async fn glob_no_matches() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "").unwrap();
    let tool = GlobTool::new(dir.path());
    let result = tool.execute(json!({"pattern": "*.zzz"}), ctx("glob")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "no matches");
}

#[tokio::test]
async fn grep_finds_matches_with_line_numbers_and_relative_paths() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/a.rs"), "fn main() {}\nlet x = 42;\n").unwrap();
    fs::write(dir.path().join("src/b.rs"), "let y = 42;\n").unwrap();
    let tool = GrepTool::new(dir.path());
    let result = tool.execute(json!({"pattern": "42"}), ctx("grep")).await;
    assert!(!result.is_error);
    assert_eq!(
        text_of(&result),
        "src/a.rs:2: let x = 42;\nsrc/b.rs:1: let y = 42;"
    );
}

#[tokio::test]
async fn grep_supports_regex() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("a.rs"),
        "fn foo() {}\nlet x = 1;\nfn bar() {}\n",
    )
    .unwrap();
    let tool = GrepTool::new(dir.path());
    let result = tool
        .execute(json!({"pattern": "fn\\s+\\w+"}), ctx("grep"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "a.rs:1: fn foo() {}\na.rs:3: fn bar() {}");
}

#[tokio::test]
async fn grep_glob_filter_and_single_file_path() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "needle\n").unwrap();
    fs::write(dir.path().join("b.txt"), "needle\n").unwrap();
    let tool = GrepTool::new(dir.path());

    let result = tool
        .execute(json!({"pattern": "needle", "glob": "*.rs"}), ctx("grep"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "a.rs:1: needle");

    let result = tool
        .execute(json!({"pattern": "needle", "path": "b.txt"}), ctx("grep"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "b.txt:1: needle");
}

#[tokio::test]
async fn grep_no_matches_and_invalid_regex() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "hello\n").unwrap();
    let tool = GrepTool::new(dir.path());

    let result = tool
        .execute(json!({"pattern": "zzznotfound"}), ctx("grep"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "no matches");

    let result = tool.execute(json!({"pattern": "("}), ctx("grep")).await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("invalid regex"), "got: {text}");
}

#[tokio::test]
async fn grep_skips_git_target_and_node_modules() {
    let dir = tempdir().unwrap();
    for skipped in [".git", "target", "node_modules"] {
        fs::create_dir_all(dir.path().join(skipped)).unwrap();
        fs::write(dir.path().join(skipped).join("config.txt"), "needle\n").unwrap();
    }
    fs::write(dir.path().join("main.rs"), "needle\n").unwrap();
    let tool = GrepTool::new(dir.path());
    let result = tool
        .execute(json!({"pattern": "needle"}), ctx("grep"))
        .await;
    assert!(!result.is_error);
    let text = text_of(&result);
    assert_eq!(text, "main.rs:1: needle");
}

async fn grep_glob_files(files: &[(&str, &str)], glob: &str) -> Vec<String> {
    let dir = tempdir().unwrap();
    for (path, content) in files {
        let full = dir.path().join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
    let tool = GrepTool::new(dir.path());
    let result = tool
        .execute(json!({"pattern": "needle", "glob": glob}), ctx("grep"))
        .await;
    assert!(!result.is_error, "{glob}: {result:?}");
    let text = text_of(&result);
    if text == "no matches" {
        return Vec::new();
    }
    text.lines()
        .map(|line| line.split(':').next().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn grep_glob_uses_basename_and_anchored_separator_semantics() {
    let files = [
        ("root.rs", "needle\n"),
        ("src/b.rs", "needle\n"),
        ("src/deep/c.rs", "needle\n"),
        ("notes.md", "needle\n"),
        ("src/doc.md", "needle\n"),
    ];
    // A pattern without a slash matches file names at any depth.
    assert_eq!(
        grep_glob_files(&files, "*.rs").await,
        vec!["root.rs", "src/b.rs", "src/deep/c.rs"]
    );
    // A pattern with a slash is anchored at the search root and `*` does not
    // cross a directory separator.
    assert_eq!(grep_glob_files(&files, "src/*.rs").await, vec!["src/b.rs"]);
    // `**/` matches zero or more directories.
    assert_eq!(
        grep_glob_files(&files, "src/**/*.rs").await,
        vec!["src/b.rs", "src/deep/c.rs"]
    );
    assert_eq!(
        grep_glob_files(&files, "**/*.md").await,
        vec!["notes.md", "src/doc.md"]
    );
}

#[tokio::test]
async fn grep_glob_strips_leading_dot_slash_and_supports_negation() {
    let files = [
        ("root.rs", "needle\n"),
        ("src/b.rs", "needle\n"),
        ("src/deep/c.rs", "needle\n"),
        ("notes.md", "needle\n"),
        ("src/doc.md", "needle\n"),
    ];
    assert_eq!(
        grep_glob_files(&files, "./src/*.rs").await,
        vec!["src/b.rs"]
    );
    assert_eq!(
        grep_glob_files(&files, "!*.md").await,
        vec!["root.rs", "src/b.rs", "src/deep/c.rs"]
    );
    assert_eq!(
        grep_glob_files(&files, "!src/*.rs").await,
        vec!["notes.md", "root.rs", "src/deep/c.rs", "src/doc.md"]
    );

    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "needle\n").unwrap();
    let tool = GrepTool::new(dir.path());
    let result = tool
        .execute(
            json!({"pattern": "needle", "glob": "[unterminated"}),
            ctx("grep"),
        )
        .await;
    assert!(result.is_error);
    assert!(text_of(&result).contains("invalid glob"), "{result:?}");
}

#[tokio::test]
async fn grep_truncates_long_lines_and_bounds_total_output() {
    let dir = tempdir().unwrap();
    let huge_line = format!("needle {}", "a".repeat(60 * 1024));
    fs::write(dir.path().join("huge.txt"), &huge_line).unwrap();
    let tool = GrepTool::new(dir.path());
    let result = tool
        .execute(json!({"pattern": "needle"}), ctx("grep"))
        .await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(text.contains("... [truncated]"), "got: {text}");
    assert!(
        text.len() < 2048,
        "long line must be truncated: {}",
        text.len()
    );

    let many_dir = tempdir().unwrap();
    let many: String = (0..500)
        .map(|index| format!("needle {index} {}\n", "b".repeat(400)))
        .collect();
    fs::write(many_dir.path().join("many.txt"), many).unwrap();
    let tool = GrepTool::new(many_dir.path());
    let result = tool
        .execute(json!({"pattern": "needle"}), ctx("grep"))
        .await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(
        text.len() <= 50 * 1024 + 512,
        "output must be bounded, got {} bytes",
        text.len()
    );
    assert!(
        text.contains("truncated"),
        "got tail: {}",
        &text[text.len().saturating_sub(200)..]
    );
}

#[tokio::test]
async fn glob_bounds_total_output_bytes() {
    let dir = tempdir().unwrap();
    for index in 0..700 {
        let name = format!("file-{index:04}-{}.txt", "n".repeat(60));
        fs::write(dir.path().join(name), "").unwrap();
    }
    let tool = GlobTool::new(dir.path());
    let result = tool.execute(json!({"pattern": "*.txt"}), ctx("glob")).await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(
        text.len() <= 50 * 1024 + 512,
        "output must be bounded, got {} bytes",
        text.len()
    );
    assert!(
        text.contains("more matches"),
        "got tail: {}",
        &text[text.len().saturating_sub(200)..]
    );
}

#[tokio::test]
async fn grep_and_glob_respect_gitignore_and_cancellation() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".gitignore"), "ignored.txt\nignored_dir/\n").unwrap();
    fs::write(dir.path().join("kept.txt"), "needle\n").unwrap();
    fs::write(dir.path().join("ignored.txt"), "needle\n").unwrap();
    fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
    fs::write(dir.path().join("ignored_dir/secret.txt"), "needle\n").unwrap();

    let grep = GrepTool::new(dir.path());
    let grep_res = grep
        .execute(json!({"pattern": "needle"}), ctx("grep"))
        .await;
    assert!(!grep_res.is_error, "{grep_res:?}");
    assert_eq!(text_of(&grep_res), "kept.txt:1: needle");

    let glob = GlobTool::new(dir.path());
    let glob_res = glob
        .execute(json!({"pattern": "**/*.txt"}), ctx("glob"))
        .await;
    assert!(!glob_res.is_error, "{glob_res:?}");
    assert_eq!(text_of(&glob_res), "kept.txt");

    let cancel_grep = ctx("grep");
    cancel_grep.cancel.cancel();
    let grep_cancelled = grep
        .execute(json!({"pattern": "needle"}), cancel_grep)
        .await;
    assert!(grep_cancelled.is_error);
    assert_eq!(
        grep_cancelled.error.as_ref().map(|e| e.kind),
        Some(loom_core::ErrorKind::Cancelled)
    );

    let cancel_glob = ctx("glob");
    cancel_glob.cancel.cancel();
    let glob_cancelled = glob.execute(json!({"pattern": "*.txt"}), cancel_glob).await;
    assert!(glob_cancelled.is_error);
    assert_eq!(
        glob_cancelled.error.as_ref().map(|e| e.kind),
        Some(loom_core::ErrorKind::Cancelled)
    );
}

#[tokio::test]
async fn grep_skips_oversized_files() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("small.txt"), "needle\n").unwrap();
    let huge = vec![b'a'; 5 * 1024 * 1024];
    fs::write(dir.path().join("huge.txt"), huge).unwrap();
    let grep = GrepTool::new(dir.path());
    let res = grep
        .execute(json!({"pattern": "needle"}), ctx("grep"))
        .await;
    assert!(!res.is_error, "{res:?}");
    assert_eq!(text_of(&res), "small.txt:1: needle");
}

#[tokio::test]
async fn glob_respects_path_separators_and_double_star() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
    fs::write(dir.path().join("root.rs"), "").unwrap();
    fs::write(dir.path().join("sub/nested.rs"), "").unwrap();
    fs::write(dir.path().join("sub/deep/leaf.rs"), "").unwrap();
    let glob = GlobTool::new(dir.path());

    let top = glob.execute(json!({"pattern": "*.rs"}), ctx("glob")).await;
    assert!(!top.is_error, "{top:?}");
    assert_eq!(text_of(&top), "root.rs");

    let sub = glob
        .execute(json!({"pattern": "sub/*.rs"}), ctx("glob"))
        .await;
    assert!(!sub.is_error, "{sub:?}");
    assert_eq!(text_of(&sub), "sub/nested.rs");

    let all = glob
        .execute(json!({"pattern": "**/*.rs"}), ctx("glob"))
        .await;
    assert!(!all.is_error, "{all:?}");
    assert_eq!(text_of(&all), "root.rs\nsub/deep/leaf.rs\nsub/nested.rs");
}
