//! Live session-event projection onto [`Transcript`] cells.

use loom_app_client::{
    CompactionOutcome, CompactionTrigger, LoomError, RetryOutcome, Role, ToolResult,
};
use loom_protocol::{MessageDelta, SessionEvent, ToolUpdate};
use serde_json::Value;

use crate::markdown::MarkdownCache;
use crate::tool::ToolStatus;

use super::cell::{AssistantPart, CellKind, NoticeLevel};
use super::descriptors;
use super::{
    ActiveMessage, BlockSlot, PartKind, Transcript, assistant_parts, extract_content_output,
    user_cell_kind,
};

impl Transcript {
    pub(super) fn apply_event_inner(&mut self, event: &SessionEvent) -> bool {
        match event {
            SessionEvent::MessageStart {
                message_id, role, ..
            } => {
                if *role != Role::Assistant {
                    return false;
                }
                let cell_index = self.push_assistant_cell();
                self.active = Some(ActiveMessage {
                    message_id: message_id.clone(),
                    cell_index,
                    blocks: Vec::new(),
                });
                true
            }
            SessionEvent::MessageDelta { message_id, delta } => self.apply_delta(message_id, delta),
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } => self.apply_message_end(message_id, message),
            SessionEvent::ToolStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                self.apply_tool_start(tool_call_id, tool_name, arguments);
                true
            }
            SessionEvent::ToolUpdate {
                tool_call_id,
                update,
                ..
            } => self.apply_tool_update(tool_call_id, update),
            SessionEvent::ToolEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                error,
                duration_ms,
                truncated,
            } => {
                self.apply_tool_end(
                    tool_call_id,
                    tool_name,
                    result,
                    *is_error,
                    error.as_ref(),
                    *duration_ms,
                    truncated.is_some(),
                );
                true
            }
            SessionEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
                status_code,
                provider_code,
            } => {
                let text = retry_start_text(
                    *attempt,
                    *delay_ms,
                    &reason.message,
                    *status_code,
                    provider_code.as_deref(),
                );
                self.push_notice(text, NoticeLevel::Warning);
                true
            }
            SessionEvent::RetryEnd { attempt, outcome } => {
                let (level, text) = match outcome {
                    RetryOutcome::Succeeded => {
                        (NoticeLevel::Success, format!("retry {attempt} succeeded"))
                    }
                    RetryOutcome::Cancelled => {
                        (NoticeLevel::Dim, format!("retry {attempt} cancelled"))
                    }
                    RetryOutcome::Exhausted => {
                        (NoticeLevel::Error, format!("retry {attempt} failed"))
                    }
                };
                self.push_notice(text, level);
                true
            }
            SessionEvent::CompactionStart { trigger } => {
                self.push_notice(
                    format!("compacting context ({})", describe_trigger(trigger)),
                    NoticeLevel::Dim,
                );
                true
            }
            SessionEvent::CompactionEnd {
                trigger,
                outcome,
                error,
                ..
            } => {
                let trigger = describe_trigger(trigger);
                let (level, text) = match outcome {
                    CompactionOutcome::Compacted => (
                        NoticeLevel::Success,
                        format!("compaction complete ({trigger})"),
                    ),
                    CompactionOutcome::Skipped => {
                        (NoticeLevel::Dim, format!("compaction skipped ({trigger})"))
                    }
                    CompactionOutcome::Failed => {
                        let reason = error
                            .as_ref()
                            .map_or("unknown error", |error| error.message.as_str());
                        (
                            NoticeLevel::Error,
                            format!("compaction failed ({trigger}): {reason}"),
                        )
                    }
                };
                self.push_notice(text, level);
                true
            }
            SessionEvent::Error { error, .. } => {
                self.push_cell(
                    CellKind::Error {
                        message: error.message.clone(),
                    },
                    true,
                );
                true
            }
            SessionEvent::SubsessionUpdated { descriptor } => {
                let finalized =
                    !matches!(descriptor.state, loom_app_client::SubsessionState::Running);
                if let Some(cell) = self.cells.iter_mut().find(|cell| {
                    matches!(
                        &cell.kind,
                        CellKind::SubsessionCard { descriptor: existing }
                            if existing.child_session_id == descriptor.child_session_id
                    )
                }) {
                    cell.kind = CellKind::SubsessionCard {
                        descriptor: descriptor.clone(),
                    };
                    cell.set_finalized(finalized);
                    cell.invalidate();
                } else {
                    self.push_cell(
                        CellKind::SubsessionCard {
                            descriptor: descriptor.clone(),
                        },
                        finalized,
                    );
                }
                true
            }
            SessionEvent::AgentStart
            | SessionEvent::AgentEnd { .. }
            | SessionEvent::StateChanged { .. }
            | SessionEvent::TurnStart { .. }
            | SessionEvent::TurnEnd { .. }
            | SessionEvent::InteractionPending { .. }
            | SessionEvent::InteractionResolved { .. }
            | SessionEvent::ExtensionState { .. }
            | SessionEvent::UiDescriptors { .. }
            | SessionEvent::UiResources { .. } => false,
            _ => false,
        }
    }

    fn ensure_active_cell(&mut self, message_id: &str) -> usize {
        if let Some(active) = self.active.as_ref()
            && active.message_id == message_id
        {
            return active.cell_index;
        }
        let cell_index = self.push_assistant_cell();
        self.active = Some(ActiveMessage {
            message_id: message_id.to_string(),
            cell_index,
            blocks: Vec::new(),
        });
        cell_index
    }

    fn apply_delta(&mut self, message_id: &str, delta: &MessageDelta) -> bool {
        let (index, text, kind) = match delta {
            MessageDelta::TextDelta { index, delta } => (*index, delta.as_str(), PartKind::Text),
            MessageDelta::ThinkingDelta { index, delta } => {
                (*index, delta.as_str(), PartKind::Thinking)
            }
            MessageDelta::ThinkingSignatureDelta { .. }
            | MessageDelta::ToolCallStart { .. }
            | MessageDelta::ToolCallArgsDelta { .. }
            | MessageDelta::BlockEnd { .. } => return false,
            _ => return false,
        };
        if text.is_empty() {
            return false;
        }
        let cell_index = self.ensure_active_cell(message_id);
        let active = self
            .active
            .as_mut()
            .expect("active message set by ensure_active_cell");
        while active.blocks.len() <= index {
            active.blocks.push(BlockSlot::Empty);
        }
        let slot = &mut active.blocks[index];
        let parts = match &mut self.cells[cell_index].kind {
            CellKind::Assistant { parts, .. } => parts,
            _ => return false,
        };
        match *slot {
            BlockSlot::Empty => {
                let part_index = parts.len();
                parts.push(match kind {
                    PartKind::Text => AssistantPart::Text(text.to_string()),
                    PartKind::Thinking => AssistantPart::Thinking(text.to_string()),
                });
                *slot = BlockSlot::Part {
                    kind,
                    index: part_index,
                };
            }
            BlockSlot::Part {
                kind: existing_kind,
                index: part_index,
            } => {
                if existing_kind == kind {
                    match &mut parts[part_index] {
                        AssistantPart::Text(existing) => existing.push_str(text),
                        AssistantPart::Thinking(existing) => existing.push_str(text),
                    }
                } else {
                    parts[part_index] = match kind {
                        PartKind::Text => AssistantPart::Text(text.to_string()),
                        PartKind::Thinking => AssistantPart::Thinking(text.to_string()),
                    };
                    *slot = BlockSlot::Part {
                        kind,
                        index: part_index,
                    };
                }
            }
        }
        self.cells[cell_index].invalidate();
        true
    }

    fn apply_message_end(&mut self, message_id: &str, message: &loom_app_client::Message) -> bool {
        if !matches!(message.role, Role::System)
            && let Some(kind) = descriptors::message_cell_kind(message, &self.render_descriptors)
        {
            let reuse = self
                .active
                .as_ref()
                .filter(|active| active.message_id == message_id)
                .map(|active| active.cell_index);
            if let Some(index) = reuse {
                self.cells[index].kind = kind;
                self.cells[index].invalidate();
                self.cells[index].set_finalized(true);
            } else {
                self.push_cell(kind, true);
            }
            self.active = None;
            return true;
        }
        match message.role {
            Role::User => {
                self.push_cell(user_cell_kind(message, &self.item_renderers), true);
                true
            }
            Role::Assistant => {
                let parts = assistant_parts(&message.content);
                let reuse = self
                    .active
                    .as_ref()
                    .filter(|active| active.message_id == message_id)
                    .map(|active| active.cell_index);
                if let Some(index) = reuse {
                    if let CellKind::Assistant {
                        parts: cell_parts, ..
                    } = &mut self.cells[index].kind
                    {
                        *cell_parts = parts;
                    }
                    self.cells[index].invalidate();
                    self.cells[index].set_finalized(true);
                } else {
                    self.push_cell(
                        CellKind::Assistant {
                            parts,
                            markdown: MarkdownCache::new(),
                        },
                        true,
                    );
                }
                self.active = None;
                true
            }
            Role::Tool | Role::System => false,
        }
    }

    fn apply_tool_start(&mut self, tool_call_id: &str, tool_name: &str, arguments: &Value) {
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            if let CellKind::Tool {
                name,
                arguments: cell_arguments,
                output,
                progress,
                status,
                is_error,
                duration_ms,
                truncated,
                structured_output,
                render_text,
                ..
            } = &mut self.cells[index].kind
            {
                *name = tool_name.to_string();
                *cell_arguments = arguments.clone();
                output.clear();
                *progress = None;
                *status = ToolStatus::Running;
                *is_error = false;
                *duration_ms = None;
                *truncated = false;
                *structured_output = None;
                *render_text = descriptors::tool_render_text(tool_name, &self.render_descriptors);
            }
            self.cells[index].invalidate();
            self.cells[index].set_finalized(false);
        } else {
            let index = self.push_cell(
                CellKind::Tool {
                    call_id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: arguments.clone(),
                    output: String::new(),
                    progress: None,
                    status: ToolStatus::Running,
                    is_error: false,
                    duration_ms: None,
                    truncated: false,
                    structured_output: None,
                    render_text: descriptors::tool_render_text(tool_name, &self.render_descriptors),
                },
                false,
            );
            self.tool_cells.insert(tool_call_id.to_string(), index);
        }
    }

    fn apply_tool_update(&mut self, tool_call_id: &str, update: &ToolUpdate) -> bool {
        let Some(&index) = self.tool_cells.get(tool_call_id) else {
            return false;
        };
        // Progress after a terminal result would unfinalize a committed cell.
        if matches!(update, ToolUpdate::Progress { .. })
            && let CellKind::Tool {
                status: ToolStatus::Done,
                ..
            } = &self.cells[index].kind
        {
            return false;
        }
        match update {
            ToolUpdate::StdoutDelta { delta } | ToolUpdate::StderrDelta { delta } => {
                if delta.is_empty() {
                    return false;
                }
                if let CellKind::Tool { output, .. } = &mut self.cells[index].kind {
                    output.push_str(delta);
                } else {
                    return false;
                }
            }
            ToolUpdate::Progress { data } => {
                // Keep only the latest progress payload so repeated updates
                // replace the line instead of growing the cell unboundedly.
                let next = progress_text(data);
                if let CellKind::Tool { progress, .. } = &mut self.cells[index].kind {
                    *progress = next;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        self.cells[index].invalidate();
        self.cells[index].set_finalized(false);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_tool_end(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        result: &ToolResult,
        is_error: bool,
        error: Option<&LoomError>,
        duration_ms: Option<u64>,
        truncated: bool,
    ) {
        let extracted = extract_content_output(&result.content);
        let output = if extracted.is_empty() {
            if let Some(message) = error
                .map(|error| error.message.as_str())
                .or_else(|| result.error.as_ref().map(|error| error.message.as_str()))
            {
                message.to_string()
            } else {
                extracted
            }
        } else {
            extracted
        };
        let is_error = is_error || result.is_error;
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            if let CellKind::Tool {
                output: cell_output,
                progress: cell_progress,
                status,
                is_error: cell_error,
                duration_ms: cell_duration,
                truncated: cell_truncated,
                structured_output: cell_structured_output,
                ..
            } = &mut self.cells[index].kind
            {
                *cell_output = output;
                *cell_progress = None;
                *status = ToolStatus::Done;
                *cell_error = is_error;
                *cell_duration = duration_ms;
                *cell_truncated = truncated;
                *cell_structured_output = result.structured_output.clone();
            }
            self.cells[index].invalidate();
            self.cells[index].set_finalized(true);
        } else {
            let index = self.push_cell(
                CellKind::Tool {
                    call_id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: Value::Null,
                    output,
                    progress: None,
                    status: ToolStatus::Done,
                    is_error,
                    duration_ms,
                    truncated,
                    structured_output: result.structured_output.clone(),
                    render_text: descriptors::tool_render_text(tool_name, &self.render_descriptors),
                },
                true,
            );
            self.tool_cells.insert(tool_call_id.to_string(), index);
        }
    }
}

/// Flatten a tool progress payload into display text.
///
/// String payloads render directly; structured payloads render as compact
/// JSON so arbitrary values never panic or explode into many lines.
fn progress_text(data: &Value) -> Option<String> {
    let text = match data {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn retry_start_text(
    attempt: u32,
    delay_ms: u64,
    message: &str,
    status_code: Option<u16>,
    provider_code: Option<&str>,
) -> String {
    let mut text = format!("retry {attempt} in {delay_ms} ms: {message}");
    let mut details = Vec::new();
    if let Some(code) = status_code {
        details.push(format!("status {code}"));
    }
    if let Some(code) = provider_code
        && !code.is_empty()
    {
        details.push(code.to_string());
    }
    if !details.is_empty() {
        text.push_str(&format!(" ({})", details.join(", ")));
    }
    text
}

fn describe_trigger(trigger: &CompactionTrigger) -> String {
    match trigger {
        CompactionTrigger::Threshold { estimated_tokens } => {
            format!("auto threshold: {estimated_tokens} tokens")
        }
        CompactionTrigger::Overflow { attempt } => format!("overflow attempt {attempt}"),
        CompactionTrigger::Manual => "manual".to_string(),
    }
}
