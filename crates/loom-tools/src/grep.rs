use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::search::{GrepRequest, LocalWalkSearchBackend, SearchBackend};

#[derive(Debug, Deserialize, JsonSchema)]
struct GrepArgs {
    #[schemars(description = "Regular expression to search for")]
    pattern: String,
    #[schemars(description = "File or directory to search (defaults to the workspace root)")]
    path: Option<String>,
    #[schemars(description = "Optional glob pattern to filter which files are searched")]
    glob: Option<String>,
}

pub struct GrepTool {
    root: PathBuf,
    backend: Arc<dyn SearchBackend>,
}

impl GrepTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_backend(root, Arc::new(LocalWalkSearchBackend::new()))
    }

    pub fn with_backend(root: impl Into<PathBuf>, backend: Arc<dyn SearchBackend>) -> Self {
        Self {
            root: root.into(),
            backend,
        }
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents for a regular expression, returning matching lines with line numbers."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<GrepArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<GrepArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let request = GrepRequest {
            root: self.root.clone(),
            pattern: args.pattern,
            path: args.path,
            glob: args.glob,
        };
        self.backend.grep(request, ctx.cancel).await
    }
}
