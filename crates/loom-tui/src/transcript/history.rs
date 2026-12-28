//! Older-history prepend for lazy transcript backfill.
//!
//! Older pages are rebuilt into cells in chronological order and spliced ahead
//! of the loaded transcript. Existing cells keep their ids, cached lines, and
//! streaming state; only the active cell index shifts, the tool lookup map is
//! rebuilt, and tool calls that match an existing result across the page
//! boundary are merged instead of duplicated.

use loom_app_client::Message;
use loom_protocol::SnapshotMessage;

use super::{Cell, CellId, CellKind, ScrollLineHint, ScrollTarget, Transcript};

impl Transcript {
    /// Prepend a page of older snapshot messages in chronological order.
    ///
    /// The page is rebuilt into cells in the same way as a snapshot and placed
    /// before the existing cells. A tool call whose call id already exists in
    /// the loaded transcript is merged into that existing cell so cross-page
    /// call/result association is preserved without duplicate tool rows.
    pub fn prepend_snapshot_messages(&mut self, messages: &[SnapshotMessage]) {
        if messages.is_empty() {
            return;
        }
        let messages: Vec<&Message> = messages.iter().map(|entry| &entry.message).collect();
        self.prepend_messages(&messages);
    }

    /// Prepend older protocol messages in chronological order.
    pub fn prepend_messages(&mut self, messages: &[&Message]) {
        if messages.is_empty() {
            return;
        }
        let mut older = Transcript::new();
        older.render_descriptors = self.render_descriptors.clone();
        older.item_renderers = self.item_renderers.clone();
        for message in messages {
            older.push_snapshot_message(message);
        }
        let older_cells = std::mem::take(&mut older.cells);
        let mut kept: Vec<Cell> = Vec::with_capacity(older_cells.len());
        let mut merged_any = false;
        for cell in older_cells {
            let call_id = match &cell.kind {
                CellKind::Tool { call_id, .. } => Some(call_id.clone()),
                _ => None,
            };
            if let Some(call_id) = call_id
                && let Some(&existing_index) = self.tool_cells.get(&call_id)
            {
                merge_tool_cell(&mut self.cells[existing_index], &cell);
                merged_any = true;
                continue;
            }
            kept.push(cell);
        }
        if kept.is_empty() {
            if merged_any {
                self.generation = super::next_generation();
            }
            return;
        }
        let base = self.next_cell_id;
        for (offset, cell) in kept.iter_mut().enumerate() {
            cell.set_id(CellId::new(base.wrapping_add(offset as u64)));
        }
        self.next_cell_id = base.wrapping_add(kept.len() as u64);
        let prepended = kept.len();
        kept.append(&mut self.cells);
        self.cells = kept;
        if let Some(active) = self.active.as_mut() {
            active.cell_index += prepended;
        }
        self.rebuild_tool_index();
        self.generation = super::next_generation();
        if !self.follow
            && self.pending_scroll.is_none()
            && let Some((cell_id, line_index, before)) = self.top_anchor
        {
            // Keep the previously visible row stable above the prepended page.
            self.pending_scroll = Some(ScrollTarget {
                cell_id,
                hint: ScrollLineHint::Line(line_index),
                center: false,
                before,
            });
        }
    }

    /// Alias for [`Self::prepend_snapshot_messages`].
    pub fn prepend_history(&mut self, messages: &[SnapshotMessage]) {
        self.prepend_snapshot_messages(messages);
    }

    fn rebuild_tool_index(&mut self) {
        self.tool_cells.clear();
        for (index, cell) in self.cells.iter().enumerate() {
            match &cell.kind {
                CellKind::Tool { call_id, .. } => {
                    self.tool_cells.insert(call_id.clone(), index);
                }
                CellKind::ActivityGroup { entries, .. } => {
                    for entry in entries {
                        if let super::ActivityEntry::Tool { tool, .. } = entry {
                            self.tool_cells.insert(tool.call_id.clone(), index);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn merge_tool_cell(existing: &mut Cell, older: &Cell) {
    let CellKind::Tool {
        name: older_name,
        arguments: older_arguments,
        output: older_output,
        status: older_status,
        is_error: older_error,
        duration_ms: older_duration,
        truncated: older_truncated,
        render_text: older_render_text,
        ..
    } = &older.kind
    else {
        return;
    };
    let CellKind::Tool {
        name,
        arguments,
        output,
        status,
        is_error,
        duration_ms,
        truncated,
        render_text,
        ..
    } = &mut existing.kind
    else {
        return;
    };
    if (name.is_empty() || name == "tool") && !older_name.is_empty() {
        *name = older_name.clone();
    }
    if arguments.is_null() && !older_arguments.is_null() {
        *arguments = older_arguments.clone();
    }
    if render_text.is_none() && older_render_text.is_some() {
        *render_text = older_render_text.clone();
    }
    if output.is_empty() && !older_output.is_empty() {
        *output = older_output.clone();
        *status = *older_status;
        *is_error = *older_error;
        *duration_ms = *older_duration;
        *truncated = older_truncated.clone();
    }
    existing.invalidate();
}
