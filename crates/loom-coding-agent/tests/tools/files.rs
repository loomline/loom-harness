use super::*;

#[tokio::test]
async fn read_numbers_lines() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
    let tool = ReadTool::new(dir.path());
    let result = tool.execute(json!({"path": "a.txt"}), ctx("read")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "1: alpha\n2: beta\n3: gamma");
}

#[tokio::test]
async fn read_offset_limit_and_truncation_note() {
    let dir = tempdir().unwrap();
    let content = (1..=5)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.path().join("a.txt"), content).unwrap();
    let tool = ReadTool::new(dir.path());

    let result = tool
        .execute(
            json!({"path": "a.txt", "offset": 2, "limit": 2}),
            ctx("read"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(
        text_of(&result),
        "2: line2\n3: line3\n... (2 more lines; continue with offset=4)"
    );

    let result = tool
        .execute(json!({"path": "a.txt", "offset": 4}), ctx("read"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "4: line4\n5: line5");
}

#[tokio::test]
async fn read_offset_beyond_end_of_file_errors() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
    let tool = ReadTool::new(dir.path());

    let result = tool
        .execute(json!({"path": "a.txt", "offset": 10}), ctx("read"))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("beyond end of file"), "got: {text}");
    assert!(text.contains("3 lines"), "got: {text}");

    let last = tool
        .execute(json!({"path": "a.txt", "offset": 3}), ctx("read"))
        .await;
    assert!(!last.is_error);
    assert_eq!(text_of(&last), "3: gamma");
}

#[tokio::test]
async fn read_truncates_oversized_content_at_byte_budget() {
    use loom_coding_agent::tools::read::DEFAULT_MAX_BYTES;

    let dir = tempdir().unwrap();
    let huge_line = "a".repeat(DEFAULT_MAX_BYTES * 3);
    fs::write(dir.path().join("huge.txt"), &huge_line).unwrap();
    let tool = ReadTool::new(dir.path());
    let result = tool.execute(json!({"path": "huge.txt"}), ctx("read")).await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(text.len() < huge_line.len(), "output must be bounded");
    assert!(text.contains("truncated"), "got: {text}");
    assert!(
        text.starts_with("1: aaa"),
        "got: {}",
        &text[..text.len().min(40)]
    );

    let many: String = (0..400).map(|_| format!("{}\n", "b".repeat(500))).collect();
    fs::write(dir.path().join("many.txt"), &many).unwrap();
    let result = tool.execute(json!({"path": "many.txt"}), ctx("read")).await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(text.len() < many.len(), "output must be bounded");
    assert!(
        text.contains("truncated"),
        "got tail: {}",
        &text[text.len().saturating_sub(200)..]
    );
    assert!(
        text.contains("offset="),
        "continuation hint missing: {text}"
    );
}

#[tokio::test]
async fn read_missing_file_and_directory_errors() {
    let dir = tempdir().unwrap();
    let tool = ReadTool::new(dir.path());

    let result = tool
        .execute(json!({"path": "missing.txt"}), ctx("read"))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("failed to read missing.txt"), "got: {text}");

    let result = tool.execute(json!({"path": "."}), ctx("read")).await;
    assert!(result.is_error);
    assert!(text_of(&result).starts_with("failed to read ."));
}

#[tokio::test]
async fn write_creates_nested_parent_dirs() {
    let dir = tempdir().unwrap();
    let tool = WriteTool::new(dir.path());
    let result = tool
        .execute(
            json!({"path": "nested/dir/file.txt", "content": "hello"}),
            ctx("write"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "wrote 5 bytes to nested/dir/file.txt");
    let written = fs::read_to_string(dir.path().join("nested/dir/file.txt")).unwrap();
    assert_eq!(written, "hello");
}

#[tokio::test]
async fn write_absolute_path() {
    let workspace = tempdir().unwrap();
    let other = tempdir().unwrap();
    let absolute = other.path().join("abs.txt");
    let absolute_str = absolute.to_str().unwrap().to_string();
    let tool = WriteTool::new(workspace.path());
    let result = tool
        .execute(
            json!({"path": absolute_str, "content": "abc"}),
            ctx("write"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), format!("wrote 3 bytes to {absolute_str}"));
    assert_eq!(fs::read_to_string(&absolute).unwrap(), "abc");
}

#[tokio::test]
async fn edit_replaces_single_occurrence() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "hello world\nhello there\n").unwrap();
    let tool = EditTool::new(dir.path());
    let result = tool
        .execute(
            json!({"path": "a.txt", "old_string": "world", "new_string": "rust"}),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "edited a.txt (1 replacement(s))");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "hello rust\nhello there\n"
    );
}

#[tokio::test]
async fn edit_replace_all() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "a a a").unwrap();
    let tool = EditTool::new(dir.path());
    let result = tool
        .execute(
            json!({
                "path": "a.txt",
                "old_string": "a",
                "new_string": "b",
                "replace_all": true
            }),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "edited a.txt (3 replacement(s))");
    assert_eq!(fs::read_to_string(&file).unwrap(), "b b b");
}

#[tokio::test]
async fn edit_rejects_multiple_occurrences_without_replace_all() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "one two one").unwrap();
    let tool = EditTool::new(dir.path());
    let result = tool
        .execute(
            json!({"path": "a.txt", "old_string": "one", "new_string": "x"}),
            ctx("edit"),
        )
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(
        text.contains("old_string appears 2 times in a.txt"),
        "got: {text}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "one two one");
}

#[tokio::test]
async fn edit_matches_normalized_crlf_and_preserves_line_endings() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("crlf.txt");
    fs::write(&file, "a\r\nb\r\n").unwrap();
    let tool = EditTool::new(dir.path());
    let result = tool
        .execute(
            json!({"path": "crlf.txt", "old_string": "a\nb", "new_string": "a\nB"}),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "a\r\nB\r\n");
}

#[tokio::test]
async fn edit_preserves_untouched_line_endings_in_mixed_files() {
    let dir = tempdir().unwrap();
    let tool = EditTool::new(dir.path());

    let crlf_first = dir.path().join("crlf_first.txt");
    fs::write(&crlf_first, "a\r\nb\nc\r\n").unwrap();
    let result = tool
        .execute(
            json!({"path": "crlf_first.txt", "old_string": "b", "new_string": "B"}),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(fs::read_to_string(&crlf_first).unwrap(), "a\r\nB\nc\r\n");

    let lf_first = dir.path().join("lf_first.txt");
    fs::write(&lf_first, "a\nb\r\nc\n").unwrap();
    let result = tool
        .execute(
            json!({"path": "lf_first.txt", "old_string": "b", "new_string": "B"}),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(fs::read_to_string(&lf_first).unwrap(), "a\nB\r\nc\n");
}

#[tokio::test]
async fn edit_preserves_utf8_bom_and_crlf() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("bom.txt");
    fs::write(&file, "\u{feff}alpha\r\nbeta\r\n").unwrap();
    let tool = EditTool::new(dir.path());
    let result = tool
        .execute(
            json!({"path": "bom.txt", "old_string": "alpha\nbeta", "new_string": "gamma"}),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "\u{feff}gamma\r\n");
}

#[tokio::test]
async fn edit_replace_all_normalizes_crlf_matches() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("multi.txt");
    fs::write(&file, "a\r\nb\r\na\r\nb\r\n").unwrap();
    let tool = EditTool::new(dir.path());

    let result = tool
        .execute(
            json!({"path": "multi.txt", "old_string": "a\nb", "new_string": "x"}),
            ctx("edit"),
        )
        .await;
    assert!(result.is_error);
    assert!(text_of(&result).contains("old_string appears 2 times"));

    let result = tool
        .execute(
            json!({
                "path": "multi.txt",
                "old_string": "a\nb",
                "new_string": "x",
                "replace_all": true
            }),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "x\r\nx\r\n");
}

#[tokio::test]
async fn edit_errors_for_not_found_identical_and_empty() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "one two one").unwrap();
    let tool = EditTool::new(dir.path());

    let result = tool
        .execute(
            json!({"path": "a.txt", "old_string": "three", "new_string": "x"}),
            ctx("edit"),
        )
        .await;
    assert!(result.is_error);
    assert_eq!(text_of(&result), "old_string not found in a.txt");

    let result = tool
        .execute(
            json!({"path": "a.txt", "old_string": "one", "new_string": "one"}),
            ctx("edit"),
        )
        .await;
    assert!(result.is_error);
    assert_eq!(text_of(&result), "old_string and new_string are identical");

    let result = tool
        .execute(
            json!({"path": "a.txt", "old_string": "", "new_string": "x"}),
            ctx("edit"),
        )
        .await;
    assert!(result.is_error);
    assert_eq!(text_of(&result), "old_string must not be empty");
}

#[tokio::test]
async fn read_caps_explicit_limit_at_default_and_hints_next_offset() {
    let dir = tempdir().unwrap();
    let content = (1..=2500)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.path().join("big.txt"), content).unwrap();
    let tool = ReadTool::new(dir.path());
    let result = tool
        .execute(json!({"path": "big.txt", "limit": 5000}), ctx("read"))
        .await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(
        text.contains("\n2000: line2000\n"),
        "must stop at 2000 lines"
    );
    assert!(
        !text.contains("2001: line2001"),
        "must not exceed 2000 lines"
    );
    assert!(
        text.ends_with("... (500 more lines; continue with offset=2001)"),
        "got tail: {}",
        &text[text.len().saturating_sub(120)..]
    );
}

#[tokio::test]
async fn read_bounded_streaming_handles_large_remaining_budget_and_cancel() {
    let dir = tempdir().unwrap();
    let large_path = dir.path().join("huge_many.txt");
    // > 1 MiB of lines so the remaining-line scan stops at the budget and
    // omits the exact count while still emitting a continuation hint.
    let line = format!("{}\n", "x".repeat(200));
    let mut data = String::with_capacity(7000 * line.len());
    for _ in 0..7000 {
        data.push_str(&line);
    }
    fs::write(&large_path, data).unwrap();

    let tool = ReadTool::new(dir.path());
    let result = tool
        .execute(
            json!({"path": "huge_many.txt", "offset": 1, "limit": 2}),
            ctx("read"),
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(
        text.ends_with("... (more lines; continue with offset=3)"),
        "expected bounded remaining notice, got tail: {}",
        &text[text.len().saturating_sub(120)..]
    );

    let cancel_ctx = ctx("read");
    cancel_ctx.cancel.cancel();
    let cancelled = tool
        .execute(json!({"path": "huge_many.txt"}), cancel_ctx)
        .await;
    assert!(cancelled.is_error);
    assert_eq!(
        cancelled.error.as_ref().map(|e| e.kind),
        Some(loom_core::ErrorKind::Cancelled)
    );
}
