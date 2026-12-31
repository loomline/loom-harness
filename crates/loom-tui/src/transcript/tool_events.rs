//! Live tool-call streaming, start, update, end, and reconciliation handlers.

use std::time::Instant;

use loom_app_client::{ContentBlock, ErrorKind, LoomError, ToolResult};
use loom_protocol::{ToolUpdate, TruncatedOutput};
use serde_json::Value;

use crate::tool::ToolStatus;

use super::activity_group;
use super::cell::{ActivityEntry, CellKind, ToolCellData};
use super::descriptors;
use super::events::MAX_STREAMING_BLOCKS;
use super::live_output::LiveToolOutput;
use super::{ActiveMessage, BlockSlot, Transcript, extract_content_output};

const STREAMING_ARGS_PREVIEW_BYTES: usize = 160;

/// Borrowed payload of a `SessionEvent::ToolEnd` event.
pub(super) struct ToolEndEvent<'a> {
    pub tool_call_id: &'a str,
    pub tool_name: &'a str,
    pub result: &'a ToolResult,
    pub is_error: bool,
    pub error: Option<&'a LoomError>,
    pub duration_ms: Option<u64>,
    pub truncated: Option<&'a TruncatedOutput>,
}

impl Transcript {
    pub(super) fn apply_tool_call_start(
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
                live_output: None,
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
                        live_output: None,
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

    pub(super) fn apply_tool_call_args_delta(
        &mut self,
        message_id: &str,
        index: usize,
        delta: &str,
    ) -> bool {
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

    pub(super) fn reconcile_streamed_tool_calls(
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

    pub(super) fn finalize_in_flight_cells(&mut self, note: &str) -> bool {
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
                        if let ActivityEntry::Tool { tool, .. } = entry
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

    pub(super) fn apply_tool_start(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
    ) {
        let now = Instant::now();
        self.tool_images.remove(tool_call_id);
        let render_text = descriptors::tool_render_text(tool_name, &self.render_descriptors);
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            match &mut self.cells[index].kind {
                CellKind::Tool {
                    name,
                    arguments: cell_arguments,
                    output,
                    live_output,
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
                    *live_output = None;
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
                        tool.live_output = None;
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
                live_output: None,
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
                        live_output: None,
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

    pub(super) fn apply_tool_update(&mut self, tool_call_id: &str, update: &ToolUpdate) -> bool {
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
                    ActivityEntry::Tool { tool, .. }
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
                    CellKind::Tool {
                        output,
                        live_output,
                        ..
                    } => {
                        let buffer = live_output
                            .get_or_insert_with(|| LiveToolOutput::from_existing(output));
                        buffer.push_delta(delta, output);
                    }
                    CellKind::ActivityGroup { entries, .. } => {
                        if let Some((_, tool)) =
                            activity_group::group_tool_mut(entries, tool_call_id)
                        {
                            let buffer = tool
                                .live_output
                                .get_or_insert_with(|| LiveToolOutput::from_existing(&tool.output));
                            buffer.push_delta(delta, &mut tool.output);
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

    pub(super) fn apply_tool_end(&mut self, event: ToolEndEvent<'_>) {
        let ToolEndEvent {
            tool_call_id,
            tool_name,
            result,
            is_error,
            error,
            duration_ms,
            truncated,
        } = event;
        self.record_tool_images(tool_call_id, &result.content);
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
                    live_output: cell_live_output,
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
                    *cell_live_output = None;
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
                        tool.live_output = None;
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
                    live_output: None,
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
