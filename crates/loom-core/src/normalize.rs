//! Request-only normalization for provider-bound message projections.
//!
//! Session logs keep interrupted (`Error` / `Cancelled`) turns and raw history
//! for auditing. Before a request reaches a model provider, this pass filters
//! interrupted assistant turns, drops orphaned or duplicate tool results, and
//! pairs any unanswered tool calls on retained assistant messages with
//! synthetic error results so providers never receive malformed tool framing.

use std::collections::{HashMap, HashSet};

use crate::message::{ContentBlock, Message, Role, StopReason};

const INTERRUPTED_TOOL_RESULT_MESSAGE: &str =
    "Tool execution was interrupted before a result was recorded.";

fn is_interrupted_assistant(message: &Message) -> bool {
    message.role == Role::Assistant
        && matches!(
            message.stop_reason,
            Some(StopReason::Error | StopReason::Cancelled)
        )
}

fn is_valid_tool_call(id: &str, name: &str) -> bool {
    !id.trim().is_empty() && !name.trim().is_empty()
}

fn is_tool_result_block(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::ToolResult { .. })
}

fn has_tool_result_block(message: &Message) -> bool {
    message.content.iter().any(is_tool_result_block)
}

fn synthetic_interrupted_result(id: &str, name: &str) -> ContentBlock {
    ContentBlock::tool_result(
        id,
        Some(name.to_string()),
        vec![ContentBlock::text(INTERRUPTED_TOOL_RESULT_MESSAGE)],
        true,
    )
}

/// Normalize a request-only message slice in place before sending it to a
/// model provider. Does not alter persisted session logs or working transcripts.
///
/// Rules applied in a single pass:
/// 1. Drop `Role::Assistant` messages with `StopReason::Error` or
///    `StopReason::Cancelled`. Because the dropped turn still terminates any
///    preceding assistant tool-result run, subsequent turns that reuse the same
///    `tool_call_id` never corrupt earlier completed turns.
/// 2. Drop `ContentBlock::ToolResult` blocks belonging to dropped interrupted
///    turns, orphaned calls, or duplicate results for an already-answered call;
///    drop any message whose content becomes empty.
/// 3. On retained `Role::Assistant` messages, strip malformed `ToolCall`
///    blocks with empty/whitespace `id` or `name` (dropping the message if it
///    becomes empty).
/// 4. Pair every valid `ToolCall` on a retained assistant message with its
///    matching `ToolResult` from immediately following tool-result messages in
///    assistant source order; synthesize an error `ToolResult` for any call
///    that has no result before the next user or assistant message.
pub fn normalize_request_messages(messages: &mut Vec<Message>) {
    let mut out = Vec::with_capacity(messages.len());
    let mut iter = messages.drain(..).peekable();

    while let Some(mut message) = iter.next() {
        match message.role {
            Role::Assistant => {
                if is_interrupted_assistant(&message) {
                    continue;
                }
                message.content.retain(|block| match block {
                    ContentBlock::ToolCall { id, name, .. } => is_valid_tool_call(id, name),
                    _ => true,
                });
                if message.content.is_empty() {
                    continue;
                }

                let expected_calls: Vec<(String, String)> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall { id, name, .. } => Some((id.clone(), name.clone())),
                        _ => None,
                    })
                    .collect();
                out.push(message);

                if expected_calls.is_empty() {
                    continue;
                }

                let expected_ids: HashSet<String> =
                    expected_calls.iter().map(|(id, _)| id.clone()).collect();
                let mut matched_results: HashMap<String, ContentBlock> = HashMap::new();
                let mut extra_tool_blocks: Vec<ContentBlock> = Vec::new();
                let mut deferred_user_messages: Vec<Message> = Vec::new();

                while let Some(next) = iter.peek() {
                    let is_tool_run_msg = next.role == Role::Tool
                        || (next.role == Role::User && has_tool_result_block(next));
                    if !is_tool_run_msg {
                        break;
                    }
                    let mut next_msg = iter.next().expect("peeked message");
                    if next_msg.role == Role::Tool {
                        for block in next_msg.content {
                            match block {
                                ContentBlock::ToolResult {
                                    ref tool_call_id, ..
                                } => {
                                    if expected_ids.contains(tool_call_id)
                                        && !matched_results.contains_key(tool_call_id)
                                    {
                                        matched_results.insert(tool_call_id.clone(), block);
                                    }
                                }
                                other => extra_tool_blocks.push(other),
                            }
                        }
                    } else {
                        // A user-role message carrying tool results: peel any
                        // matching results into the tool turn and keep any
                        // non-tool-result blocks as a subsequent user message.
                        let mut remaining_user = Vec::new();
                        let original_user_content = std::mem::take(&mut next_msg.content);
                        for block in original_user_content {
                            match block {
                                ContentBlock::ToolResult {
                                    ref tool_call_id, ..
                                } => {
                                    if expected_ids.contains(tool_call_id)
                                        && !matched_results.contains_key(tool_call_id)
                                    {
                                        matched_results.insert(tool_call_id.clone(), block);
                                    }
                                }
                                other => remaining_user.push(other),
                            }
                        }
                        if !remaining_user.is_empty() {
                            let mut user_msg = next_msg;
                            user_msg.content = remaining_user;
                            deferred_user_messages.push(user_msg);
                            break;
                        }
                    }
                }

                let mut paired_blocks =
                    Vec::with_capacity(expected_calls.len() + extra_tool_blocks.len());
                for (id, name) in expected_calls {
                    let block = matched_results
                        .remove(&id)
                        .unwrap_or_else(|| synthetic_interrupted_result(&id, &name));
                    paired_blocks.push(block);
                }
                paired_blocks.extend(extra_tool_blocks);
                out.push(Message::tool_results(paired_blocks));
                out.extend(deferred_user_messages);
            }
            Role::Tool => {
                // Any ToolResult encountered outside an assistant tool-call run
                // is either orphaned, duplicate, or belonged to a stripped
                // interrupted assistant message.
                message.content.retain(|block| !is_tool_result_block(block));
                if !message.content.is_empty() {
                    out.push(message);
                }
            }
            Role::User => {
                if has_tool_result_block(&message) {
                    message.content.retain(|block| !is_tool_result_block(block));
                    if message.content.is_empty() {
                        continue;
                    }
                }
                out.push(message);
            }
            Role::System => {
                out.push(message);
            }
        }
    }

    drop(iter);
    *messages = out;
}
