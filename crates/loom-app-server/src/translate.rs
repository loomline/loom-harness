use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use loom_core::observability::redact_text;
use loom_core::{
    AgentEndReason, AgentEvent, ArtifactRef, ContentBlock, ErrorVisibility, FailureRecord,
    LoomError, MediaKind, MediaSource, Role, StopReason, ToolFailure, ToolResult, Usage,
};
use loom_protocol::{ContextUsage, MessageDelta, SessionEvent, ToolUpdate, TruncatedOutput};
use uuid::Uuid;

const TRUNCATION_MARKER: &str = "full output stored as artifact ";

/// Hard cap for each text block in a `tool_end` event: large tool output stays
/// in the session transcript/artifact store, and the event carries at most a
/// head+tail preview so one tool result cannot overflow the 4 MiB frame limit.
const TOOL_PREVIEW_BYTES: usize = 32 * 1024;

/// Aggregate byte cap across all content blocks in one `tool_end` or tool
/// `message_end` event. Chosen so even worst-case 6x JSON control-character
/// escaping stays safely below [`loom_protocol::DEFAULT_MAX_FRAME_BYTES`].
const TOOL_PREVIEW_TOTAL_BYTES: usize = 256 * 1024;

/// Hard JSON-serialized byte cap for `ToolResult.structured_output` on the wire.
const STRUCTURED_OUTPUT_PREVIEW_BYTES: usize = 128 * 1024;

/// Aggregate byte cap across content blocks in non-tool `message_end` events.
/// Worst-case 6x JSON escaping stays safely below the 4 MiB frame limit.
const MESSAGE_PREVIEW_TOTAL_BYTES: usize = 512 * 1024;

/// Fixed per-block overhead charged against the aggregate wire preview budget
/// so thousands of tiny blocks cannot bypass the cap via JSON syntax overhead.
const BLOCK_OVERHEAD_BYTES: usize = 32;

/// Reserved bytes inside the aggregate preview budget so an omission trailer
/// block never pushes total serialized content past the budget.
const OMISSION_NOTICE_RESERVE_BYTES: usize = 256;

/// Maximum raw byte length kept for `ToolResult.{tool_call_id, tool_name}`
/// metadata in wire preview events.
const MAX_PREVIEW_META_BYTES: usize = 1024;

const TRUNCATED_BUDGET_SUFFIX: &str = "\n[... output preview truncated: wire preview budget exhausted; full output is in the session transcript ...]";

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn json_serialized_len<T: serde::Serialize>(value: &T) -> usize {
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, value).map_or(usize::MAX, |()| counter.0)
}

/// Tracks the origin phase of `Role::User` events within a turn so app-server
/// prompt/steer echoes stay suppressed while `on_turn_end` and `before_settle`
/// hook injections are forwarded live to clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserMessagePhase {
    InitialPrompt,
    Steer,
    HookInjected,
}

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
    context_reset_by_compaction: bool,
    last_stop_reason: Option<StopReason>,
    pending_turn_end: Option<PendingTurnEnd>,
    tool_starts: HashMap<String, Instant>,
    agent_end_emitted: bool,
    context_window: Option<u64>,
    cache_tracker: loom_session::CacheMissTracker,
    /// When false (parent sessions), the initial caller prompt echo is dropped
    /// because the app-server synthesizes it; delivered steers and hook-injected
    /// user messages are forwarded live once the agent loop consumes them.
    /// Child event forwarding sets this true so all child user inputs appear.
    include_user_messages: bool,
    user_phase: UserMessagePhase,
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
            context_reset_by_compaction: false,
            last_stop_reason: None,
            pending_turn_end: None,
            tool_starts: HashMap::new(),
            agent_end_emitted: false,
            context_window: None,
            cache_tracker: loom_session::CacheMissTracker::new(),
            include_user_messages: false,
            user_phase: UserMessagePhase::InitialPrompt,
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

    pub fn with_cache_tracker(mut self, tracker: loom_session::CacheMissTracker) -> Self {
        self.cache_tracker = tracker;
        self
    }

    fn context_for(&self, usage: Option<&Usage>) -> Option<ContextUsage> {
        if self.context_reset_by_compaction {
            return None;
        }
        let context_window = self.context_window?;
        let usage = usage?;
        let snap = self.cache_tracker.snapshot();
        Some(ContextUsage {
            prompt_tokens: usage.prompt_tokens(),
            context_window,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            session_cache_read_tokens: snap
                .reported_cache
                .then_some(snap.session_cache_read_tokens),
            session_prompt_tokens: snap.reported_cache.then_some(snap.session_prompt_tokens),
            prev_prompt_tokens: snap.prev_prompt_tokens,
            missed_cache_tokens: snap.missed_cache_tokens,
            session_missed_cache_tokens: snap
                .reported_cache
                .then_some(snap.session_missed_cache_tokens),
        })
    }

    fn should_emit_user_message(&self) -> bool {
        self.include_user_messages || self.user_phase != UserMessagePhase::InitialPrompt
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
                if *turn > 1 {
                    self.user_phase = UserMessagePhase::Steer;
                }
                // Usage and stop reason belong to the turn that produced the
                // last assistant message; a new turn must not inherit them.
                self.last_usage = None;
                self.context_reset_by_compaction = false;
                self.last_stop_reason = None;
                vec![SessionEvent::TurnStart {
                    turn_id: self.turn_id.clone(),
                    index: *turn,
                }]
            }
            AgentEvent::MessageStart { message } => {
                if message.role == Role::Assistant {
                    self.user_phase = UserMessagePhase::HookInjected;
                }
                // Parent prompts and steers are synthesized by the app-server;
                // backend echoes would duplicate them. Hook-injected user
                // messages arrive in `HookInjected` phase and must pass through.
                if message.role == Role::User && !self.should_emit_user_message() {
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
                if message.role == Role::User {
                    let emit = self.should_emit_user_message();
                    if self.user_phase == UserMessagePhase::InitialPrompt {
                        self.user_phase = UserMessagePhase::HookInjected;
                    }
                    if !emit {
                        return events;
                    }
                }
                let message_id = self
                    .current_message_id
                    .take()
                    .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
                // Tool-result messages carry no usage/stop reason; only the
                // assistant message should feed the turn's summary fields.
                let context = if message.role == Role::Assistant {
                    self.last_usage = message.usage;
                    if let Some(usage) = message.usage.as_ref() {
                        self.cache_tracker.record_main(usage);
                    }
                    self.context_reset_by_compaction = false;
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
            } => {
                // On successful compaction the pre-compaction usage no longer
                // reflects the active context window; suppress stale context
                // projections while preserving `last_usage` for `turn_end.usage`.
                let tokens_before = match trigger {
                    loom_core::CompactionTrigger::Threshold { estimated_tokens } => {
                        u64::try_from(*estimated_tokens).ok()
                    }
                    _ => self.last_usage.as_ref().map(|u| u.prompt_tokens()),
                };
                let context = if *outcome == loom_core::CompactionOutcome::Compacted {
                    self.context_reset_by_compaction = true;
                    self.cache_tracker.reset_boundary();
                    let snap = self.cache_tracker.snapshot();
                    self.context_window.map(|context_window| ContextUsage {
                        prompt_tokens: 0,
                        context_window,
                        cache_read_input_tokens: None,
                        cache_creation_input_tokens: None,
                        session_cache_read_tokens: snap
                            .reported_cache
                            .then_some(snap.session_cache_read_tokens),
                        session_prompt_tokens: snap
                            .reported_cache
                            .then_some(snap.session_prompt_tokens),
                        prev_prompt_tokens: None,
                        missed_cache_tokens: None,
                        session_missed_cache_tokens: snap
                            .reported_cache
                            .then_some(snap.session_missed_cache_tokens),
                    })
                } else {
                    None
                };
                vec![SessionEvent::CompactionEnd {
                    trigger: trigger.clone(),
                    outcome: *outcome,
                    error: error.clone(),
                    context,
                    tokens_before,
                    summary: None,
                }]
            }
            AgentEvent::TurnEnd { turn } => {
                self.turn_open = false;
                self.user_phase = UserMessagePhase::HookInjected;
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

const MAX_FAILURE_MESSAGE_CHARS: usize = 1000;
const MAX_FAILURE_HINT_CHARS: usize = 240;
const MAX_FAILURE_CODE_CHARS: usize = 120;
const MAX_FAILURE_REQUEST_ID_CHARS: usize = 240;

fn redact_and_truncate(text: &str, max_chars: usize) -> String {
    let redacted = redact_text(text);
    if redacted.chars().count() <= max_chars {
        redacted
    } else {
        redacted.chars().take(max_chars).collect()
    }
}

/// Re-redact and bound [`ToolFailure`] metadata before placing it on wire
/// events so no credentials can escape even from unredacted tool constructions.
pub(crate) fn sanitize_tool_failure(failure: &ToolFailure) -> ToolFailure {
    ToolFailure {
        origin: failure.origin,
        kind: failure.kind,
        phase: failure.phase,
        retryable: failure.retryable,
        side_effect: failure.side_effect,
        code: failure
            .code
            .as_deref()
            .map(|code| redact_and_truncate(code, MAX_FAILURE_CODE_CHARS)),
        hint: failure
            .hint
            .as_deref()
            .map(|hint| redact_and_truncate(hint, MAX_FAILURE_HINT_CHARS)),
    }
}

/// Recursively sanitize every [`ToolFailure`] attached to `ContentBlock::ToolResult`
/// nodes (including nested results) before projecting messages onto the wire.
pub(crate) fn sanitize_tool_result_blocks(blocks: &mut [ContentBlock]) {
    for block in blocks {
        if let ContentBlock::ToolResult {
            content, failure, ..
        } = block
        {
            if let Some(record) = failure.as_mut() {
                *record = sanitize_tool_failure(record);
            }
            sanitize_tool_result_blocks(content);
        }
    }
}

/// Sanitize all `ContentBlock::ToolResult.failure` payloads in entries
/// returned by `Session::project_client_entries()`.
pub(crate) fn sanitize_projected_messages(entries: &mut [(Option<String>, loom_core::Message)]) {
    for (_, message) in entries {
        sanitize_tool_result_blocks(&mut message.content);
    }
}

/// Re-redact and bound a [`FailureRecord`] for client-facing snapshots.
/// `AuditOnly` records are omitted so internal host details never leak on the
/// wire.
pub(crate) fn sanitize_failure_record(record: &FailureRecord) -> Option<FailureRecord> {
    if record.visibility == ErrorVisibility::AuditOnly {
        return None;
    }
    Some(FailureRecord {
        origin: record.origin,
        kind: record.kind,
        phase: record.phase,
        retryable: record.retryable,
        disposition: record.disposition,
        side_effect: record.side_effect,
        visibility: record.visibility,
        code: record
            .code
            .as_deref()
            .map(|v| redact_and_truncate(v, MAX_FAILURE_CODE_CHARS)),
        provider_code: record
            .provider_code
            .as_deref()
            .map(|v| redact_and_truncate(v, MAX_FAILURE_CODE_CHARS)),
        http_status: record.http_status,
        retry_after_ms: record.retry_after_ms,
        request_id: record
            .request_id
            .as_deref()
            .map(|v| redact_and_truncate(v, MAX_FAILURE_REQUEST_ID_CHARS)),
        attempts: record.attempts,
        message: redact_and_truncate(&record.message, MAX_FAILURE_MESSAGE_CHARS),
        hint: record
            .hint
            .as_deref()
            .map(|v| redact_and_truncate(v, MAX_FAILURE_HINT_CHARS)),
        source: record
            .source
            .as_deref()
            .map(|v| redact_and_truncate(v, MAX_FAILURE_CODE_CHARS)),
    })
}

/// Trims overly large text blocks, enforces an aggregate byte budget across all
/// blocks, and drops oversized `structured_output` so the `tool_end` frame stays
/// well under [`loom_protocol::DEFAULT_MAX_FRAME_BYTES`]. Smaller results are
/// returned unchanged.
fn preview_result(result: &ToolResult) -> ToolResult {
    let mut content = preview_blocks(&result.content, true);
    let structured_output = match &result.structured_output {
        Some(value) => {
            let len = json_serialized_len(value);
            if len <= STRUCTURED_OUTPUT_PREVIEW_BYTES {
                Some(value.clone())
            } else {
                content.push(ContentBlock::text(format!(
                    "[... structured_output omitted from wire preview ({len} bytes); full output is in the session transcript ...]"
                )));
                None
            }
        }
        None => None,
    };
    ToolResult {
        content,
        is_error: result.is_error,
        synthetic: result.synthetic,
        error: result.error.clone(),
        failure: result.failure.as_ref().map(sanitize_tool_failure),
        structured_output,
    }
}

/// Bounds the content blocks carried by wire events. Text previews are
/// opt-in because only tool results are trimmed; oversized inline base64
/// media is always replaced with a text placeholder and an aggregate budget
/// caps total wire payload across sibling and nested blocks.
pub(crate) fn preview_blocks(blocks: &[ContentBlock], preview_text: bool) -> Vec<ContentBlock> {
    let budget = if preview_text {
        TOOL_PREVIEW_TOTAL_BYTES
    } else {
        MESSAGE_PREVIEW_TOTAL_BYTES
    };
    let mut remaining = budget.saturating_sub(OMISSION_NOTICE_RESERVE_BYTES);
    let (mut out, omitted) = preview_blocks_budgeted(blocks, preview_text, &mut remaining);
    if omitted > 0 {
        out.push(ContentBlock::text(format!(
            "[... output preview truncated: {omitted} additional block(s) omitted; full output is in the session transcript ...]"
        )));
    }
    out
}

fn preview_blocks_budgeted(
    blocks: &[ContentBlock],
    preview_text: bool,
    remaining: &mut usize,
) -> (Vec<ContentBlock>, usize) {
    let mut out = Vec::new();
    let mut omitted = 0usize;
    for block in blocks {
        if *remaining == 0 {
            omitted += 1;
            continue;
        }
        *remaining = remaining.saturating_sub(BLOCK_OVERHEAD_BYTES);
        match block {
            ContentBlock::Text { text } => {
                let candidate = if preview_text {
                    preview_text_value(text)
                } else {
                    text.clone()
                };
                let full = ContentBlock::Text { text: candidate };
                let full_len = json_serialized_len(&full);
                if full_len <= *remaining {
                    *remaining -= full_len;
                    out.push(full);
                } else {
                    let ContentBlock::Text { text: candidate } = full else {
                        unreachable!();
                    };
                    if let Some(truncated) = fit_truncated_text(&candidate, *remaining) {
                        *remaining = 0;
                        out.push(truncated);
                    } else {
                        *remaining = 0;
                        omitted += 1;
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
                let bounded_id =
                    truncate_utf8_prefix(tool_call_id, MAX_PREVIEW_META_BYTES).to_string();
                let bounded_name = tool_name
                    .as_deref()
                    .map(|name| truncate_utf8_prefix(name, MAX_PREVIEW_META_BYTES).to_string());
                let sanitized_failure = failure.as_ref().map(sanitize_tool_failure);
                let shell = ContentBlock::ToolResult {
                    tool_call_id: bounded_id.clone(),
                    tool_name: bounded_name.clone(),
                    content: Vec::new(),
                    is_error: *is_error,
                    synthetic: *synthetic,
                    failure: sanitized_failure.clone(),
                };
                let meta_len = json_serialized_len(&shell);
                if meta_len > *remaining {
                    *remaining = 0;
                    omitted += 1;
                    continue;
                }
                *remaining -= meta_len;
                let (nested, nested_omitted) =
                    preview_blocks_budgeted(content, preview_text, remaining);
                omitted += nested_omitted;
                out.push(ContentBlock::ToolResult {
                    tool_call_id: bounded_id,
                    tool_name: bounded_name,
                    content: nested,
                    is_error: *is_error,
                    synthetic: *synthetic,
                    failure: sanitized_failure,
                });
            }
            ContentBlock::Media {
                kind,
                media_type,
                source: MediaSource::Base64 { data },
                ..
            } => {
                let placeholder = preview_media(block);
                if let Some(placeholder) = placeholder {
                    let size = json_serialized_len(&placeholder);
                    if size <= *remaining {
                        *remaining -= size;
                        out.push(placeholder);
                    } else {
                        *remaining = 0;
                        omitted += 1;
                    }
                } else {
                    let size = json_serialized_len(block);
                    if size <= *remaining {
                        *remaining -= size;
                        out.push(block.clone());
                    } else {
                        let fallback = media_omitted_placeholder(*kind, media_type, data.len());
                        let fallback_size = json_serialized_len(&fallback);
                        if fallback_size <= *remaining {
                            *remaining -= fallback_size;
                            out.push(fallback);
                        } else {
                            *remaining = 0;
                            omitted += 1;
                        }
                    }
                }
            }
            _ => {
                let size = json_serialized_len(block);
                if size <= *remaining {
                    *remaining -= size;
                    out.push(block.clone());
                } else {
                    *remaining = 0;
                    omitted += 1;
                }
            }
        }
    }
    (out, omitted)
}

fn fit_truncated_text(candidate: &str, max_json_bytes: usize) -> Option<ContentBlock> {
    let min_block = ContentBlock::Text {
        text: TRUNCATED_BUDGET_SUFFIX.to_string(),
    };
    if json_serialized_len(&min_block) > max_json_bytes {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = candidate.len().min(max_json_bytes);
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let prefix = truncate_utf8_prefix(candidate, mid);
        let probe = ContentBlock::Text {
            text: format!("{prefix}{TRUNCATED_BUDGET_SUFFIX}"),
        };
        if json_serialized_len(&probe) <= max_json_bytes {
            best = prefix.len();
            if mid == hi {
                break;
            }
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    Some(ContentBlock::Text {
        text: format!(
            "{}{TRUNCATED_BUDGET_SUFFIX}",
            truncate_utf8_prefix(candidate, best)
        ),
    })
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn media_omitted_placeholder(kind: MediaKind, media_type: &str, byte_len: usize) -> ContentBlock {
    let kind = match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::File => "file",
    };
    let media_type: String = media_type.chars().take(64).collect();
    ContentBlock::Text {
        text: format!(
            "[... {kind} media block omitted from wire preview: {media_type} ({byte_len} base64 bytes) ...]"
        ),
    }
}

fn preview_text_value(text: &str) -> String {
    if text.len() <= TOOL_PREVIEW_BYTES.saturating_mul(2) {
        return text.to_string();
    }
    // Bound the preview by bytes on UTF-8 char boundaries so multi-byte
    // text cannot inflate the frame past the documented 32 KiB budget.
    let head = truncate_utf8_prefix(text, TOOL_PREVIEW_BYTES);
    let mut tail_start = text.len() - TOOL_PREVIEW_BYTES;
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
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
    Some(media_omitted_placeholder(*kind, media_type, data.len()))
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
mod cache_tests;
#[cfg(test)]
mod tests;
