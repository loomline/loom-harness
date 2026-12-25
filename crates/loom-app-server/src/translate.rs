use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use loom_core::{
    AgentEndReason, AgentEvent, ArtifactRef, ContentBlock, LoomError, MediaKind, MediaSource, Role,
    StopReason, ToolResult, Usage,
};
use loom_protocol::{ContextUsage, MessageDelta, SessionEvent, ToolUpdate, TruncatedOutput};
use uuid::Uuid;

const TRUNCATION_MARKER: &str = "full output stored as artifact ";

/// Hard cap for each text block in a `tool_end` event: large tool output stays
/// in the session transcript/artifact store, and the event carries at most a
/// head+tail preview so one tool result cannot overflow the 4 MiB frame limit.
const TOOL_PREVIEW_BYTES: usize = 32 * 1024;

/// Stateful translation of one turn's core [`AgentEvent`] stream into
/// protocol [`SessionEvent`]s. Owns the assistant message id across deltas,
/// tracks tool start times for durations, and closes open turns with a
/// terminal `turn_end` carrying the end reason.
pub struct Translator {
    turn_id: String,
    index: Arc<AtomicUsize>,
    turn_open: bool,
    current_message_id: Option<String>,
    last_usage: Option<Usage>,
    last_stop_reason: Option<StopReason>,
    pending_turn_end: Option<PendingTurnEnd>,
    tool_starts: HashMap<String, Instant>,
    agent_end_emitted: bool,
    context_window: Option<u64>,
    /// When false (parent sessions), backend user-message echoes are dropped
    /// because the app-server synthesizes them for prompts and follow-ups.
    /// Child event forwarding sets this true so child prompts and steered
    /// inputs are visible in the child transcript.
    include_user_messages: bool,
}

struct PendingTurnEnd {
    index: usize,
    usage: Option<Usage>,
    stop_reason: Option<StopReason>,
}

impl Translator {
    pub fn new(turn_id: String, index: Arc<AtomicUsize>) -> Self {
        Self {
            turn_id,
            index,
            turn_open: false,
            current_message_id: None,
            last_usage: None,
            last_stop_reason: None,
            pending_turn_end: None,
            tool_starts: HashMap::new(),
            agent_end_emitted: false,
            context_window: None,
            include_user_messages: false,
        }
    }

    /// Translator for forwarded child/subagent sessions, which have no
    /// app-server prompt synthesis to emit their user messages.
    pub fn for_child(turn_id: String, index: Arc<AtomicUsize>) -> Self {
        let mut translator = Self::new(turn_id, index);
        translator.include_user_messages = true;
        translator
    }

    pub fn with_context_window(mut self, context_window: Option<u64>) -> Self {
        self.context_window = context_window;
        self
    }

    fn context_for(&self, usage: Option<&Usage>) -> Option<ContextUsage> {
        let context_window = self.context_window?;
        let usage = usage?;
        Some(ContextUsage {
            prompt_tokens: usage.prompt_tokens(),
            context_window,
        })
    }

    pub fn translate(&mut self, event: &AgentEvent) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        if !matches!(event, AgentEvent::TurnEnd { .. })
            && let Some(pending) = self.pending_turn_end.take()
        {
            // The core loop emits turn_end without an end reason before
            // agent_end; hold it until the next event so abnormal terminal
            // turns can carry their reason on the final turn_end.
            let reason = match event {
                AgentEvent::AgentEnd { reason } => match reason {
                    AgentEndReason::Cancelled | AgentEndReason::Error => Some(reason.clone()),
                    AgentEndReason::Completed
                    | AgentEndReason::MaxTurns
                    | AgentEndReason::Suspended => None,
                },
                AgentEvent::Error { .. } => Some(AgentEndReason::Error),
                _ => None,
            };
            events.push(self.turn_end_event(pending, reason));
        }
        let translated = match event {
            AgentEvent::AgentStart => vec![SessionEvent::AgentStart],
            AgentEvent::TurnStart { turn } => {
                self.index.store(*turn, Ordering::SeqCst);
                self.turn_open = true;
                // Usage and stop reason belong to the turn that produced the
                // last assistant message; a new turn must not inherit them.
                self.last_usage = None;
                self.last_stop_reason = None;
                vec![SessionEvent::TurnStart {
                    turn_id: self.turn_id.clone(),
                    index: *turn,
                }]
            }
            AgentEvent::MessageStart { message } => {
                // Parent user messages are synthesized by the app-server for
                // prompts and follow-ups; backend echoes would duplicate them.
                if message.role == Role::User && !self.include_user_messages {
                    Vec::new()
                } else {
                    let message_id = Uuid::new_v4().simple().to_string();
                    self.current_message_id = Some(message_id.clone());
                    vec![SessionEvent::MessageStart {
                        message_id,
                        role: message.role,
                        turn_id: self.turn_id.clone(),
                    }]
                }
            }
            AgentEvent::MessageUpdate { delta } => {
                let message_id = self.ensure_message_id();
                vec![SessionEvent::MessageDelta {
                    message_id,
                    delta: MessageDelta::from(delta.clone()),
                }]
            }
            AgentEvent::MessageEnd { message } => {
                if message.role == Role::User && !self.include_user_messages {
                    return events;
                }
                let message_id = self
                    .current_message_id
                    .take()
                    .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
                // Tool-result messages carry no usage/stop reason; only the
                // assistant message should feed the turn's summary fields.
                let context = if message.role == Role::Assistant {
                    self.last_usage = message.usage;
                    self.last_stop_reason = message.stop_reason.clone();
                    self.context_for(self.last_usage.as_ref())
                } else {
                    None
                };
                // The wire event must stay under the frame limit even when
                // the persisted message holds a multi-megabyte tool output or
                // inline base64 media. Only the transcript keeps the full body.
                let mut bounded = message.clone();
                bounded.content = preview_blocks(&message.content, message.role == Role::Tool);
                vec![SessionEvent::MessageEnd {
                    message_id,
                    message: bounded,
                    context,
                }]
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                self.tool_starts
                    .insert(tool_call_id.clone(), Instant::now());
                vec![SessionEvent::ToolStart {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: arguments.clone(),
                }]
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                update,
            } => {
                let parsed = parse_tool_update(update);
                vec![SessionEvent::ToolUpdate {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    update: parsed,
                }]
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                let duration_ms = self
                    .tool_starts
                    .remove(tool_call_id)
                    .map(|start| start.elapsed().as_millis() as u64);
                let truncated = find_truncation(result);
                let preview = preview_result(result);
                vec![SessionEvent::ToolEnd {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    result: preview,
                    is_error: *is_error,
                    error: result.error.clone(),
                    duration_ms,
                    truncated,
                }]
            }
            AgentEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
            } => vec![SessionEvent::RetryStart {
                attempt: *attempt,
                delay_ms: *delay_ms,
                reason: reason.clone(),
                status_code: reason
                    .details
                    .as_ref()
                    .and_then(|details| details.get("http_status"))
                    .and_then(|value| value.as_u64())
                    .and_then(|value| u16::try_from(value).ok()),
                provider_code: reason.provider_code.clone(),
            }],
            AgentEvent::RetryEnd { attempt, outcome } => vec![SessionEvent::RetryEnd {
                attempt: *attempt,
                outcome: *outcome,
            }],
            AgentEvent::CompactionStart { trigger } => {
                vec![SessionEvent::CompactionStart {
                    trigger: trigger.clone(),
                }]
            }
            AgentEvent::CompactionEnd {
                trigger,
                outcome,
                error,
            } => vec![SessionEvent::CompactionEnd {
                trigger: trigger.clone(),
                outcome: *outcome,
                error: error.clone(),
                context: None,
            }],
            AgentEvent::TurnEnd { turn } => {
                self.turn_open = false;
                self.pending_turn_end = Some(PendingTurnEnd {
                    index: *turn,
                    usage: self.last_usage,
                    stop_reason: self.last_stop_reason.clone(),
                });
                Vec::new()
            }
            AgentEvent::AgentEnd { reason } => {
                self.agent_end_emitted = true;
                let mut events = Vec::new();
                if self.turn_open {
                    self.turn_open = false;
                    let index = self.index.load(Ordering::SeqCst);
                    // Only terminal abnormal ends are attributed to the
                    // synthesized turn_end; normal completion leaves reason unset.
                    let reason = match reason {
                        AgentEndReason::Cancelled | AgentEndReason::Error => Some(reason.clone()),
                        AgentEndReason::Completed
                        | AgentEndReason::MaxTurns
                        | AgentEndReason::Suspended => None,
                    };
                    events.push(SessionEvent::TurnEnd {
                        turn_id: self.turn_id.clone(),
                        index,
                        usage: self.last_usage,
                        stop_reason: self.last_stop_reason.clone(),
                        reason,
                        context: self.context_for(self.last_usage.as_ref()),
                    });
                }
                events.push(SessionEvent::AgentEnd {
                    reason: reason.clone(),
                });
                events
            }
            AgentEvent::Error { error } => vec![SessionEvent::Error {
                error: error.clone(),
                turn_id: Some(self.turn_id.clone()),
            }],
            AgentEvent::BoundaryEntries { .. } => Vec::new(),
            AgentEvent::Custom(data) => vec![SessionEvent::Custom { data: data.clone() }],
        };
        events.extend(translated);
        events
    }

    fn turn_end_event(
        &self,
        pending: PendingTurnEnd,
        reason: Option<AgentEndReason>,
    ) -> SessionEvent {
        SessionEvent::TurnEnd {
            turn_id: self.turn_id.clone(),
            index: pending.index,
            usage: pending.usage,
            stop_reason: pending.stop_reason,
            reason,
            context: self.context_for(pending.usage.as_ref()),
        }
    }

    /// Events emitted when `run_turn` itself fails (as opposed to a provider
    /// error streamed as an event): `error`, a closing `turn_end` with reason
    /// `error` if a turn is open, and `agent_end`.
    pub fn fail(&mut self, error: LoomError) -> Vec<SessionEvent> {
        let mut events = vec![SessionEvent::Error {
            error,
            turn_id: Some(self.turn_id.clone()),
        }];
        if let Some(pending) = self.pending_turn_end.take() {
            events.push(self.turn_end_event(pending, Some(AgentEndReason::Error)));
        } else if self.turn_open {
            self.turn_open = false;
            let index = self.index.load(Ordering::SeqCst);
            events.push(SessionEvent::TurnEnd {
                turn_id: self.turn_id.clone(),
                index,
                usage: self.last_usage,
                stop_reason: self.last_stop_reason.clone(),
                reason: Some(AgentEndReason::Error),
                context: self.context_for(self.last_usage.as_ref()),
            });
        }
        // A backend may emit a terminal agent_end and then fail afterwards
        // (for example when persisting a later entry fails). Clients treat
        // agent_end as the end of the run, so do not synthesize a second one.
        if !self.agent_end_emitted {
            self.agent_end_emitted = true;
            events.push(SessionEvent::AgentEnd {
                reason: AgentEndReason::Error,
            });
        }
        events
    }

    fn ensure_message_id(&mut self) -> String {
        self.current_message_id.clone().unwrap_or_else(|| {
            let id = Uuid::new_v4().simple().to_string();
            self.current_message_id = Some(id.clone());
            id
        })
    }
}

/// Maps the host's tool progress payload onto the protocol update shape,
/// falling back to opaque `progress` for unknown payloads.
fn parse_tool_update(update: &serde_json::Value) -> ToolUpdate {
    serde_json::from_value(update.clone()).unwrap_or_else(|_| ToolUpdate::Progress {
        data: update.clone(),
    })
}

fn find_truncation(result: &ToolResult) -> Option<TruncatedOutput> {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .find_map(parse_truncation_note)
}

/// Trims overly large text blocks in a tool result to a head+tail preview so
/// the `tool_end` frame stays well under the protocol frame limit. Smaller
/// results are returned unchanged; machine-readable `structured_output` is
/// preserved alongside the preview.
fn preview_result(result: &ToolResult) -> ToolResult {
    ToolResult {
        content: preview_blocks(&result.content, true),
        is_error: result.is_error,
        error: result.error.clone(),
        structured_output: result.structured_output.clone(),
    }
}

/// Bounds the content blocks carried by wire events. Text previews are
/// opt-in because only tool results are trimmed; oversized inline base64
/// media is always replaced with a text placeholder so no wire frame can
/// carry a multi-megabyte payload.
fn preview_blocks(blocks: &[ContentBlock], preview_text: bool) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => ContentBlock::Text {
                text: if preview_text {
                    preview_text_value(text)
                } else {
                    text.clone()
                },
            },
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
            } => ContentBlock::ToolResult {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                content: preview_blocks(content, preview_text),
                is_error: *is_error,
                synthetic: *synthetic,
            },
            _ => preview_media(block).unwrap_or_else(|| block.clone()),
        })
        .collect()
}

fn preview_text_value(text: &str) -> String {
    if text.len() <= TOOL_PREVIEW_BYTES.saturating_mul(2) {
        return text.to_string();
    }
    // Bound the preview by bytes on UTF-8 char boundaries so multi-byte
    // text cannot inflate the frame past the documented 32 KiB budget.
    let mut head_end = TOOL_PREVIEW_BYTES;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - TOOL_PREVIEW_BYTES;
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    format!(
        "{head}\n[... output preview truncated: showing first and last {TOOL_PREVIEW_BYTES} bytes; full output is in the session transcript ...]\n{tail}"
    )
}

fn preview_media(block: &ContentBlock) -> Option<ContentBlock> {
    let ContentBlock::Media {
        kind,
        media_type,
        source: MediaSource::Base64 { data },
        ..
    } = block
    else {
        return None;
    };
    if data.len() <= TOOL_PREVIEW_BYTES {
        return None;
    }
    let kind = match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::File => "file",
    };
    let media_type: String = media_type.chars().take(64).collect();
    Some(ContentBlock::Text {
        text: format!(
            "[... {kind} media block omitted from wire preview: {media_type} ({} base64 bytes) ...]",
            data.len()
        ),
    })
}

/// Extracts the artifact reference from the output-budget truncation note:
/// `full output stored as artifact {id} at {location} ({bytes} bytes)]`.
fn parse_truncation_note(text: &str) -> Option<TruncatedOutput> {
    let start = text.find(TRUNCATION_MARKER)? + TRUNCATION_MARKER.len();
    let rest = &text[start..];
    let (id, rest) = rest.split_once(" at ")?;
    let end = rest.rfind(" (")?;
    let location = &rest[..end];
    let tail = &rest[end + 2..];
    let size_part = tail.split(" bytes)").next()?;
    let total_bytes: usize = size_part.trim().parse().ok()?;
    Some(TruncatedOutput {
        total_bytes,
        artifact_ref: ArtifactRef {
            id: id.trim().to_string(),
            location: location.to_string(),
            bytes: total_bytes,
            sha256: None,
        },
    })
}

#[cfg(test)]
mod tests;
