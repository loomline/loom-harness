//! Live session-event projection onto [`Transcript`] cells.

use std::time::Instant;

use loom_app_client::{ContentBlock, ErrorKind, LoomError, RetryOutcome, Role, ToolResult};
use loom_protocol::{MessageDelta, SessionEvent, ToolUpdate, TruncatedOutput};
use serde_json::Value;

use crate::markdown::MarkdownCache;
use crate::tool::ToolStatus;

use super::activity_group;
use super::cell::{AssistantPart, CellKind, NoticeLevel, ToolCellData};
use super::descriptors;
use super::reveal::StreamingRevealMode;
use super::{
    ActiveMessage, BlockSlot, PartKind, Transcript, assistant_parts, extract_content_output,
    user_cell_kind,
};

const STREAMING_ARGS_PREVIEW_BYTES: usize = 160;
const MAX_STREAMING_BLOCKS: usize = 1024;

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
                self.apply_tool_end(
                    tool_call_id,
                    tool_name,
                    result,
                    *is_error,
                    error.as_ref(),
                    *duration_ms,
                    truncated.as_ref(),
                );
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

    fn apply_tool_call_start(
        &mut self,
        message_id: &str,
        index: usize,
        id: &str,
        name: &str,
    ) -> bool {
        if id.is_empty() || index >= MAX_STREAMING_BLOCKS {
            return false;
        }
        self.ensure_active_cell(message_id);
        let tool_index = if let Some(&existing) = self.tool_cells.get(id) {
            match &mut self.cells[existing].kind {
                CellKind::Tool {
                    name: cell_name,
                    progress,
                    status,
                    ..
                } => {
                    if cell_name.is_empty() || cell_name == "tool" {
                        *cell_name = name.to_string();
                    }
                    if *status == ToolStatus::Running {
                        *progress = Some("preparing arguments (0 bytes)".to_string());
                    }
                    self.cells[existing].invalidate();
                }
                CellKind::ActivityGroup { entries, .. } => {
                    if let Some((_, tool)) = activity_group::group_tool_mut(entries, id) {
                        if tool.name.is_empty() || tool.name == "tool" {
                            tool.name = name.to_string();
                        }
                        if tool.status == ToolStatus::Running {
                            tool.progress = Some("preparing arguments (0 bytes)".to_string());
                        }
                    }
                    self.cells[existing].invalidate();
                }
                _ => {}
            }
            existing
        } else {
            let render_text = descriptors::tool_render_text(name, &self.render_descriptors);
            let now = Instant::now();
            let hint = activity_group::resolve_group_hint(
                name,
                &Value::Null,
                self.tool_renderers(),
                &self.render_descriptors,
            );
            let tool_data = ToolCellData {
                call_id: id.to_string(),
                name: name.to_string(),
                arguments: Value::Null,
                output: String::new(),
                progress: Some("preparing arguments (0 bytes)".to_string()),
                status: ToolStatus::Running,
                is_error: false,
                error_kind: None,
                duration_ms: None,
                started_at: Some(now),
                truncated: None,
                structured_output: None,
                render_text: render_text.clone(),
            };
            let idx = if let Some(hint) = hint
                && let Some(group_idx) = activity_group::try_coalesce_tool(self, tool_data, hint)
            {
                group_idx
            } else {
                self.push_cell(
                    CellKind::Tool {
                        call_id: id.to_string(),
                        name: name.to_string(),
                        arguments: Value::Null,
                        output: String::new(),
                        progress: Some("preparing arguments (0 bytes)".to_string()),
                        status: ToolStatus::Running,
                        is_error: false,
                        error_kind: None,
                        duration_ms: None,
                        started_at: Some(now),
                        truncated: None,
                        structured_output: None,
                        render_text,
                    },
                    false,
                )
            };
            self.tool_cells.insert(id.to_string(), idx);
            idx
        };
        let active = self
            .active
            .as_mut()
            .expect("active message set by ensure_active_cell");
        while active.blocks.len() <= index {
            active.blocks.push(BlockSlot::Empty);
        }
        active.blocks[index] = BlockSlot::ToolCall {
            call_id: id.to_string(),
            args_bytes: 0,
            preview: String::new(),
        };
        let _ = tool_index;
        true
    }

    fn apply_tool_call_args_delta(&mut self, message_id: &str, index: usize, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        let (call_id, progress) = {
            let Some(active) = self
                .active
                .as_mut()
                .filter(|active| active.message_id == message_id)
            else {
                return false;
            };
            let Some(BlockSlot::ToolCall {
                call_id,
                args_bytes,
                preview,
            }) = active.blocks.get_mut(index)
            else {
                return false;
            };
            *args_bytes = args_bytes.saturating_add(delta.len());
            append_streaming_preview(preview, delta);
            let suffix = if *args_bytes > preview.len() {
                "…"
            } else {
                ""
            };
            let line = if preview.is_empty() {
                format!("streaming arguments ({args_bytes} bytes)")
            } else {
                format!("streaming arguments ({args_bytes} bytes): {preview}{suffix}")
            };
            (call_id.clone(), line)
        };
        let Some(&tool_index) = self.tool_cells.get(&call_id) else {
            return false;
        };
        match &mut self.cells[tool_index].kind {
            CellKind::Tool {
                status: ToolStatus::Running,
                progress: cell_progress,
                ..
            } => {
                *cell_progress = Some(progress);
                self.cells[tool_index].invalidate();
                true
            }
            CellKind::ActivityGroup { entries, .. } => {
                if let Some((_, tool)) = activity_group::group_tool_mut(entries, &call_id)
                    && tool.status == ToolStatus::Running
                {
                    tool.progress = Some(progress);
                    self.cells[tool_index].invalidate();
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn reconcile_streamed_tool_calls(
        &mut self,
        active: Option<ActiveMessage>,
        final_blocks: &[ContentBlock],
    ) {
        let Some(active) = active else {
            return;
        };
        for slot in active.blocks {
            let BlockSlot::ToolCall { call_id, .. } = slot else {
                continue;
            };
            let Some(&index) = self.tool_cells.get(&call_id) else {
                continue;
            };
            let final_call = final_blocks.iter().find_map(|block| match block {
                ContentBlock::ToolCall { id, arguments, .. } if id == &call_id => Some(arguments),
                _ => None,
            });
            match &mut self.cells[index].kind {
                CellKind::Tool {
                    arguments,
                    progress,
                    status,
                    started_at,
                    ..
                } if *status == ToolStatus::Running => {
                    *progress = None;
                    if let Some(final_args) = final_call {
                        *arguments = final_args.clone();
                    } else {
                        *status = ToolStatus::Done;
                        *started_at = None;
                        self.cells[index].set_finalized(true);
                    }
                    self.cells[index].invalidate();
                }
                CellKind::ActivityGroup { entries, .. } => {
                    if let Some((item_summary, tool)) =
                        activity_group::group_tool_mut(entries, &call_id)
                        && tool.status == ToolStatus::Running
                    {
                        tool.progress = None;
                        if let Some(final_args) = final_call {
                            tool.arguments = final_args.clone();
                            if let Some(hint) = activity_group::resolve_group_hint(
                                &tool.name,
                                final_args,
                                &self.tool_renderers,
                                &self.render_descriptors,
                            ) {
                                *item_summary = hint.item_summary;
                            }
                        } else {
                            tool.status = ToolStatus::Done;
                            tool.started_at = None;
                        }
                        activity_group::update_group_state(&mut self.cells[index]);
                    }
                }
                _ => {}
            }
        }
    }

    fn finalize_in_flight_cells(&mut self, note: &str) -> bool {
        let mut changed = false;
        if let Some(active) = self.active.take()
            && let Some(cell) = self.cells.get_mut(active.cell_index)
        {
            cell.set_finalized(true);
            cell.invalidate();
            changed = true;
        }
        let start = self.committed_cell_count.min(self.cells.len());
        for cell in &mut self.cells[start..] {
            match &mut cell.kind {
                CellKind::Tool {
                    status,
                    is_error,
                    output,
                    progress,
                    started_at,
                    ..
                } if *status == ToolStatus::Running => {
                    *status = ToolStatus::Done;
                    *is_error = true;
                    *progress = None;
                    *started_at = None;
                    if output.is_empty() {
                        *output = note.to_string();
                    }
                    cell.set_finalized(true);
                    cell.invalidate();
                    changed = true;
                }
                CellKind::ActivityGroup { entries, .. } => {
                    let mut group_changed = false;
                    for entry in entries.iter_mut() {
                        if let super::cell::ActivityEntry::Tool { tool, .. } = entry
                            && tool.status == ToolStatus::Running
                        {
                            tool.status = ToolStatus::Done;
                            tool.is_error = true;
                            tool.progress = None;
                            tool.started_at = None;
                            if tool.output.is_empty() {
                                tool.output = note.to_string();
                            }
                            group_changed = true;
                        }
                    }
                    if group_changed {
                        activity_group::update_group_state(cell);
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        changed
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
                        parts: cell_parts, ..
                    } = &mut self.cells[active.cell_index].kind
                    {
                        *cell_parts = parts;
                    }
                    self.cells[active.cell_index].invalidate();
                    self.cells[active.cell_index].set_finalized(true);
                } else {
                    self.push_cell(
                        CellKind::Assistant {
                            parts,
                            markdown: MarkdownCache::new(),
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

    fn apply_tool_start(&mut self, tool_call_id: &str, tool_name: &str, arguments: &Value) {
        let now = Instant::now();
        let render_text = descriptors::tool_render_text(tool_name, &self.render_descriptors);
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            match &mut self.cells[index].kind {
                CellKind::Tool {
                    name,
                    arguments: cell_arguments,
                    output,
                    progress,
                    status,
                    is_error,
                    duration_ms,
                    started_at,
                    truncated,
                    structured_output,
                    render_text: cell_render_text,
                    ..
                } => {
                    *name = tool_name.to_string();
                    *cell_arguments = arguments.clone();
                    output.clear();
                    *progress = None;
                    *status = ToolStatus::Running;
                    *is_error = false;
                    *duration_ms = None;
                    *started_at = Some(now);
                    *truncated = None;
                    *structured_output = None;
                    *cell_render_text = render_text;
                    self.cells[index].invalidate();
                    self.cells[index].set_finalized(false);
                }
                CellKind::ActivityGroup { entries, .. } => {
                    if let Some((item_summary, tool)) =
                        activity_group::group_tool_mut(entries, tool_call_id)
                    {
                        tool.name = tool_name.to_string();
                        tool.arguments = arguments.clone();
                        tool.output.clear();
                        tool.progress = None;
                        tool.status = ToolStatus::Running;
                        tool.is_error = false;
                        tool.duration_ms = None;
                        tool.started_at = Some(now);
                        tool.truncated = None;
                        tool.structured_output = None;
                        tool.render_text = render_text;
                        if let Some(hint) = activity_group::resolve_group_hint(
                            tool_name,
                            arguments,
                            &self.tool_renderers,
                            &self.render_descriptors,
                        ) {
                            *item_summary = hint.item_summary;
                        }
                    }
                    activity_group::update_group_state(&mut self.cells[index]);
                }
                _ => {}
            }
        } else {
            let hint = activity_group::resolve_group_hint(
                tool_name,
                arguments,
                self.tool_renderers(),
                &self.render_descriptors,
            );
            let tool_data = ToolCellData {
                call_id: tool_call_id.to_string(),
                name: tool_name.to_string(),
                arguments: arguments.clone(),
                output: String::new(),
                progress: None,
                status: ToolStatus::Running,
                is_error: false,
                error_kind: None,
                duration_ms: None,
                started_at: Some(now),
                truncated: None,
                structured_output: None,
                render_text: render_text.clone(),
            };
            let index = if let Some(hint) = hint
                && let Some(group_idx) = activity_group::try_coalesce_tool(self, tool_data, hint)
            {
                group_idx
            } else {
                self.push_cell(
                    CellKind::Tool {
                        call_id: tool_call_id.to_string(),
                        name: tool_name.to_string(),
                        arguments: arguments.clone(),
                        output: String::new(),
                        progress: None,
                        status: ToolStatus::Running,
                        is_error: false,
                        error_kind: None,
                        duration_ms: None,
                        started_at: Some(now),
                        truncated: None,
                        structured_output: None,
                        render_text,
                    },
                    false,
                )
            };
            self.tool_cells.insert(tool_call_id.to_string(), index);
        }
    }

    fn apply_tool_update(&mut self, tool_call_id: &str, update: &ToolUpdate) -> bool {
        let Some(&index) = self.tool_cells.get(tool_call_id) else {
            return false;
        };
        // Any update after a terminal result would duplicate output or unfinalize
        // a committed cell.
        let is_done = match &self.cells[index].kind {
            CellKind::Tool { status, .. } => *status == ToolStatus::Done,
            CellKind::ActivityGroup { entries, .. } => entries.iter().any(|entry| {
                matches!(
                    entry,
                    super::cell::ActivityEntry::Tool { tool, .. }
                        if tool.call_id == tool_call_id && tool.status == ToolStatus::Done
                )
            }),
            _ => return false,
        };
        if is_done {
            return false;
        }
        match update {
            ToolUpdate::StdoutDelta { delta } | ToolUpdate::StderrDelta { delta } => {
                if delta.is_empty() {
                    return false;
                }
                match &mut self.cells[index].kind {
                    CellKind::Tool { output, .. } => output.push_str(delta),
                    CellKind::ActivityGroup { entries, .. } => {
                        if let Some((_, tool)) =
                            activity_group::group_tool_mut(entries, tool_call_id)
                        {
                            tool.output.push_str(delta);
                        } else {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            ToolUpdate::Progress { data } => {
                // Keep only the latest progress payload so repeated updates
                // replace the line instead of growing the cell unboundedly.
                let next = progress_text(data);
                match &mut self.cells[index].kind {
                    CellKind::Tool { progress, .. } => *progress = next,
                    CellKind::ActivityGroup { entries, .. } => {
                        if let Some((_, tool)) =
                            activity_group::group_tool_mut(entries, tool_call_id)
                        {
                            tool.progress = next;
                        } else {
                            return false;
                        }
                    }
                    _ => return false,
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
        truncated: Option<&TruncatedOutput>,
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
        let error_kind: Option<ErrorKind> = if is_error {
            error
                .map(|err| err.kind)
                .or_else(|| result.error.as_ref().map(|err| err.kind))
                .or_else(|| result.failure.as_ref().map(|f| f.kind))
        } else {
            None
        };
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            match &mut self.cells[index].kind {
                CellKind::Tool {
                    output: cell_output,
                    progress: cell_progress,
                    status,
                    is_error: cell_error,
                    error_kind: cell_error_kind,
                    duration_ms: cell_duration,
                    started_at,
                    truncated: cell_truncated,
                    structured_output: cell_structured_output,
                    ..
                } => {
                    *cell_output = output;
                    *cell_progress = None;
                    *status = ToolStatus::Done;
                    *cell_error = is_error;
                    *cell_error_kind = error_kind;
                    *cell_duration = duration_ms;
                    *started_at = None;
                    *cell_truncated = truncated.cloned();
                    *cell_structured_output = result.structured_output.clone();
                    self.cells[index].invalidate();
                    self.cells[index].set_finalized(true);
                }
                CellKind::ActivityGroup { entries, .. } => {
                    if let Some((_, tool)) = activity_group::group_tool_mut(entries, tool_call_id) {
                        tool.output = output;
                        tool.progress = None;
                        tool.status = ToolStatus::Done;
                        tool.is_error = is_error;
                        tool.error_kind = error_kind;
                        tool.duration_ms = duration_ms;
                        tool.started_at = None;
                        tool.truncated = truncated.cloned();
                        tool.structured_output = result.structured_output.clone();
                    }
                    activity_group::update_group_state(&mut self.cells[index]);
                }
                _ => {}
            }
        } else {
            let render_text = descriptors::tool_render_text(tool_name, &self.render_descriptors);
            let index = self.push_cell(
                CellKind::Tool {
                    call_id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: Value::Null,
                    output,
                    progress: None,
                    status: ToolStatus::Done,
                    is_error,
                    error_kind,
                    duration_ms,
                    started_at: None,
                    truncated: truncated.cloned(),
                    structured_output: result.structured_output.clone(),
                    render_text,
                },
                true,
            );
            self.tool_cells.insert(tool_call_id.to_string(), index);
        }
    }
}

fn append_streaming_preview(preview: &mut String, delta: &str) {
    for ch in delta.chars() {
        let normalized = match ch {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        };
        if preview.len() + normalized.len_utf8() > STREAMING_ARGS_PREVIEW_BYTES {
            break;
        }
        preview.push(normalized);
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
