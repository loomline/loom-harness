//! Live session-event projection onto [`Transcript`] cells.

use loom_app_client::{RetryOutcome, Role};
use loom_protocol::{MessageDelta, SessionEvent};

use crate::markdown::MarkdownCache;

use super::cell::{AssistantPart, CellKind, NoticeLevel};
use super::descriptors;
use super::reveal::StreamingRevealMode;
use super::tool_events::ToolEndEvent;
use super::{ActiveMessage, BlockSlot, PartKind, Transcript, assistant_parts, user_cell_kind};

pub(super) const MAX_STREAMING_BLOCKS: usize = 1024;

impl Transcript {
    pub(super) fn apply_event_inner(&mut self, event: &SessionEvent) -> bool {
        match event {
            SessionEvent::MessageStart {
                message_id, role, ..
            } => {
                if *role != Role::Assistant {
                    return false;
                }
                self.flush_reveal();
                self.finalize_active_message();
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
            } => {
                self.flush_reveal();
                self.apply_message_end(message_id, message)
            }
            SessionEvent::ToolStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                self.flush_reveal();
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
                self.apply_tool_end(ToolEndEvent {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error: *is_error,
                    error: error.as_ref(),
                    duration_ms: *duration_ms,
                    truncated: truncated.as_ref(),
                });
                true
            }
            SessionEvent::RetryStart { .. } => false,
            SessionEvent::RetryEnd { attempt, outcome } => match outcome {
                RetryOutcome::Succeeded => false,
                RetryOutcome::Cancelled => {
                    self.push_notice(format!("retry {attempt} cancelled"), NoticeLevel::Dim);
                    true
                }
                RetryOutcome::Exhausted => {
                    self.push_notice(format!("retry {attempt} failed"), NoticeLevel::Error);
                    true
                }
            },
            SessionEvent::CompactionStart { trigger } => {
                let text = super::error_card::format_compaction_start(trigger);
                let idx = self.push_cell(
                    CellKind::Notice {
                        text,
                        level: NoticeLevel::Dim,
                    },
                    false,
                );
                self.active_compaction_cell = Some(idx);
                true
            }
            SessionEvent::CompactionEnd {
                trigger,
                outcome,
                error,
                context,
                tokens_before,
                summary,
            } => {
                let tokens_after = context.as_ref().map(|c| c.prompt_tokens);
                let (text, level) = super::error_card::format_compaction_end(
                    trigger,
                    outcome,
                    error.as_ref(),
                    *tokens_before,
                    tokens_after,
                );
                let summary_text = summary
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string);
                let use_expandable =
                    matches!(outcome, loom_app_client::CompactionOutcome::Compacted)
                        && summary_text.is_some();
                if let Some(idx) = self.active_compaction_cell.take()
                    && let Some(cell) = self.cells.get_mut(idx)
                    && matches!(cell.kind, CellKind::Notice { .. })
                {
                    if let Some(summary_body) = summary_text
                        && use_expandable
                    {
                        cell.kind = CellKind::CompactionSummary {
                            header: Some(text),
                            text: summary_body,
                            markdown: MarkdownCache::new(),
                        };
                        let id = cell.id();
                        cell.set_finalized(true);
                        cell.invalidate();
                        self.expanded_overrides.insert(id, false);
                    } else {
                        cell.kind = CellKind::Notice { text, level };
                        cell.set_finalized(true);
                        cell.invalidate();
                    }
                } else if let Some(summary_body) = summary_text
                    && use_expandable
                {
                    let idx = self.push_cell(
                        CellKind::CompactionSummary {
                            header: Some(text),
                            text: summary_body,
                            markdown: MarkdownCache::new(),
                        },
                        true,
                    );
                    let id = self.cells[idx].id();
                    self.expanded_overrides.insert(id, false);
                } else {
                    self.push_notice(text, level);
                }
                true
            }
            SessionEvent::Error { error, .. } => {
                self.flush_reveal();
                self.push_cell(super::error_card::error_cell_from_loom_error(error), true);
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
            SessionEvent::AgentEnd { reason } => {
                let mut changed = self.flush_reveal();
                let note = match reason {
                    loom_app_client::AgentEndReason::Cancelled => "cancelled",
                    loom_app_client::AgentEndReason::Error => "error",
                    _ => "interrupted",
                };
                changed |= self.finalize_in_flight_cells(note);
                changed
            }
            SessionEvent::AgentStart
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

    fn finalize_active_message(&mut self) {
        if let Some(active) = self.active.take()
            && let Some(cell) = self.cells.get_mut(active.cell_index)
        {
            cell.set_finalized(true);
            cell.invalidate();
        }
    }

    pub(super) fn ensure_active_cell(&mut self, message_id: &str) -> usize {
        if let Some(active) = self.active.as_ref()
            && active.message_id == message_id
        {
            return active.cell_index;
        }
        self.finalize_active_message();
        let cell_index = self.push_assistant_cell();
        self.active = Some(ActiveMessage {
            message_id: message_id.to_string(),
            cell_index,
            blocks: Vec::new(),
        });
        cell_index
    }

    /// Change the streaming reveal mode; switching to `Instant` flushes any
    /// queued text immediately.
    pub fn set_reveal_mode(&mut self, mode: StreamingRevealMode) {
        self.reveal_mode = mode;
        if mode == StreamingRevealMode::Instant {
            self.flush_reveal();
        }
    }

    /// Current streaming reveal mode.
    pub fn reveal_mode(&self) -> StreamingRevealMode {
        self.reveal_mode
    }

    /// True when smooth reveal chunks are still waiting to appear.
    pub fn has_pending_reveal(&self) -> bool {
        !self.reveal.is_empty()
    }

    /// Earliest instant when held-back smooth reveal chunks age out and flush.
    pub fn next_reveal_wakeup(&self) -> Option<std::time::Instant> {
        self.reveal.next_wakeup()
    }

    /// Advance the smooth reveal queue by one tick; returns true if visible
    /// transcript text changed.
    pub fn advance_reveal(&mut self, now: std::time::Instant) -> bool {
        let chunks = self.reveal.drain_tick(now);
        let mut changed = false;
        for chunk in chunks {
            changed |=
                self.apply_part_chunk(&chunk.message_id, chunk.index, chunk.kind, &chunk.text);
        }
        changed
    }

    /// Immediately apply all queued smooth reveal chunks.
    pub fn flush_reveal(&mut self) -> bool {
        let chunks = self.reveal.drain_all();
        let mut changed = false;
        for chunk in chunks {
            changed |=
                self.apply_part_chunk(&chunk.message_id, chunk.index, chunk.kind, &chunk.text);
        }
        changed
    }

    fn apply_delta(&mut self, message_id: &str, delta: &MessageDelta) -> bool {
        let (index, text, kind) = match delta {
            MessageDelta::TextDelta { index, delta } => (*index, delta.as_str(), PartKind::Text),
            MessageDelta::ThinkingDelta { index, delta } => {
                (*index, delta.as_str(), PartKind::Thinking)
            }
            MessageDelta::ToolCallStart { index, id, name } => {
                self.flush_reveal();
                return self.apply_tool_call_start(message_id, *index, id, name);
            }
            MessageDelta::ToolCallArgsDelta { index, delta } => {
                return self.apply_tool_call_args_delta(message_id, *index, delta);
            }
            MessageDelta::ThinkingSignatureDelta { .. } | MessageDelta::BlockEnd { .. } => {
                return false;
            }
            _ => return false,
        };
        if text.is_empty() || index >= MAX_STREAMING_BLOCKS {
            return false;
        }
        if self.reveal_mode == StreamingRevealMode::Smooth {
            self.reveal.push(message_id, index, kind, text);
            return true;
        }
        self.apply_part_chunk(message_id, index, kind, text)
    }

    fn apply_part_chunk(
        &mut self,
        message_id: &str,
        index: usize,
        kind: PartKind,
        text: &str,
    ) -> bool {
        if text.is_empty() || index >= MAX_STREAMING_BLOCKS {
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
        match slot {
            BlockSlot::Empty | BlockSlot::ToolCall { .. } => {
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
                let part_index = *part_index;
                if *existing_kind == kind {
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
            let taken = self
                .active
                .take_if(|active| active.message_id == message_id);
            if let Some(active) = &taken {
                self.cells[active.cell_index].kind = kind;
                self.cells[active.cell_index].invalidate();
                self.cells[active.cell_index].set_finalized(true);
            } else {
                self.push_cell(kind, true);
            }
            self.reconcile_streamed_tool_calls(taken, &message.content);
            return true;
        }
        match message.role {
            Role::User => {
                self.push_cell(user_cell_kind(message, &self.item_renderers), true);
                true
            }
            Role::Assistant => {
                let parts = assistant_parts(&message.content);
                let taken = self
                    .active
                    .take_if(|active| active.message_id == message_id);
                if let Some(active) = &taken {
                    if let CellKind::Assistant {
                        parts: cell_parts,
                        markdown_slots,
                    } = &mut self.cells[active.cell_index].kind
                    {
                        let text_count = parts
                            .iter()
                            .filter(|part| matches!(part, AssistantPart::Text(_)))
                            .count();
                        markdown_slots.truncate(text_count);
                        *cell_parts = parts;
                    }
                    self.cells[active.cell_index].invalidate();
                    self.cells[active.cell_index].set_finalized(true);
                } else {
                    self.push_cell(
                        CellKind::Assistant {
                            parts,
                            markdown_slots: Vec::new(),
                        },
                        true,
                    );
                }
                self.reconcile_streamed_tool_calls(taken, &message.content);
                if matches!(
                    message.stop_reason,
                    Some(
                        loom_app_client::StopReason::Cancelled | loom_app_client::StopReason::Error
                    )
                ) {
                    let note =
                        if message.stop_reason == Some(loom_app_client::StopReason::Cancelled) {
                            "cancelled"
                        } else {
                            "error"
                        };
                    self.finalize_in_flight_cells(note);
                }
                true
            }
            Role::Tool | Role::System => false,
        }
    }
}
