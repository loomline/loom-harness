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

#[derive(Default)]
struct InMemoryFs {
    files: Mutex<std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>>,
}

#[async_trait]
impl loom_embed::FsBackend for InMemoryFs {
    async fn metadata(
        &self,
        path: &std::path::Path,
        _cancel: CancellationToken,
    ) -> Result<loom_embed::FsMetadata, loom_embed::FsError> {
        let files = self.files.lock().unwrap();
        let data = files
            .get(path)
            .ok_or_else(|| loom_embed::FsError::tool_error("not found"))?;
        Ok(loom_embed::FsMetadata {
            len: data.len() as u64,
            is_file: true,
            is_dir: false,
            is_symlink: false,
        })
    }

    async fn read_bytes(
        &self,
        path: &std::path::Path,
        _cancel: CancellationToken,
    ) -> Result<Vec<u8>, loom_embed::FsError> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| loom_embed::FsError::tool_error("not found"))
    }

    async fn write_atomic(
        &self,
        path: &std::path::Path,
        bytes: &[u8],
        options: loom_embed::FsWriteOptions,
        _cancel: CancellationToken,
    ) -> Result<(), loom_embed::FsError> {
        if options.confine_to_workspace && !path.starts_with(&options.root) {
            return Err(loom_embed::FsError::permission("outside workspace"));
        }
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }
}

#[tokio::test]
async fn secondary_host_replaces_all_three_backends_via_embedding_builder() {
    use loom_core::{AgentEndReason, AgentEvent, Message, ModelEvent};
    use loom_embed::{ModelCatalog, RuntimeConfig};
    use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

    let virtual_root = std::path::PathBuf::from("/virtual/workspace");
    assert!(!virtual_root.exists());

    let fs_backend = Arc::new(InMemoryFs::default());
    let shell_backend = Arc::new(MockShell {
        seen_workdirs: Mutex::new(Vec::new()),
    });
    let search_backend = Arc::new(MockSearch);

    let provider = ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: json!({"path": "a.txt", "content": "hello world\n"}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "c2".into(),
                name: "edit".into(),
                arguments: json!({"path": "a.txt", "old_string": "world", "new_string": "loom"}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "c3".into(),
                name: "read".into(),
                arguments: json!({"path": "a.txt"}),
                arguments_error: None,
            },
            ContentBlock::ToolCall {
                id: "c4".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo ok", "workdir": "nested"}),
                arguments_error: None,
            },
            ContentBlock::ToolCall {
                id: "c5".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*"}),
                arguments_error: None,
            },
            ContentBlock::ToolCall {
                id: "c6".into(),
                name: "grep".into(),
                arguments: json!({"pattern": "loom"}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("ok"),
        ]))],
    ]);

    let config = RuntimeConfig {
        model: Some("test-model".into()),
        provider: Some("openai".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };
    let mut session = EmbeddingBuilder::new(&virtual_root)
        .with_state_dir_name(".secondary-host")
        .with_config(config)
        .with_model_catalog(ModelCatalog::builtin())
        .with_session_store(Arc::new(MemorySessionStore::default()))
        .with_blob_store(Arc::new(MemoryBlobStore::default()))
        .with_provider(Arc::new(provider))
        .with_tools_config(
            BaseToolsConfig::new()
                .with_file_backend(Arc::clone(&fs_backend) as Arc<dyn loom_embed::FsBackend>)
                .with_shell_backend(Arc::clone(&shell_backend) as Arc<dyn ShellBackend>)
                .with_search_backend(search_backend)
                .with_workspace_confinement(true),
        )
        .without_extensions()
        .build_session()
        .expect("build session");

    let mut results = std::collections::BTreeMap::new();
    let mut on_event = |event: &AgentEvent| {
        if let AgentEvent::ToolExecutionEnd {
            tool_call_id,
            result,
            ..
        } = event
        {
            results.insert(tool_call_id.clone(), (result.is_error, text_of(result)));
        }
    };

    let reason = session
        .run_turn(loom_embed::TurnRequest::new("run tools").with_on_event(&mut on_event))
        .await
        .expect("run prompt");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(!results["c1"].0);
    assert!(!results["c2"].0);
    assert_eq!(results["c3"], (false, "1: hello loom".into()));
    assert_eq!(results["c4"], (false, "mocked-shell".into()));
    assert_eq!(results["c5"], (false, "mock.txt".into()));
    assert_eq!(results["c6"], (false, "mock.txt:1: found".into()));
    assert_eq!(
        *shell_backend.seen_workdirs.lock().unwrap(),
        vec!["/virtual/workspace/nested".to_string()]
    );
    assert!(!virtual_root.exists());
}
