//! Off-transcript artifact storage and tool output budgeting.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::ArtifactRef;
use loom_core::error::LoomError;
use loom_core::hooks::ToolCallContext;
use loom_core::message::{ContentBlock, ToolResult};
use loom_core::middleware::{Middleware, MiddlewareContext, Next};
use serde::{Deserialize, Serialize};

const MIDDLE_OMITTED_MARKER: &str = "\n... [middle omitted] ...\n";
const EARLIER_OMITTED_MARKER: &str = "... [earlier output omitted]\n";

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

    /// Permanently erase the stored blob identified by `id` (Tier 4 security
    /// erasure). Returns `Ok(true)` when a stored blob was removed,
    /// `Ok(false)` when no blob existed for `id`, or `Err(...)` when erasure is
    /// unsupported, `id` is invalid, permission is denied, or storage I/O fails.
    async fn erase(&self, _id: &str) -> Result<bool, LoomError> {
        Err(LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            "blob erasure is not supported by this blob store",
        ))
    }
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

fn take_head_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn take_tail_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    let skip = total - max_chars;
    match text.char_indices().nth(skip) {
        Some((byte_idx, _)) => &text[byte_idx..],
        None => "",
    }
}

/// Prefer starting on a clean line boundary when retaining trailing error
/// context, provided snapping forward preserves at least 75% of the tail window.
fn take_tail_lines(text: &str, max_chars: usize) -> &str {
    let tail = take_tail_chars(text, max_chars);
    if tail.len() == text.len() {
        return tail;
    }
    if let Some(newline) = tail.find('\n')
        && newline < tail.len() / 4
    {
        return &tail[newline + 1..];
    }
    tail
}

fn truncate_text_head_tail(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let marker_chars = MIDDLE_OMITTED_MARKER.chars().count();
    if max_chars <= marker_chars + 16 {
        return take_head_chars(text, max_chars).to_string();
    }
    let content_budget = max_chars - marker_chars;
    let head_budget = (content_budget * 3) / 5;
    let tail_budget = content_budget - head_budget;
    let head = take_head_chars(text, head_budget);
    let tail = take_tail_chars(text, tail_budget);
    format!("{head}{MIDDLE_OMITTED_MARKER}{tail}")
}

fn custom_omitted_marker(kind: &str, cost: usize, remaining: usize) -> Option<String> {
    if remaining == 0 {
        return None;
    }
    let full = format!("[custom content omitted; kind={kind}; {cost} chars]");
    if full.chars().count() <= remaining {
        return Some(full);
    }
    let short = "[custom omitted]";
    (short.chars().count() <= remaining).then(|| short.to_string())
}

fn build_receipt_for_store(
    shown: usize,
    total: usize,
    stored: &ArtifactRef,
    max_chars: usize,
) -> String {
    let full = format!(
        "\n[output truncated: showing {shown} of {total} chars; handle blob:{}; full output stored as artifact {} at {} ({} bytes)]",
        stored.id, stored.id, stored.location, stored.bytes
    );
    if full.chars().count() < max_chars {
        return full;
    }
    format!("\n[output truncated; blob:{}]", stored.id)
}

fn build_receipt_no_store(shown: usize, total: usize) -> String {
    format!("\n[output truncated: showing {shown} of {total} chars]")
}

fn build_receipt_spill_error(shown: usize, total: usize, err: &str) -> String {
    let sanitized: String = err.chars().take(120).collect();
    format!(
        "\n[output truncated; artifact spill failed: {sanitized}; showing {shown} of {total} chars]"
    )
}

/// Fit a truncated preview + formatted receipt strictly within `max_chars`.
/// Handles UTF-8 boundaries and tiny budgets (smaller than the receipt itself)
/// without overflowing `max_chars` or panicking.
fn truncate_with_receipt(
    content: &[ContentBlock],
    max_chars: usize,
    is_error: bool,
    make_receipt: impl Fn(usize) -> String,
) -> Vec<ContentBlock> {
    let mut content_budget = max_chars;
    let mut truncated = Vec::new();
    let mut receipt = String::new();
    for _ in 0..4 {
        truncated = truncate_blocks_with_strategy(content, content_budget, is_error);
        let shown = content_chars(&truncated);
        receipt = make_receipt(shown);
        let receipt_chars = receipt.chars().count();
        if shown.saturating_add(receipt_chars) <= max_chars {
            break;
        }
        if receipt_chars >= max_chars {
            let mut out: Vec<ContentBlock> = content
                .iter()
                .filter(|b| matches!(b, ContentBlock::Media { .. }))
                .cloned()
                .collect();
            if max_chars > 0 {
                let notice = take_head_chars(receipt.trim_start_matches('\n'), max_chars);
                out.push(ContentBlock::text(notice.to_string()));
            }
            return out;
        }
        let next_budget = max_chars - receipt_chars;
        if next_budget >= content_budget {
            break;
        }
        content_budget = next_budget;
    }
    let shown = content_chars(&truncated);
    let receipt_chars = receipt.chars().count();
    if shown.saturating_add(receipt_chars) > max_chars {
        if receipt_chars >= max_chars {
            let mut out: Vec<ContentBlock> = content
                .iter()
                .filter(|b| matches!(b, ContentBlock::Media { .. }))
                .cloned()
                .collect();
            if max_chars > 0 {
                let notice = take_head_chars(receipt.trim_start_matches('\n'), max_chars);
                out.push(ContentBlock::text(notice.to_string()));
            }
            return out;
        }
        truncated = truncate_blocks_with_strategy(content, max_chars - receipt_chars, is_error);
        receipt = make_receipt(content_chars(&truncated));
        let final_shown = content_chars(&truncated);
        if final_shown.saturating_add(receipt.chars().count()) > max_chars {
            let allowed = max_chars.saturating_sub(final_shown);
            if allowed > 0 {
                truncated.push(ContentBlock::text(
                    take_head_chars(&receipt, allowed).to_string(),
                ));
            }
            return truncated;
        }
    }
    if !receipt.is_empty() {
        truncated.push(ContentBlock::text(receipt));
    }
    truncated
}

fn has_nested_tool_result(blocks: &[ContentBlock]) -> bool {
    blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// Truncate blocks using a text-level strategy (`head_tail` for normal output,
/// `error_tail` for errors) while keeping zero-cost media blocks and fitting
/// `Custom` blocks intact.
///
/// When `is_error` is true, blocks are truncated from the trailing root cause
/// backward while recursively preserving nested `ToolResult` structures
/// (`tool_call_id`, `tool_name`, `is_error`, `synthetic`, `failure`) and
/// zero-cost `Media` blocks. `EARLIER_OMITTED_MARKER` is reserved inside
/// `max_chars` when `max_chars` exceeds the small-budget threshold.
fn truncate_blocks_with_strategy(
    blocks: &[ContentBlock],
    max_chars: usize,
    is_error: bool,
) -> Vec<ContentBlock> {
    if is_error {
        return truncate_error_blocks_tail(blocks, max_chars);
    }
    if max_chars <= MIDDLE_OMITTED_MARKER.chars().count() + 16 {
        let mut budget = max_chars;
        return truncate_blocks(blocks, &mut budget);
    }
    if has_nested_tool_result(blocks) {
        let mut budget = max_chars;
        return truncate_blocks(blocks, &mut budget);
    }

    let mut remaining = max_chars;
    let mut text_indices = Vec::new();
    let mut combined_text = String::new();
    let mut kept_non_text: Vec<(usize, ContentBlock)> = Vec::new();

    for (idx, block) in blocks.iter().enumerate() {
        match block {
            ContentBlock::Text { text } => {
                if !combined_text.is_empty() && !text.is_empty() {
                    combined_text.push('\n');
                }
                combined_text.push_str(text);
                text_indices.push(idx);
            }
            ContentBlock::Hint { hint } => {
                if !combined_text.is_empty() && !hint.is_empty() {
                    combined_text.push('\n');
                }
                combined_text.push_str(hint);
                text_indices.push(idx);
            }
            ContentBlock::Custom { kind, .. } => {
                let cost = block_chars(block);
                if cost <= remaining {
                    remaining -= cost;
                    kept_non_text.push((idx, block.clone()));
                } else if let Some(marker) = custom_omitted_marker(kind, cost, remaining) {
                    remaining -= marker.chars().count();
                    kept_non_text.push((idx, ContentBlock::text(marker)));
                }
            }
            other => kept_non_text.push((idx, other.clone())),
        }
    }

    let formatted_text = if text_indices.is_empty() || remaining == 0 {
        None
    } else {
        Some(truncate_text_head_tail(&combined_text, remaining))
    };

    let first_text_idx = text_indices.first().copied();
    let mut out = Vec::with_capacity(kept_non_text.len() + usize::from(formatted_text.is_some()));
    let mut inserted_text = false;
    for (idx, block) in kept_non_text {
        if !inserted_text && first_text_idx.is_some_and(|text_idx| text_idx < idx) {
            if let Some(text) = formatted_text.as_ref() {
                out.push(ContentBlock::Text { text: text.clone() });
            }
            inserted_text = true;
        }
        out.push(block);
    }
    if !inserted_text && let Some(text) = formatted_text {
        out.push(ContentBlock::Text { text });
    }
    out
}

fn truncate_error_blocks_tail(blocks: &[ContentBlock], max_chars: usize) -> Vec<ContentBlock> {
    if content_chars(blocks) <= max_chars {
        return blocks.to_vec();
    }
    let marker_chars = EARLIER_OMITTED_MARKER.chars().count();
    let reserve_marker = max_chars > marker_chars + 16;
    let mut remaining = if reserve_marker {
        max_chars - marker_chars
    } else {
        max_chars
    };
    let mut truncated_any = false;
    let mut out = truncate_error_slice_rev(blocks, &mut remaining, &mut truncated_any);
    if truncated_any && reserve_marker {
        if let Some(ContentBlock::Text { text }) = out.first_mut() {
            text.insert_str(0, EARLIER_OMITTED_MARKER);
        } else {
            out.insert(0, ContentBlock::text(EARLIER_OMITTED_MARKER));
        }
    }
    out
}

fn truncate_error_slice_rev(
    blocks: &[ContentBlock],
    remaining: &mut usize,
    truncated_any: &mut bool,
) -> Vec<ContentBlock> {
    let mut rev_out = Vec::with_capacity(blocks.len());
    for block in blocks.iter().rev() {
        match block {
            ContentBlock::Text { text } => {
                if text.is_empty() {
                    continue;
                }
                if *remaining == 0 {
                    *truncated_any = true;
                    continue;
                }
                let len = text.chars().count();
                if len <= *remaining {
                    *remaining -= len;
                    rev_out.push(ContentBlock::Text { text: text.clone() });
                } else {
                    let tail = take_tail_lines(text, *remaining);
                    *remaining = 0;
                    *truncated_any = true;
                    if !tail.is_empty() {
                        rev_out.push(ContentBlock::Text {
                            text: tail.to_string(),
                        });
                    }
                }
            }
            ContentBlock::Hint { hint } => {
                if hint.is_empty() {
                    continue;
                }
                if *remaining == 0 {
                    *truncated_any = true;
                    continue;
                }
                let len = hint.chars().count();
                if len <= *remaining {
                    *remaining -= len;
                    rev_out.push(ContentBlock::Hint { hint: hint.clone() });
                } else {
                    let tail = take_tail_lines(hint, *remaining);
                    *remaining = 0;
                    *truncated_any = true;
                    if !tail.is_empty() {
                        rev_out.push(ContentBlock::Hint {
                            hint: tail.to_string(),
                        });
                    }
                }
            }
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
                failure,
            } => {
                let nested = truncate_error_slice_rev(content, remaining, truncated_any);
                if !nested.is_empty() || content.is_empty() {
                    rev_out.push(ContentBlock::ToolResult {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        content: nested,
                        is_error: *is_error,
                        synthetic: *synthetic,
                        failure: failure.clone(),
                    });
                }
            }
            ContentBlock::Custom { kind, .. } => {
                let cost = block_chars(block);
                if cost <= *remaining {
                    *remaining -= cost;
                    rev_out.push(block.clone());
                } else {
                    *truncated_any = true;
                    if let Some(marker) = custom_omitted_marker(kind, cost, *remaining) {
                        *remaining -= marker.chars().count();
                        rev_out.push(ContentBlock::text(marker));
                    }
                }
            }
            other => rev_out.push(other.clone()),
        }
    }
    rev_out.reverse();
    rev_out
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
                failure,
            } => {
                let nested = truncate_blocks(content, budget);
                out.push(ContentBlock::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    content: nested,
                    is_error: *is_error,
                    synthetic: *synthetic,
                    failure: failure.clone(),
                });
            }
            ContentBlock::Custom { kind, .. } => {
                let cost = block_chars(block);
                if cost > *budget {
                    if let Some(marker) = custom_omitted_marker(kind, cost, *budget) {
                        *budget -= marker.chars().count();
                        out.push(ContentBlock::text(marker));
                    }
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

fn attach_spill_error_metadata(
    structured_output: Option<serde_json::Value>,
    error: &str,
    total_chars: usize,
    max_output_chars: usize,
    truncated: bool,
) -> Option<serde_json::Value> {
    let detail = serde_json::json!({
        "error": error,
        "truncated": truncated,
        "total_chars": total_chars,
        "max_output_chars": max_output_chars,
    });
    match structured_output {
        None => Some(serde_json::json!({
            "output_budget_spill_error": detail,
        })),
        Some(serde_json::Value::Object(mut map)) => {
            map.insert("output_budget_spill_error".to_string(), detail);
            Some(serde_json::Value::Object(map))
        }
        Some(other) => Some(serde_json::json!({
            "value": other,
            "output_budget_spill_error": detail,
        })),
    }
}

/// Truncates `result` so the emitted preview plus truncation receipt strictly
/// fits within `max_chars` chars. Text/Hint blocks are truncated on char
/// boundaries; over-budget Custom blocks are omitted with an explicit bounded
/// marker when space permits. When a [`BlobStore`] is provided, the full
/// original content is serialized as an [`Artifact`] and stored before
/// truncation; if serialization or [`BlobStore::put`] fails, truncation fails
/// closed (still capped to `<= max_chars` with an explicit spill-failure
/// notice) while attaching `output_budget_spill_error` metadata.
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
        synthetic,
        error,
        failure,
        structured_output,
    } = result;
    let total = content_chars(&original_content);
    if total <= max_chars {
        return ToolResult {
            content: original_content,
            is_error,
            synthetic,
            error,
            failure,
            structured_output,
        };
    }

    match store {
        Some(store) => {
            let artifact = Artifact {
                tool_call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                content: original_content,
            };
            match serde_json::to_vec(&artifact) {
                Ok(bytes) => match store.put(bytes).await {
                    Ok(stored) => {
                        let truncated = truncate_with_receipt(
                            &artifact.content,
                            max_chars,
                            is_error,
                            |shown| build_receipt_for_store(shown, total, &stored, max_chars),
                        );
                        ToolResult {
                            content: truncated,
                            is_error,
                            synthetic,
                            error,
                            failure,
                            structured_output,
                        }
                    }
                    Err(err) => {
                        let err_text = err.to_string();
                        let truncated = truncate_with_receipt(
                            &artifact.content,
                            max_chars,
                            is_error,
                            |shown| build_receipt_spill_error(shown, total, &err_text),
                        );
                        ToolResult {
                            content: truncated,
                            is_error,
                            synthetic,
                            error,
                            failure,
                            structured_output: attach_spill_error_metadata(
                                structured_output,
                                &err_text,
                                total,
                                max_chars,
                                true,
                            ),
                        }
                    }
                },
                Err(err) => {
                    let err_text = err.to_string();
                    let truncated =
                        truncate_with_receipt(&artifact.content, max_chars, is_error, |shown| {
                            build_receipt_spill_error(shown, total, &err_text)
                        });
                    ToolResult {
                        content: truncated,
                        is_error,
                        synthetic,
                        error,
                        failure,
                        structured_output: attach_spill_error_metadata(
                            structured_output,
                            &err_text,
                            total,
                            max_chars,
                            true,
                        ),
                    }
                }
            }
        }
        None => {
            let truncated =
                truncate_with_receipt(&original_content, max_chars, is_error, |shown| {
                    build_receipt_no_store(shown, total)
                });
            ToolResult {
                content: truncated,
                is_error,
                synthetic,
                error,
                failure,
                structured_output,
            }
        }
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
    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        let call_id = call.call_id.clone();
        let tool_name = call.tool_name.clone();
        let result = match next.call(call).await {
            Ok(result) => result,
            Err(error) => return ToolResult::with_error(error.clone(), error.message),
        };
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
pub mod handle;
pub mod scoped;
pub use file::{FileBlobStore, sha256_hex};
pub use handle::{
    ArtifactPage, ContextHandle, ContextHandleRef, DEFAULT_CONTEXT_READ_PAGE_BYTES,
    MAX_ARTIFACT_READ_BYTES, extract_context_handle_refs, floor_char_boundary, normalize_blob_id,
    paginate_utf8, parse_context_handle_ref, read_artifact_page,
};
pub use scoped::{DEFAULT_ARTIFACT_PAGE_BYTES, ScopedArtifactFacade};

#[cfg(test)]
mod tests {
    use super::build_receipt_for_store;
    use loom_core::ArtifactRef;

    #[test]
    fn build_receipt_for_store_prefers_compact_when_max_chars_smaller_than_compact() {
        let stored = ArtifactRef {
            id: "0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            location: "file:///tmp/very/long/artifact/path/blob.json".into(),
            bytes: 12_345,
            sha256: None,
        };
        let receipt = build_receipt_for_store(10, 500, &stored, 60);
        let expected_compact = format!("\n[output truncated; blob:{}]", stored.id);
        assert_eq!(receipt, expected_compact);
    }
}
