use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args,
    schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::file_lock::with_file_mutation_lock_key;
use crate::fs::{FsBackend, FsWriteOptions, LocalFsBackend};
use crate::path::resolve_path;

#[derive(Debug, Deserialize, JsonSchema)]
struct WriteArgs {
    #[schemars(
        description = "Path of the file to write (relative to the workspace root or absolute)"
    )]
    path: String,
    #[schemars(description = "Full content to write to the file")]
    content: String,
}

pub struct WriteTool {
    root: PathBuf,
    backend: Arc<dyn FsBackend>,
    confine_to_workspace: bool,
}

impl WriteTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_backend(root, Arc::new(LocalFsBackend::new()))
    }

    pub fn with_backend(root: impl Into<PathBuf>, backend: Arc<dyn FsBackend>) -> Self {
        Self {
            root: root.into(),
            backend,
            confine_to_workspace: false,
        }
    }

    /// Require every write target (including explicit absolute paths) to
    /// resolve within the workspace root.
    pub fn with_workspace_confinement(mut self, confine: bool) -> Self {
        self.confine_to_workspace = confine;
        self
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Write content to a file, creating parent directories as needed."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<WriteArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default().with_file_edit_hint(true)
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<WriteArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "write cancelled");
        }
        let full_path = resolve_path(&self.root, &args.path);
        let root = self.root.clone();
        let confine = self.confine_to_workspace;
        let backend = Arc::clone(&self.backend);
        let key = backend.mutation_lock_key(&full_path).await;
        with_file_mutation_lock_key(key, async {
            let path = &args.path;
            let options = FsWriteOptions::new(root, path)
                .with_create_parents(true)
                .with_workspace_confinement(confine);
            if let Err(err) = backend
                .write_atomic(&full_path, args.content.as_bytes(), options, ctx.cancel)
                .await
            {
                return ToolResult::error_kind(err.kind, err.message);
            }
            let bytes = args.content.len();
            ToolResult::text(format!("wrote {bytes} bytes to {path}"))
        })
        .await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use loom_core::CancellationToken;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn write_refuses_direct_symlink_and_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "keep").unwrap();

        symlink(&secret, ws.join("direct.txt")).unwrap();
        symlink(&outside, ws.join("escape_dir")).unwrap();

        let tool = WriteTool::new(&ws);
        let ctx = || ToolContext {
            call_id: "c1".into(),
            tool_name: "write".into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };

        let r1 = tool
            .execute(json!({"path": "direct.txt", "content": "pwn"}), ctx())
            .await;
        assert!(r1.is_error);
        assert_eq!(r1.error_kind_of(), Some(ErrorKind::Permission));
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "keep");

        let r2 = tool
            .execute(
                json!({"path": "escape_dir/new.txt", "content": "pwn"}),
                ctx(),
            )
            .await;
        assert!(r2.is_error);
        assert_eq!(r2.error_kind_of(), Some(ErrorKind::Permission));
        assert!(!outside.join("new.txt").exists());

        let r3 = tool
            .execute(
                json!({"path": "escape_dir/newdir/sub/../file.txt", "content": "pwn"}),
                ctx(),
            )
            .await;
        assert!(r3.is_error);
        assert_eq!(r3.error_kind_of(), Some(ErrorKind::Permission));
        assert!(!outside.join("newdir").exists());
    }
}
