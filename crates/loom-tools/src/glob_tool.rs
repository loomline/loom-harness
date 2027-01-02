use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::path::resolve_path;
use crate::search::{GlobRequest, LocalWalkSearchBackend, SearchBackend, absolute_walk_root};

#[derive(Debug, Deserialize, JsonSchema)]
struct GlobArgs {
    #[schemars(description = "Glob pattern to match files against, e.g. `**/*.rs`")]
    pattern: String,
    #[schemars(description = "Directory to search in (defaults to the workspace root)")]
    path: Option<String>,
}

pub struct GlobTool {
    root: PathBuf,
    backend: Arc<dyn SearchBackend>,
    confine_to_workspace: bool,
}

impl GlobTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_backend(root, Arc::new(LocalWalkSearchBackend::new()))
    }

    pub fn with_backend(root: impl Into<PathBuf>, backend: Arc<dyn SearchBackend>) -> Self {
        Self {
            root: root.into(),
            backend,
            confine_to_workspace: false,
        }
    }

    /// Require every search path (including explicit absolute paths) to
    /// resolve within the workspace root.
    pub fn with_workspace_confinement(mut self, confine: bool) -> Self {
        self.confine_to_workspace = confine;
        self
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files matching a glob pattern, returning paths relative to the workspace root."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<GlobArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
        .with_path_arg("path")
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<GlobArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if self.confine_to_workspace {
            if let Some(ref raw_path) = args.path {
                let target = resolve_path(&self.root, raw_path);
                if let Err(err) = self
                    .backend
                    .verify_search_target(&target, &self.root, raw_path, ctx.cancel.clone())
                    .await
                {
                    return ToolResult::error_kind(err.kind, err.message);
                }
            }
            if Path::new(&args.pattern).is_absolute() {
                let target = absolute_walk_root(&args.pattern);
                if let Err(err) = self
                    .backend
                    .verify_search_target(&target, &self.root, &args.pattern, ctx.cancel.clone())
                    .await
                {
                    return ToolResult::error_kind(err.kind, err.message);
                }
            }
        }
        let request = GlobRequest {
            root: self.root.clone(),
            pattern: args.pattern,
            path: args.path,
        };
        self.backend.glob(request, ctx.cancel).await
    }
}
