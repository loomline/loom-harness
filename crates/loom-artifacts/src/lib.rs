//! Off-transcript artifact storage and tool output budgeting.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::ArtifactRef;
use loom_core::error::LoomError;
use loom_core::hooks::ToolCallContext;
use loom_core::message::{ContentBlock, ToolResult};
use loom_core::middleware::{Middleware, ToolCallNext};
use serde::{Deserialize, Serialize};

/// Complete tool output captured for off-transcript storage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artifact {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<ContentBlock>,
}

/// Generic binary storage for tool artifacts and media attachments. Core stays
/// I/O-free; apps provide the backing store (e.g. a content-addressed blob
/// directory).
#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError>;

    /// Actual stored byte length of `artifact`. Backends derive this from the
    /// stored blob; callers must not trust a client-supplied
    /// `ArtifactRef.bytes` for pagination.
    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError>;

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError>;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputBudgetConfig {
    pub max_output_chars: usize,
}

impl OutputBudgetConfig {
    pub fn new(max_output_chars: usize) -> Self {
        Self { max_output_chars }
    }
}

/// Character cost of a block for budget purposes: Text/Hint count their chars,
/// nested ToolResult recurses, Media is free (a 5 MiB base64 image must not
/// blow the text budget), Custom counts kind + JSON data.
/// Thinking/ToolCall never appear in tool output and count 0.
fn block_chars(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } => text.chars().count(),
        ContentBlock::Hint { hint } => hint.chars().count(),
        ContentBlock::ToolResult { content, .. } => content_chars(content),
        ContentBlock::Media { .. } => 0,
        ContentBlock::Custom { kind, data } => {
            kind.chars().count() + data.to_string().chars().count()
        }
        ContentBlock::Thinking { .. } | ContentBlock::ToolCall { .. } => 0,
    }
}

fn content_chars(content: &[ContentBlock]) -> usize {
    content.iter().map(block_chars).sum()
}

fn take_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}

/// Keeps original block structure and truncates Text/Hint head-first on char
/// boundaries. Blocks that do not fit the remaining budget are dropped: Text
/// and Hint once the budget is exhausted, and a Custom block whose full
/// kind + JSON cost exceeds the remaining budget (its JSON data is not
/// partially truncatable). A retained Custom block consumes its full cost so
/// it cannot silently push the budget past its limit; Media, Thinking, and
/// ToolCall blocks cost zero and stay as-is.
fn truncate_blocks(blocks: &[ContentBlock], budget: &mut usize) -> Vec<ContentBlock> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if *budget == 0 {
                    continue;
                }
                let kept = take_chars(text, *budget);
                *budget -= kept.chars().count();
                out.push(ContentBlock::Text { text: kept });
            }
            ContentBlock::Hint { hint } => {
                if *budget == 0 {
                    continue;
                }
                let kept = take_chars(hint, *budget);
                *budget -= kept.chars().count();
                out.push(ContentBlock::Hint { hint: kept });
            }
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
            } => {
                let nested = truncate_blocks(content, budget);
                out.push(ContentBlock::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    content: nested,
                    is_error: *is_error,
                    synthetic: *synthetic,
                });
            }
            ContentBlock::Custom { .. } => {
                let cost = block_chars(block);
                if cost > *budget {
                    continue;
                }
                *budget -= cost;
                out.push(block.clone());
            }
            other => out.push(other.clone()),
        }
    }
    out
}

/// Truncates `result` to at most `max_chars` chars of retained content and
/// appends a note naming the artifact when one was stored. Text/Hint blocks
/// are truncated head-first; over-budget Custom blocks are dropped because
/// their JSON data cannot be truncated safely. The full original content is
/// serialized as an [`Artifact`] and handed to `store` before truncation
/// metadata is appended.
pub async fn apply_output_budget(
    result: ToolResult,
    call_id: &str,
    tool_name: &str,
    max_chars: usize,
    store: Option<&dyn BlobStore>,
) -> ToolResult {
    let ToolResult {
        content: original_content,
        is_error,
        error,
        structured_output,
    } = result;
    let total = content_chars(&original_content);
    if total <= max_chars {
        return ToolResult {
            content: original_content,
            is_error,
            error,
            structured_output,
        };
    }

    let mut budget = max_chars;
    let mut truncated = truncate_blocks(&original_content, &mut budget);
    let shown = content_chars(&truncated);

    let note = match store {
        Some(store) => {
            let artifact = Artifact {
                tool_call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                content: original_content,
            };
            match serde_json::to_vec(&artifact) {
                Ok(bytes) => match store.put(bytes).await {
                    Ok(stored) => format!(
                        "\n[output truncated: showing {shown} of {total} chars; full output stored as artifact {} at {} ({} bytes)]",
                        stored.id, stored.location, stored.bytes
                    ),
                    Err(e) => format!(
                        "\n[output truncated: showing {shown} of {total} chars; artifact store error: {e}]"
                    ),
                },
                Err(e) => format!(
                    "\n[output truncated: showing {shown} of {total} chars; artifact store error: {e}]"
                ),
            }
        }
        None => format!("\n[output truncated: showing {shown} of {total} chars]"),
    };
    truncated.push(ContentBlock::text(note));

    ToolResult {
        content: truncated,
        is_error,
        error,
        structured_output,
    }
}

/// Middleware that applies an output character budget to every tool result,
/// storing the full output as an [`Artifact`] when a blob store is configured.
pub struct OutputBudgetMiddleware {
    config: OutputBudgetConfig,
    store: Option<Arc<dyn BlobStore>>,
}

impl OutputBudgetMiddleware {
    pub fn new(config: OutputBudgetConfig, store: Option<Arc<dyn BlobStore>>) -> Self {
        Self { config, store }
    }
}

#[async_trait]
impl Middleware for OutputBudgetMiddleware {
    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        let call_id = call.call_id.clone();
        let tool_name = call.tool_name.clone();
        let result = next(call).await;
        if self.config.max_output_chars == 0 {
            return result;
        }
        apply_output_budget(
            result,
            &call_id,
            &tool_name,
            self.config.max_output_chars,
            self.store.as_deref(),
        )
        .await
    }
}

pub mod file;
pub use file::{FileBlobStore, sha256_hex};
