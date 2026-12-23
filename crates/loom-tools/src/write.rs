use std::path::PathBuf;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::file_lock::with_file_mutation_lock;
use crate::path::{atomic_write_file, resolve_path};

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
}

impl WriteTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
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

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<WriteArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let full_path = resolve_path(&self.root, &args.path);
        with_file_mutation_lock(&full_path, async {
            let path = &args.path;
            if let Some(parent) = full_path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                return ToolResult::error(format!("failed to write {path}: {err}"));
            }
            if let Err(err) = atomic_write_file(&full_path, args.content.as_bytes()) {
                return ToolResult::error(format!("failed to write {path}: {err}"));
            }
            let bytes = args.content.len();
            ToolResult::text(format!("wrote {bytes} bytes to {path}"))
        })
        .await
    }
}
