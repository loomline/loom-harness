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
    ContentBlock::synthetic_tool_result(
        id,
        Some(name.to_string()),
        vec![ContentBlock::text(INTERRUPTED_TOOL_RESULT_MESSAGE)],
        true,
    )
}

fn relocated_user_message(
    content: Vec<ContentBlock>,
    provenance: Option<crate::message::MessageProvenance>,
) -> Message {
    let mut user = Message::new(Role::User, content);
    user.provenance = provenance;
    user
}

/// Normalize a request-only message slice in place before sending it to a
/// model provider. Does not alter persisted session logs or working transcripts.
///
/// Rules applied in a single idempotent pass:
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
///    matching `ToolResult` from following `Role::Tool` and `Role::User`
///    messages up to the next `Role::Assistant` or `Role::System` message,
///    preserving real tool results (including real errors) across intervening
///    `Role::User` messages and mixed `Role::User(Text + ToolResult)` messages;
///    defer intervening user content to immediately after the paired
///    `Role::Tool` message in original relative order, and synthesize a
///    `synthetic: true` error `ToolResult` for any call left unanswered.
/// 5. Never leave top-level non-`ToolResult` blocks on `Role::Tool`; relocate
///    them into a `Role::User` message (preserving `provenance`) so providers
///    never silently drop them.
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
                let mut deferred_user_messages: Vec<Message> = Vec::new();

                // Scan across following Tool and User messages up to the next
                // Assistant (even an interrupted one) or System boundary so
                // real ToolResults are never overwritten by synthetic errors
                // when user text intervenes.
                while let Some(next) = iter.peek() {
                    if !matches!(next.role, Role::Tool | Role::User) {
                        break;
                    }
                    let mut next_msg = iter.next().expect("peeked message");
                    if next_msg.role == Role::Tool {
                        let provenance = next_msg.provenance.take();
                        let mut extra_tool_blocks = Vec::new();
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
                        if !extra_tool_blocks.is_empty() {
                            deferred_user_messages
                                .push(relocated_user_message(extra_tool_blocks, provenance));
                        }
                    } else if !has_tool_result_block(&next_msg) {
                        deferred_user_messages.push(next_msg);
                    } else {
                        // A user-role message carrying tool results: peel any
                        // matching results into the tool turn, keep any
                        // non-tool-result blocks as a deferred user message,
                        // and keep scanning for remaining calls in the batch.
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
                            next_msg.content = remaining_user;
                            deferred_user_messages.push(next_msg);
                        }
                    }
                }

                let mut paired_blocks = Vec::with_capacity(expected_calls.len());
                for (id, name) in expected_calls {
                    let block = matched_results
                        .remove(&id)
                        .unwrap_or_else(|| synthetic_interrupted_result(&id, &name));
                    paired_blocks.push(block);
                }
                out.push(Message::tool_results(paired_blocks));
                out.extend(deferred_user_messages);
            }
            Role::Tool => {
                // Any ToolResult encountered outside an assistant tool-call run
                // is either orphaned, duplicate, or belonged to a stripped
                // interrupted assistant message. Relocate any remaining
                // non-ToolResult blocks onto Role::User so providers do not
                // drop them.
                message.content.retain(|block| !is_tool_result_block(block));
                if !message.content.is_empty() {
                    out.push(relocated_user_message(message.content, message.provenance));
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
