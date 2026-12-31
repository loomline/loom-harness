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

mod bash_and_metadata;
mod files;
mod search;
