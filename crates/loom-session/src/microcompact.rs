use loom_core::{ContentBlock, Message, Role};

use crate::session::{is_subagent_notification_message, is_synthetic_summary_message};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicroCompactionConfig {
    pub keep_turns: usize,
    pub max_tool_result_chars: usize,
}

impl Default for MicroCompactionConfig {
    fn default() -> Self {
        Self {
            keep_turns: 2,
            max_tool_result_chars: 2000,
        }
    }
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
            } => {
                let content = if count_text_chars(content) > max_chars {
                    let mut text = String::new();
                    collect_text(content, &mut text);
                    let truncated: String = text.chars().take(max_chars).collect();
                    let mut kept = vec![ContentBlock::Text {
                        text: format!("{truncated}\n[truncated]"),
                    }];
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
pub fn microcompact_messages(messages: &[Message], config: &MicroCompactionConfig) -> Vec<Message> {
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, message)| {
            (message.role == Role::User
                && !is_synthetic_summary_message(message)
                && !is_subagent_notification_message(message))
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
