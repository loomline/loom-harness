use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::executor::block_on;
use loom_core::cancellation::CancellationToken;
use loom_core::tool::{Tool, ToolContext};
use loom_evals::{
    EchoTool, FailTool, collect_toml_files, load_scenario, parse_scenario, run_paths, run_scenario,
};
use serde_json::json;

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(extension: &str, contents: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "loom-evals-test-{}-{id}.{extension}",
            std::process::id()
        ));
        std::fs::write(&path, contents).expect("write temp scenario");
        Self { path }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn evals_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evals")
}

fn tool_context(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call_1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[test]
fn all_repo_evals_pass() {
    let results = block_on(run_paths(&[evals_dir()]));
    assert!(!results.is_empty(), "expected scenarios under evals/");
    let failures: Vec<_> = results.iter().filter(|result| !result.passed).collect();
    assert!(failures.is_empty(), "failed evals: {failures:#?}");
}

#[test]
fn tool_call_only_assistant_message_does_not_clear_final_text() {
    let scenario = parse_scenario(
        r#"
name = "retain earlier text"
prompt = "Say hello and then call a tool"

[[responses]]
text = "hello"
[[responses.tool_calls]]
name = "echo"
arguments = { text = "first" }

[[responses]]
[[responses.tool_calls]]
name = "echo"
arguments = { text = "second" }

[expect]
final_text_contains = ["hello"]
"#,
    )
    .expect("scenario parses");

    let result = block_on(run_scenario(&scenario));
    assert!(result.passed, "failures: {:?}", result.failures);
}

#[test]
fn failing_assertion_is_reported() {
    let scenario = parse_scenario(
        r#"
name = "wrong expectation"
prompt = "Say hello"

[[responses]]
text = "Hello!"

[expect]
end_reason = "completed"
final_text_equals = "Goodbye!"
final_text_contains = ["Goodbye"]
tool_calls = ["echo"]
tool_error_count = 2
request_count = 5
"#,
    )
    .expect("scenario parses");

    let result = block_on(run_scenario(&scenario));
    assert_eq!(result.name, "wrong expectation");
    assert!(!result.passed);
    assert_eq!(result.failures.len(), 5, "{:?}", result.failures);
    assert!(
        result
            .failures
            .iter()
            .any(|failure| failure.starts_with("final_text_equals:"))
    );
    assert!(
        result
            .failures
            .iter()
            .any(|failure| failure.starts_with("final_text_contains:"))
    );
    assert!(
        result
            .failures
            .iter()
            .any(|failure| failure.starts_with("tool_calls:"))
    );
    assert!(
        result
            .failures
            .iter()
            .any(|failure| failure.starts_with("tool_error_count:"))
    );
    assert!(
        result
            .failures
            .iter()
            .any(|failure| failure.starts_with("request_count:"))
    );
}

#[test]
fn parsing_rejects_malformed_scenarios() {
    let cases = [
        // Missing required field.
        (
            "name = \"missing responses\"\nprompt = \"hi\"\n",
            "failed to parse",
        ),
        // Unknown field is rejected.
        (
            "name = \"unknown field\"\nprompt = \"hi\"\nbogus = 1\n\n[[responses]]\ntext = \"ok\"\n",
            "failed to parse",
        ),
        // Invalid end_reason value.
        (
            "name = \"bad end reason\"\nprompt = \"hi\"\n\n[[responses]]\ntext = \"ok\"\n\n[expect]\nend_reason = \"nope\"\n",
            "failed to parse",
        ),
        // Response without text or tool_calls.
        (
            "name = \"empty response\"\nprompt = \"hi\"\n\n[[responses]]\n",
            "must define text or tool_calls",
        ),
        // Tool call without a name.
        (
            "name = \"nameless call\"\nprompt = \"hi\"\n\n[[responses]]\n\n[[responses.tool_calls]]\nname = \"\"\n",
            "non-empty name",
        ),
        // Arguments must be a table.
        (
            "name = \"bad args\"\nprompt = \"hi\"\n\n[[responses]]\n\n[[responses.tool_calls]]\nname = \"echo\"\narguments = \"oops\"\n",
            "arguments must be a table",
        ),
        // No responses at all.
        (
            "name = \"no responses\"\nprompt = \"hi\"\nresponses = []\n",
            "at least one",
        ),
    ];

    for (source, expected) in cases {
        let error = parse_scenario(source).expect_err("scenario should be rejected");
        assert!(
            error.to_string().contains(expected),
            "expected error containing {expected:?}, got: {error}"
        );
    }
}

#[test]
fn load_scenario_reads_and_rejects_bad_files() {
    let good = TempFile::new(
        "toml",
        r#"
name = "loaded from disk"
prompt = "Say hello"

[[responses]]
text = "Hello!"

[expect]
end_reason = "completed"
final_text_equals = "Hello!"
"#,
    );
    let scenario = load_scenario(&good.path).expect("valid scenario loads");
    assert_eq!(scenario.name, "loaded from disk");
    assert_eq!(scenario.expect.final_text_equals.as_deref(), Some("Hello!"));
    let result = block_on(run_scenario(&scenario));
    assert!(result.passed, "{:?}", result.failures);

    let bad = TempFile::new(
        "toml",
        "name = \"broken\"\nprompt = \"hi\"\nresponses = []\n",
    );
    let error = load_scenario(&bad.path).expect_err("invalid scenario is rejected");
    let message = error.to_string();
    assert!(message.contains("invalid scenario"), "{message}");
    assert!(message.contains("at least one"), "{message}");

    let missing = evals_dir().join("does-not-exist.toml");
    let error = load_scenario(&missing).expect_err("missing file errors");
    assert!(error.to_string().contains("failed to read"), "{error}");
}

#[test]
fn run_paths_reports_missing_path_as_failure() {
    let missing = evals_dir().join("missing-scenario.toml");
    let results = block_on(run_paths(&[missing]));
    assert_eq!(results.len(), 1);
    assert!(!results[0].passed);
    assert!(results[0].failures[0].contains("failed to read"));
}

#[test]
fn echo_tool_returns_text() {
    let tool = EchoTool;
    let result = block_on(tool.execute(json!({"text": "hi there"}), tool_context("echo")));
    assert!(!result.is_error);
    assert!(result.error.is_none());
    assert_eq!(
        result.content,
        vec![loom_core::ContentBlock::text("hi there")]
    );
}

#[test]
fn echo_tool_rejects_bad_arguments() {
    let tool = EchoTool;
    let result = block_on(tool.execute(json!({"nope": 1}), tool_context("echo")));
    assert!(result.is_error);
    assert!(result.error.is_some());
}

#[test]
fn fail_tool_returns_error_result() {
    let tool = FailTool;
    let result = block_on(tool.execute(json!({"message": "boom"}), tool_context("fail")));
    assert!(result.is_error);
    assert!(result.error.is_some());
    assert_eq!(result.content, vec![loom_core::ContentBlock::text("boom")]);

    let defaulted = block_on(tool.execute(json!({}), tool_context("fail")));
    assert!(defaulted.is_error);
    assert_eq!(
        defaulted.content,
        vec![loom_core::ContentBlock::text("eval fail tool invoked")]
    );
}

#[test]
fn collect_toml_files_runs_explicit_file_as_is_and_rejects_symlinks() {
    let file = TempFile::new("scenario", "not toml but explicitly named");
    let files = collect_toml_files(&file.path).unwrap();
    assert_eq!(files, vec![file.path.clone()]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let link =
            std::env::temp_dir().join(format!("loom-evals-link-{}-{id}.toml", std::process::id()));
        let _ = std::fs::remove_file(&link);
        symlink(&file.path, &link).unwrap();
        let error = collect_toml_files(&link).unwrap_err();
        assert!(error.to_string().contains("symbolic link"), "{error}");
        let _ = std::fs::remove_file(&link);
    }
}
