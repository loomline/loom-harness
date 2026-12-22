use std::fs;
use std::time::{Duration, Instant};

use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::tools::{
    BashTool, EditTool, GlobTool, GrepTool, ReadTool, WriteTool, builtin_tools,
};
use loom_core::{CancellationToken, ContentBlock, ExecutionMode, Tool, ToolContext, ToolResult};
use serde_json::json;
use tempfile::tempdir;

fn ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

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
async fn bash_echoes_stdout() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(json!({"command": "echo hello"}), ctx("bash"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "hello");
}

#[tokio::test]
async fn bash_reports_nonzero_exit() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(json!({"command": "echo boom; exit 3"}), ctx("bash"))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("boom"), "got: {text}");
    assert!(text.contains("(exit code 3)"), "got: {text}");
}

#[tokio::test]
async fn bash_captures_stderr_after_stdout() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(json!({"command": "echo out; echo err >&2"}), ctx("bash"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "out\nerr");
}

#[tokio::test]
async fn bash_rejects_zero_timeout() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let start = Instant::now();
    let result = tool
        .execute(json!({"command": "sleep 5", "timeout": 0}), ctx("bash"))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("greater than 0"), "got: {text}");
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn bash_rejects_timeout_above_maximum_without_running_command() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(
            json!({"command": "echo ran > marker.txt", "timeout": 2_147_484u64}),
            ctx("bash"),
        )
        .await;
    assert!(result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(text.contains("maximum"), "got: {text}");
    assert!(
        !dir.path().join("marker.txt").exists(),
        "command must not run when timeout is invalid"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timeout_kills_descendant_process_group() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(
            json!({
                "command": "sh -c 'sleep 30 & echo $! > child.pid; wait'",
                "timeout": 1
            }),
            ctx("bash"),
        )
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("timed out"), "got: {text}");

    let pid: i32 = fs::read_to_string(dir.path().join("child.pid"))
        .expect("child pid file")
        .trim()
        .parse()
        .expect("numeric pid");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            panic!("descendant process {pid} survived the timeout");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn bash_cancelled_token_aborts_quickly() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let context = ctx("bash");
    context.cancel.cancel();
    let start = Instant::now();
    let result = tool.execute(json!({"command": "sleep 5"}), context).await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("cancelled"), "got: {text}");
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn bash_runs_in_workspace_root() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("marker.txt"), "yes").unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(
            json!({"command": "test -f marker.txt && echo yes"}),
            ctx("bash"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "yes");
}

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

#[test]
fn builtin_tools_have_expected_names_modes_and_specs() {
    let plan = PlanModeState::new("/tmp/loom-workspace", "test-session");
    let tools = builtin_tools("/tmp/loom-workspace", plan);
    assert_eq!(tools.len(), 8);
    let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(
        names,
        [
            "read",
            "write",
            "edit",
            "bash",
            "glob",
            "grep",
            "enter_plan_mode",
            "exit_plan_mode"
        ]
    );
    let expected_modes = [
        ExecutionMode::Parallel,
        ExecutionMode::Sequential,
        ExecutionMode::Sequential,
        ExecutionMode::Sequential,
        ExecutionMode::Parallel,
        ExecutionMode::Parallel,
        ExecutionMode::Sequential,
        ExecutionMode::Sequential,
    ];
    let expected_required = [
        json!(["path"]),
        json!(["path", "content"]),
        json!(["path", "old_string", "new_string"]),
        json!(["command"]),
        json!(["pattern"]),
        json!(["pattern"]),
        serde_json::Value::Null,
        json!(["plan"]),
    ];
    for ((tool, mode), required) in tools.iter().zip(expected_modes).zip(expected_required) {
        let spec = tool.spec();
        assert_eq!(tool.execution_mode(), mode, "tool {}", tool.name());
        assert_eq!(spec.execution_mode, mode, "tool {}", tool.name());
        assert_eq!(spec.timeout, None, "tool {}", tool.name());
        assert!(!spec.description.is_empty(), "tool {}", tool.name());
        assert!(spec.parameters.is_object(), "tool {}", tool.name());
        assert_eq!(spec.parameters["type"], "object", "tool {}", tool.name());
        assert!(
            spec.parameters["properties"].is_object(),
            "tool {}",
            tool.name()
        );
        if !required.is_null() {
            assert_eq!(
                spec.parameters["required"],
                required,
                "tool {}",
                tool.name()
            );
        }
    }
    assert!(tools[6].is_read_only());
    assert!(!tools[7].is_read_only());
}

#[test]
fn builtin_tools_declare_read_only_and_concurrency_safety() {
    let plan = PlanModeState::new("/tmp/loom-workspace", "test-session");
    let tools = builtin_tools("/tmp/loom-workspace", plan);
    let by_name = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
    };
    for name in ["read", "glob", "grep"] {
        assert!(by_name(name).is_read_only(), "{name} must be read-only");
        assert!(
            by_name(name).is_concurrency_safe(),
            "{name} must be concurrency-safe"
        );
    }
    for name in ["write", "edit", "bash"] {
        assert!(
            !by_name(name).is_read_only(),
            "{name} must not be read-only"
        );
        assert!(
            !by_name(name).is_concurrency_safe(),
            "{name} must not be concurrency-safe"
        );
    }
    for name in ["read", "glob", "grep", "enter_plan_mode"] {
        assert!(
            by_name(name).annotations().read_only_hint,
            "{name} must declare read_only_hint"
        );
        assert!(
            !by_name(name).annotations().file_edit_hint,
            "{name} must not declare file_edit_hint"
        );
    }
    for name in ["write", "edit", "exit_plan_mode"] {
        assert!(
            by_name(name).annotations().file_edit_hint,
            "{name} must declare file_edit_hint"
        );
        assert!(
            !by_name(name).annotations().read_only_hint,
            "{name} must not declare read_only_hint"
        );
    }
    assert_eq!(
        by_name("bash").annotations().shell_command_arg.as_deref(),
        Some("command")
    );
    for name in [
        "write",
        "edit",
        "read",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
    ] {
        assert_eq!(
            by_name(name).annotations().shell_command_arg,
            None,
            "{name} must not declare shell_command_arg"
        );
    }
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
