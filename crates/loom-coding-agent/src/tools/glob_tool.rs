use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{display_path, resolve_path};

const MAX_MATCHES: usize = 1000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;

fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GlobArgs {
    #[schemars(description = "Glob pattern to match files against, e.g. `**/*.rs`")]
    pattern: String,
    #[schemars(description = "Directory to search in (defaults to the workspace root)")]
    path: Option<String>,
}

pub struct GlobTool {
    root: PathBuf,
}

impl GlobTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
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
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<GlobArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let base = match &args.path {
            Some(path) => resolve_path(&self.root, path),
            None => self.root.clone(),
        };
        let pattern = if Path::new(&args.pattern).is_absolute() {
            args.pattern.clone()
        } else {
            let base_str = base.to_string_lossy();
            let escaped = glob::Pattern::escape(&base_str);
            let separator = if base_str.ends_with('/') { "" } else { "/" };
            format!("{escaped}{separator}{}", args.pattern)
        };
        let entries = match glob::glob(&pattern) {
            Ok(entries) => entries,
            Err(err) => return ToolResult::error(format!("invalid glob pattern: {err}")),
        };
        let mut matches: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .filter(|path| path.is_file())
            .collect();
        matches.sort();
        if matches.is_empty() {
            return ToolResult::text("no matches");
        }
        let total = matches.len();
        let max_matches = total.min(MAX_MATCHES);
        let mut output = String::new();
        let mut shown = 0usize;
        let mut byte_truncated = false;
        for path in &matches[..max_matches] {
            let display = display_path(&self.root, path);
            let separator = usize::from(!output.is_empty());
            if output.len() + separator + display.len() > MAX_OUTPUT_BYTES {
                byte_truncated = true;
                if shown == 0 {
                    output.push_str(&truncate_to_bytes(&display, MAX_OUTPUT_BYTES));
                    shown = 1;
                }
                break;
            }
            if separator == 1 {
                output.push('\n');
            }
            output.push_str(&display);
            shown += 1;
        }
        if total > MAX_MATCHES || byte_truncated {
            let remaining = total - shown;
            output.push_str(&format!(
                "\n... ({remaining} more matches; output truncated)"
            ));
        }
        ToolResult::text(output)
    }
}
