//! Verify `EmbeddingBuilder::with_tools_config` replaces all three tool
//! backends (`FsBackend`, `ShellBackend`, `SearchBackend`) without
//! `loom-coding-agent` and executes all base tools on a host-nonexistent root.

#![cfg(feature = "tools")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, ToolResult,
};
use loom_embed::{
    BaseToolsConfig, EmbeddingBuilder, FsBackend, FsError, FsMetadata, FsWriteOptions, GlobRequest,
    GrepRequest, ModelCatalog, RuntimeConfig, SearchBackend, ShellBackend, ShellExecOutput,
    ShellExecRequest, ShellOutputSink,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;

#[derive(Default)]
struct VirtualFs {
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
}

#[async_trait]
impl FsBackend for VirtualFs {
    async fn metadata(
        &self,
        path: &Path,
        _cancel: CancellationToken,
    ) -> Result<FsMetadata, FsError> {
        let files = self.files.lock().unwrap();
        let data = files
            .get(path)
            .ok_or_else(|| FsError::tool_error("missing"))?;
        Ok(FsMetadata {
            len: data.len() as u64,
            is_file: true,
            is_dir: false,
            is_symlink: false,
        })
    }

    async fn read_bytes(
        &self,
        path: &Path,
        _cancel: CancellationToken,
    ) -> Result<Vec<u8>, FsError> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| FsError::tool_error("missing"))
    }

    async fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        _options: FsWriteOptions,
        _cancel: CancellationToken,
    ) -> Result<(), FsError> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }
}

struct VirtualShell;

#[async_trait]
impl ShellBackend for VirtualShell {
    async fn exec(
        &self,
        request: ShellExecRequest,
        _cancel: CancellationToken,
        _on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        Ok(ShellExecOutput::Exited {
            output: format!("sh@{}:{}", request.workdir.display(), request.command),
            exit_code: Some(0),
            signal: None,
        })
    }
}

struct VirtualSearch {
    fs: Arc<VirtualFs>,
}

#[async_trait]
impl SearchBackend for VirtualSearch {
    async fn glob(&self, request: GlobRequest, _cancel: CancellationToken) -> ToolResult {
        let names: Vec<String> = self
            .fs
            .files
            .lock()
            .unwrap()
            .keys()
            .filter_map(|p| p.strip_prefix(&request.root).ok())
            .map(|p| p.display().to_string())
            .collect();
        ToolResult::text(names.join("\n"))
    }

    async fn grep(&self, request: GrepRequest, _cancel: CancellationToken) -> ToolResult {
        let files = self.fs.files.lock().unwrap();
        let hits: Vec<String> = files
            .iter()
            .filter_map(|(p, bytes)| {
                let rel = p.strip_prefix(&request.root).ok()?;
                let text = String::from_utf8_lossy(bytes);
                text.contains(&request.pattern)
                    .then(|| format!("{}:1: {}", rel.display(), text.trim()))
            })
            .collect();
        ToolResult::text(hits.join("\n"))
    }
}

fn tool_call_msg(calls: Vec<(&str, &str, serde_json::Value)>) -> Vec<ModelEvent> {
    let mut content = Vec::new();
    for (id, name, arguments) in calls {
        content.push(ContentBlock::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            arguments_error: None,
        });
    }
    vec![ModelEvent::Message(Message::assistant(content))]
}

#[tokio::test]
async fn embedding_builder_replaces_all_three_tool_backends_on_virtual_workspace() {
    let virtual_root = PathBuf::from("/virtual/workspace");
    assert!(!virtual_root.exists());

    let fs_backend = Arc::new(VirtualFs::default());
    let search_backend = Arc::new(VirtualSearch {
        fs: Arc::clone(&fs_backend),
    });

    let provider = ScriptedProvider::new(vec![
        tool_call_msg(vec![(
            "t1",
            "write",
            json!({"path": "doc.txt", "content": "one\ntwo\n"}),
        )]),
        tool_call_msg(vec![(
            "t2",
            "edit",
            json!({"path": "doc.txt", "old_string": "two", "new_string": "TWO"}),
        )]),
        tool_call_msg(vec![
            ("t3", "read", json!({"path": "doc.txt"})),
            (
                "t4",
                "bash",
                json!({"command": "echo ok", "workdir": "sub"}),
            ),
            ("t5", "glob", json!({"pattern": "**/*"})),
            ("t6", "grep", json!({"pattern": "TWO"})),
        ]),
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("done"),
        ]))],
    ]);

    let config = RuntimeConfig {
        model: Some("test-model".into()),
        provider: Some("openai".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };
    let mut embedded = EmbeddingBuilder::new(&virtual_root)
        .with_state_dir_name(".embed-state")
        .with_config(config)
        .with_model_catalog(ModelCatalog::builtin())
        .with_session_store(Arc::new(MemorySessionStore::default()))
        .with_blob_store(Arc::new(MemoryBlobStore::default()))
        .with_provider(Arc::new(provider))
        .with_tools_config(
            BaseToolsConfig::new()
                .with_file_backend(Arc::clone(&fs_backend) as Arc<dyn FsBackend>)
                .with_shell_backend(Arc::new(VirtualShell))
                .with_search_backend(search_backend)
                .with_workspace_confinement(true),
        )
        .without_extensions()
        .build_session()
        .expect("build session");

    let mut tool_outputs = BTreeMap::new();
    let mut on_event = |event: &AgentEvent| {
        if let AgentEvent::ToolExecutionEnd {
            tool_call_id,
            result,
            ..
        } = event
        {
            let text = result
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            tool_outputs.insert(tool_call_id.clone(), (result.is_error, text));
        }
    };

    let reason = embedded
        .run_turn(loom_embed::TurnRequest::new("exercise all tools").with_on_event(&mut on_event))
        .await
        .expect("turn succeeded");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        tool_outputs["t1"],
        (false, "wrote 8 bytes to doc.txt".into())
    );
    assert_eq!(
        tool_outputs["t2"],
        (false, "edited doc.txt (1 replacement(s))".into())
    );
    assert_eq!(tool_outputs["t3"], (false, "1: one\n2: TWO".into()));
    assert_eq!(
        tool_outputs["t4"],
        (false, "sh@/virtual/workspace/sub:echo ok".into())
    );
    assert_eq!(tool_outputs["t5"], (false, "doc.txt".into()));
    assert_eq!(tool_outputs["t6"], (false, "doc.txt:1: one\nTWO".into()));
    assert!(!virtual_root.exists());
}
