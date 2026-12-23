//! Secondary-host proof exercising `loom-tools` and `loom-embed` without
//! `loom-coding-agent`.

use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ContentBlock, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest, ToolContext, ToolResult,
};
use loom_embed::{
    BaseToolsConfig, EmbeddingBuilder, GlobRequest, GrepRequest, SearchBackend, ShellBackend,
    ShellExecOutput, ShellExecRequest, ShellOutputSink,
};
use loom_policy::{PermissionRule, PolicyEngine};
use serde_json::json;
use tempfile::tempdir;

fn ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "h1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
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

struct MockShell {
    seen_workdirs: Mutex<Vec<String>>,
}

#[async_trait]
impl ShellBackend for MockShell {
    async fn exec(
        &self,
        request: ShellExecRequest,
        _cancel: CancellationToken,
        _on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        self.seen_workdirs
            .lock()
            .unwrap()
            .push(request.workdir.display().to_string());
        Ok(ShellExecOutput::Exited {
            output: "mocked-shell".to_string(),
            exit_code: Some(0),
            signal: None,
        })
    }
}

struct MockSearch;

#[async_trait]
impl SearchBackend for MockSearch {
    async fn glob(&self, _request: GlobRequest, _cancel: CancellationToken) -> ToolResult {
        ToolResult::text("mock.txt")
    }

    async fn grep(&self, _request: GrepRequest, _cancel: CancellationToken) -> ToolResult {
        ToolResult::text("mock.txt:1: found")
    }
}

#[tokio::test]
async fn secondary_host_uses_loom_tools_with_replaced_backends_and_workdir_policy() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    let target = dir.path().join("note.txt");
    fs::write(&target, "alpha\nbeta\n").unwrap();

    let shell = Arc::new(MockShell {
        seen_workdirs: Mutex::new(Vec::new()),
    });
    let search = Arc::new(MockSearch);

    let tools = loom_tools::base_tools(
        dir.path(),
        BaseToolsConfig::new()
            .with_shell_backend(shell.clone())
            .with_search_backend(search),
    );
    let edit = tools.iter().find(|t| t.name() == "edit").unwrap();
    let bash = tools.iter().find(|t| t.name() == "bash").unwrap();
    let glob = tools.iter().find(|t| t.name() == "glob").unwrap();

    let edit_res = edit
        .execute(
            json!({
                "path": "note.txt",
                "edits": [
                    {"old_string": "alpha", "new_string": "ALPHA"},
                    {"old_string": "beta", "new_string": "BETA"}
                ]
            }),
            ctx("edit"),
        )
        .await;
    assert!(!edit_res.is_error, "{edit_res:?}");
    let structured = edit_res.structured_output.expect("structured diff");
    assert_eq!(structured["kind"], "file_edit");
    assert_eq!(structured["replacements"], 2);
    assert_eq!(fs::read_to_string(&target).unwrap(), "ALPHA\nBETA\n");

    let bash_res = bash
        .execute(json!({"command": "echo hi", "workdir": "sub"}), ctx("bash"))
        .await;
    assert!(!bash_res.is_error, "{bash_res:?}");
    assert_eq!(text_of(&bash_res), "mocked-shell");
    assert_eq!(shell.seen_workdirs.lock().unwrap().len(), 1);

    let glob_res = glob.execute(json!({"pattern": "*"}), ctx("glob")).await;
    assert_eq!(text_of(&glob_res), "mock.txt");

    // Verify workdir policy escalation works cleanly on the harness tool's annotations.
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(dir.path())
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo *"));
    let outside_req = PermissionRequest::new(
        "c1",
        "bash",
        json!({"command": "echo hi", "workdir": "/tmp"}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_annotations(bash.annotations());
    assert!(matches!(
        engine.evaluate(&outside_req),
        PermissionDecision::Ask { .. }
    ));

    // Verify EmbeddingBuilder exposes `with_tools_config` / `with_default_tools`.
    let builder = EmbeddingBuilder::new(dir.path())
        .with_state_dir_name(".secondary-host")
        .with_tools_config(BaseToolsConfig::new().with_shell_backend(shell));
    assert!(!builder.is_in_memory());
    let default_builder = EmbeddingBuilder::new(dir.path())
        .with_state_dir_name(".secondary-host")
        .with_default_tools();
    assert!(!default_builder.is_in_memory());
}
