use std::collections::{HashMap, HashSet};

use loom_artifacts::{ContextHandleRef, extract_context_handle_refs};
use loom_compaction::estimate_messages_tokens;
use loom_core::{ContentBlock, LoomError, Message, Role};

use crate::entry::{EntryId, EntryKind};
use crate::session::{
    Session, is_subagent_notification_message, is_synthetic_summary_message,
    is_task_notification_message,
};

pub const DEFAULT_MICROCOMPACT_KEEP_TURNS: usize = 2;
pub const DEFAULT_MICROCOMPACT_KEEP_BATCHES: usize = 5;
pub const DEFAULT_MICROCOMPACT_MAX_TOOL_RESULT_CHARS: usize = 2_000;
pub const DEFAULT_MICROCOMPACT_MIN_SAVINGS_TOKENS: usize = 8_000;
pub const DEFAULT_MICROCOMPACT_AUTO_PRESSURE_ENABLED: bool = false;
pub const DEFAULT_MICROCOMPACT_CACHE_PAYOFF_TURNS: usize = 3;
pub const DEFAULT_MICROCOMPACT_EMERGENCY_PRESSURE_RATIO: f64 = 0.92;
pub const DEFAULT_MICROCOMPACT_MIN_NEW_BATCHES: usize = 4;

fn default_keep_turns() -> usize {
    DEFAULT_MICROCOMPACT_KEEP_TURNS
}

fn default_keep_batches() -> usize {
    DEFAULT_MICROCOMPACT_KEEP_BATCHES
}

fn default_max_tool_result_chars() -> usize {
    DEFAULT_MICROCOMPACT_MAX_TOOL_RESULT_CHARS
}

fn default_min_savings_tokens() -> usize {
    DEFAULT_MICROCOMPACT_MIN_SAVINGS_TOKENS
}

fn default_protect_errors() -> bool {
    true
}

fn default_auto_pressure_enabled() -> bool {
    DEFAULT_MICROCOMPACT_AUTO_PRESSURE_ENABLED
}

fn default_cache_payoff_turns() -> usize {
    DEFAULT_MICROCOMPACT_CACHE_PAYOFF_TURNS
}

fn default_emergency_pressure_ratio() -> f64 {
    DEFAULT_MICROCOMPACT_EMERGENCY_PRESSURE_RATIO
}

fn default_min_new_batches_since_microcompact() -> usize {
    DEFAULT_MICROCOMPACT_MIN_NEW_BATCHES
}

const MIDDLE_OMITTED_MARKER: &str = "\n... [middle omitted] ...\n";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MicroCompactionConfig {
    #[serde(default = "default_keep_turns")]
    pub keep_turns: usize,
    #[serde(default = "default_keep_batches")]
    pub keep_batches: usize,
    #[serde(default = "default_max_tool_result_chars")]
    pub max_tool_result_chars: usize,
    #[serde(default = "default_min_savings_tokens")]
    pub min_savings_tokens: usize,
    #[serde(default = "default_protect_errors")]
    pub protect_errors: bool,
    /// When `false` (default), automatic pressure-based microcompaction is
    /// disabled so the S2 prefix stays immutable until durable compaction.
    #[serde(default = "default_auto_pressure_enabled")]
    pub auto_pressure_enabled: bool,
    /// Number of subsequent turns over which token savings must amortize the
    /// invalidated cached prefix when `auto_pressure_enabled` is `true`.
    #[serde(default = "default_cache_payoff_turns")]
    pub cache_payoff_turns: usize,
    /// Fraction of `input_limit` above which automatic pressure microcompact
    /// may bypass the cache-payoff gate and cooldown.
    #[serde(default = "default_emergency_pressure_ratio")]
    pub emergency_pressure_ratio: f64,
    /// Minimum new tool batches required before another automatic pressure
    /// microcompact may fire while hovering at or above `soft_limit`.
    #[serde(default = "default_min_new_batches_since_microcompact")]
    pub min_new_batches_since_microcompact: usize,
}

impl Default for MicroCompactionConfig {
    fn default() -> Self {
        Self {
            keep_turns: DEFAULT_MICROCOMPACT_KEEP_TURNS,
            keep_batches: DEFAULT_MICROCOMPACT_KEEP_BATCHES,
            max_tool_result_chars: DEFAULT_MICROCOMPACT_MAX_TOOL_RESULT_CHARS,
            min_savings_tokens: DEFAULT_MICROCOMPACT_MIN_SAVINGS_TOKENS,
            protect_errors: true,
            auto_pressure_enabled: DEFAULT_MICROCOMPACT_AUTO_PRESSURE_ENABLED,
            cache_payoff_turns: DEFAULT_MICROCOMPACT_CACHE_PAYOFF_TURNS,
            emergency_pressure_ratio: DEFAULT_MICROCOMPACT_EMERGENCY_PRESSURE_RATIO,
            min_new_batches_since_microcompact: DEFAULT_MICROCOMPACT_MIN_NEW_BATCHES,
        }
    }
}

impl MicroCompactionConfig {
    pub fn with_auto_pressure_enabled(mut self, enabled: bool) -> Self {
        self.auto_pressure_enabled = enabled;
        self
    }

    pub fn with_cache_payoff_turns(mut self, turns: usize) -> Self {
        self.cache_payoff_turns = turns;
        self
    }

    pub fn with_emergency_pressure_ratio(mut self, ratio: f64) -> Self {
        self.emergency_pressure_ratio = ratio;
        self
    }

    pub fn with_min_new_batches_since_microcompact(mut self, batches: usize) -> Self {
        self.min_new_batches_since_microcompact = batches;
        self
    }
}

/// Result of running [`microcompact_tool_batches`].
#[derive(Debug, Clone, PartialEq)]
pub struct MicroCompactionOutcome {
    pub messages: Vec<Message>,
    pub compacted_count: usize,
    pub saved_tokens: usize,
    pub applied: bool,
    /// Index of the earliest message modified by microcompaction, if any.
    pub earliest_compacted_msg_idx: Option<usize>,
    /// Total number of chronological tool batches observed in the input.
    pub batch_count: usize,
}

fn count_text_chars(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::ToolResult { content, .. } => count_text_chars(content),
            _ => 0,
        })
        .sum()
}

fn collect_text(blocks: &[ContentBlock], out: &mut String) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => out.push_str(text),
            ContentBlock::ToolResult { content, .. } => collect_text(content, out),
            _ => {}
        }
    }
}

fn collect_media(blocks: &[ContentBlock], out: &mut Vec<ContentBlock>) {
    for block in blocks {
        match block {
            ContentBlock::Media { .. } => out.push(block.clone()),
            ContentBlock::ToolResult { content, .. } => collect_media(content, out),
            _ => {}
        }
    }
}

fn contains_media(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| match block {
        ContentBlock::Media { .. } => true,
        ContentBlock::ToolResult { content, .. } => contains_media(content),
        _ => false,
    })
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

fn format_head_tail(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let marker_chars = MIDDLE_OMITTED_MARKER.chars().count();
    if max_chars <= marker_chars + 8 {
        return take_head_chars(text, max_chars).to_string();
    }
    let content_budget = max_chars - marker_chars;
    let head_budget = ((content_budget * 3) / 5).max(1);
    let tail_budget = content_budget - head_budget;
    let head = take_head_chars(text, head_budget);
    let tail = take_tail_chars(text, tail_budget);
    format!("{head}{MIDDLE_OMITTED_MARKER}{tail}")
}

fn blob_handles_in(text: &str) -> Vec<String> {
    extract_context_handle_refs(text)
        .into_iter()
        .filter_map(|handle| match handle {
            ContextHandleRef::Blob(_) => Some(handle.canonical()),
            ContextHandleRef::SessionEntry(_) => None,
        })
        .collect()
}

/// Strip a trailing output-budget receipt line when we are already preserving
/// its `blob:<sha256>` handle in the microcompact footer so the tail preview
/// shows real output tail instead of duplicating the receipt.
fn strip_trailing_output_receipt(text: &str) -> &str {
    if let Some(pos) = text.rfind("\n[output truncated:") {
        let tail = &text[pos..];
        if !blob_handles_in(tail).is_empty() {
            return &text[..pos];
        }
    }
    text
}

fn truncate_blocks(blocks: &[ContentBlock], max_chars: usize) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
                failure,
            } => {
                let content = if count_text_chars(content) > max_chars {
                    let mut text = String::new();
                    collect_text(content, &mut text);
                    let existing_blobs = blob_handles_in(&text);
                    let truncated: String = text.chars().take(max_chars).collect();
                    let kept_blobs: HashSet<String> =
                        blob_handles_in(&truncated).into_iter().collect();
                    let missing_blobs: Vec<String> = existing_blobs
                        .into_iter()
                        .filter(|handle| !kept_blobs.contains(handle))
                        .collect();
                    let note = if missing_blobs.is_empty() {
                        format!("{truncated}\n[truncated]")
                    } else {
                        format!(
                            "{truncated}\n[truncated; full output recoverable via {}]",
                            missing_blobs.join(", ")
                        )
                    };
                    let mut kept = vec![ContentBlock::Text { text: note }];
                    // Media are attachments rather than verbose text: truncation
                    // shortens the textual part and keeps the media payloads.
                    collect_media(content, &mut kept);
                    kept
                } else {
                    // Recurse so ToolResults nested inside content are walked too.
                    truncate_blocks(content, max_chars)
                };
                ContentBlock::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    content,
                    is_error: *is_error,
                    synthetic: *synthetic,
                    failure: failure.clone(),
                }
            }
            other => other.clone(),
        })
        .collect()
}

fn truncate_message(message: &Message, max_chars: usize) -> Message {
    let mut cloned = message.clone();
    cloned.content = truncate_blocks(&message.content, max_chars);
    cloned
}

/// Purely in-memory micro compaction: keep the last `keep_turns` user-initiated
/// turns intact and truncate oversized tool results in older messages. No
/// session entry is written; the result is deterministic for identical input.
/// Any `blob:<sha256>` artifact receipts in truncated tool outputs are
/// preserved so externalized outputs remain recoverable.
pub fn microcompact_messages(messages: &[Message], config: &MicroCompactionConfig) -> Vec<Message> {
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, message)| {
            (message.role == Role::User
                && !is_synthetic_summary_message(message)
                && !is_subagent_notification_message(message)
                && !is_task_notification_message(message))
            .then_some(idx)
        })
        .collect();

    let protected_start = if config.keep_turns == 0 {
        // No turn kept intact: every message is eligible for truncation.
        messages.len()
    } else if user_indices.len() <= config.keep_turns {
        // Fewer turns than requested: nothing changes.
        return messages.to_vec();
    } else {
        user_indices[user_indices.len() - config.keep_turns]
    };

    messages
        .iter()
        .enumerate()
        .map(|(idx, message)| {
            if idx >= protected_start {
                message.clone()
            } else {
                truncate_message(message, config.max_tool_result_chars)
            }
        })
        .collect()
}

fn message_tool_result_ids(message: &Message) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect()
}

fn message_tool_call_ids(message: &Message) -> HashSet<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

/// Group transcript messages containing tool results into chronological tool
/// batches. Consecutive tool-result messages answering the same immediately
/// preceding `Assistant` tool-call turn belong to one batch; `Role::User` and
/// `SubagentNotification` messages never count as tool batches.
fn collect_tool_batches(messages: &[Message]) -> Vec<Vec<usize>> {
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut active_assistant_calls: Option<HashSet<&str>> = None;
    let mut active_batch_open = false;

    for (idx, message) in messages.iter().enumerate() {
        let result_ids = message_tool_result_ids(message);
        if !result_ids.is_empty() {
            let same_batch = active_batch_open
                && active_assistant_calls.as_ref().is_some_and(|calls| {
                    !calls.is_empty() && result_ids.iter().all(|id| calls.contains(id))
                });
            if same_batch && let Some(last) = batches.last_mut() {
                last.push(idx);
            } else {
                batches.push(vec![idx]);
                active_batch_open = active_assistant_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty());
            }
            continue;
        }

        if message.role == Role::Assistant {
            let calls = message_tool_call_ids(message);
            active_assistant_calls = (!calls.is_empty()).then_some(calls);
            active_batch_open = false;
        } else {
            active_batch_open = false;
        }
    }

    batches
}

/// Count chronological tool batches in `messages` using the same grouping rules
/// as [`microcompact_tool_batches`].
pub fn count_tool_batches(messages: &[Message]) -> usize {
    collect_tool_batches(messages).len()
}

fn compact_tool_result_text(
    full_text: &str,
    original_chars: usize,
    max_chars: usize,
    entry_id: Option<String>,
) -> Option<String> {
    let existing_blobs = blob_handles_in(full_text);
    // Recoverable compression invariant: never emit handle-less lossy
    // microcompact output. Skip the tool result verbatim when neither a
    // `blob:<sha256>` receipt nor a valid `entry:<id>` handle exists.
    let handles = if !existing_blobs.is_empty() {
        existing_blobs.join(", ")
    } else {
        let valid_id = entry_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())?;
        format!("entry:{valid_id}")
    };

    let footer = format!(
        "\n[microcompacted: showing preview of {original_chars} chars; full output recoverable via {handles}]"
    );
    let footer_chars = footer.chars().count();

    let preview_source = if existing_blobs.is_empty() {
        full_text
    } else {
        strip_trailing_output_receipt(full_text)
    };

    let compacted = if max_chars > footer_chars + 16 {
        let preview_budget = max_chars - footer_chars;
        let preview = format_head_tail(preview_source, preview_budget);
        format!("{preview}{footer}")
    } else if footer_chars < original_chars {
        let remaining = max_chars.saturating_sub(footer_chars);
        if remaining > 0 {
            let preview = format_head_tail(preview_source, remaining);
            format!("{preview}{footer}")
        } else {
            footer.trim_start_matches('\n').to_string()
        }
    } else {
        return None;
    };

    if compacted.chars().count() < original_chars {
        Some(compacted)
    } else {
        None
    }
}

fn compact_message_tool_results<F>(
    msg_idx: usize,
    message: &Message,
    config: &MicroCompactionConfig,
    is_compactable: &F,
    entry_id_for_result: &impl Fn(usize, &str, &str) -> Option<String>,
    compacted_count: &mut usize,
) -> Message
where
    F: Fn(&str) -> bool,
{
    let mut cloned = message.clone();
    cloned.content = message
        .content
        .iter()
        .enumerate()
        .map(|(blk_idx, block)| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
                failure,
            } => {
                if (config.protect_errors && *is_error)
                    || contains_media(content)
                    || !is_compactable(tool_name.as_deref().unwrap_or(""))
                {
                    return block.clone();
                }

                let original_chars = count_text_chars(content);
                if original_chars <= config.max_tool_result_chars {
                    return block.clone();
                }

                let block_path = blk_idx.to_string();
                let mut full_text = String::new();
                collect_text(content, &mut full_text);
                let Some(compacted_text) = compact_tool_result_text(
                    &full_text,
                    original_chars,
                    config.max_tool_result_chars,
                    entry_id_for_result(msg_idx, &block_path, tool_call_id),
                ) else {
                    return block.clone();
                };

                *compacted_count += 1;
                ContentBlock::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    content: vec![ContentBlock::Text {
                        text: compacted_text,
                    }],
                    is_error: *is_error,
                    synthetic: *synthetic,
                    failure: failure.clone(),
                }
            }
            other => other.clone(),
        })
        .collect();
    cloned
}

fn index_block_tool_result_entry_ids(
    blocks: &[ContentBlock],
    entry_id: &EntryId,
    out: &mut HashMap<String, EntryId>,
) {
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } = block
        {
            if !tool_call_id.is_empty() {
                out.insert(tool_call_id.clone(), entry_id.clone());
            }
            index_block_tool_result_entry_ids(content, entry_id, out);
        }
    }
}

/// Map every `tool_call_id` on `session`'s active branch to the backing
/// [`EntryId`] containing its [`ContentBlock::ToolResult`], for attaching
/// `entry:<id>` recovery handles during [`microcompact_tool_batches`].
pub fn index_tool_result_entry_ids(
    session: &Session,
) -> Result<HashMap<String, EntryId>, LoomError> {
    let mut call_entry_ids = HashMap::new();
    for entry in session.current_path()? {
        if let EntryKind::Message { message } = &entry.kind {
            index_block_tool_result_entry_ids(&message.content, &entry.id, &mut call_entry_ids);
        }
    }
    Ok(call_entry_ids)
}

/// Batch-based, request-only microcompaction:
///
/// - Protects the most recent `config.keep_batches` tool batches (default 5);
///   `Role::User` and `SubagentNotification` messages never evict tool batches.
/// - Protects error tool results (`config.protect_errors`), any tool result
///   containing `ContentBlock::Media`, and any tool where `is_compactable`
///   returns `false`.
/// - Keeps a head+tail preview while preserving existing `blob:<sha256>`
///   receipts or attaching `entry:<entry_id>` recovery handles.
/// - Applies changes only when estimated savings reach
///   `config.min_savings_tokens` (default 8,000), avoiding pointless epoch churn.
pub fn microcompact_tool_batches<F>(
    messages: &[Message],
    config: &MicroCompactionConfig,
    is_compactable: F,
    entry_id_for_call: impl Fn(&str) -> Option<String>,
) -> MicroCompactionOutcome
where
    F: Fn(&str) -> bool,
{
    microcompact_tool_batches_with_positions(
        messages,
        config,
        is_compactable,
        |_msg_idx, _block_path, call_id| entry_id_for_call(call_id),
    )
}

/// Like [`microcompact_tool_batches`], supplying `(message_index, block_path,
/// tool_call_id)` to `entry_id_for_result` so distinct `ToolResult` entries
/// that reuse the same `tool_call_id` resolve their own exact `entry:<id>`
/// recovery handles without collision.
pub fn microcompact_tool_batches_with_positions<F>(
    messages: &[Message],
    config: &MicroCompactionConfig,
    is_compactable: F,
    entry_id_for_result: impl Fn(usize, &str, &str) -> Option<String>,
) -> MicroCompactionOutcome
where
    F: Fn(&str) -> bool,
{
    let batches = collect_tool_batches(messages);
    let batch_count = batches.len();
    if batch_count <= config.keep_batches {
        return MicroCompactionOutcome {
            messages: messages.to_vec(),
            compacted_count: 0,
            saved_tokens: 0,
            applied: false,
            earliest_compacted_msg_idx: None,
            batch_count,
        };
    }

    let cutoff = batch_count - config.keep_batches;
    let eligible_indices: HashSet<usize> = batches[..cutoff]
        .iter()
        .flat_map(|batch| batch.iter().copied())
        .collect();

    let mut compacted_count = 0usize;
    let mut earliest_compacted_msg_idx = None;
    let candidate: Vec<Message> = messages
        .iter()
        .enumerate()
        .map(|(idx, message)| {
            if eligible_indices.contains(&idx) {
                let before = compacted_count;
                let updated = compact_message_tool_results(
                    idx,
                    message,
                    config,
                    &is_compactable,
                    &entry_id_for_result,
                    &mut compacted_count,
                );
                if compacted_count > before && earliest_compacted_msg_idx.is_none() {
                    earliest_compacted_msg_idx = Some(idx);
                }
                updated
            } else {
                message.clone()
            }
        })
        .collect();

    if compacted_count == 0 {
        return MicroCompactionOutcome {
            messages: messages.to_vec(),
            compacted_count: 0,
            saved_tokens: 0,
            applied: false,
            earliest_compacted_msg_idx: None,
            batch_count,
        };
    }

    let before_tokens = estimate_messages_tokens(messages);
    let after_tokens = estimate_messages_tokens(&candidate);
    let saved_tokens = before_tokens.saturating_sub(after_tokens);

    if saved_tokens < config.min_savings_tokens {
        return MicroCompactionOutcome {
            messages: messages.to_vec(),
            compacted_count: 0,
            saved_tokens: 0,
            applied: false,
            earliest_compacted_msg_idx: None,
            batch_count,
        };
    }

    MicroCompactionOutcome {
        messages: candidate,
        compacted_count,
        saved_tokens,
        applied: true,
        earliest_compacted_msg_idx,
        batch_count,
    }
}
