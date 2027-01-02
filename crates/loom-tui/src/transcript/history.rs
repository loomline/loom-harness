//! Older-history prepend for lazy transcript backfill.
//!
//! Older pages are rebuilt into cells in chronological order and spliced ahead
//! of the loaded transcript. Existing cells keep their ids, cached lines, and
//! streaming state; only the active cell index shifts, the tool lookup map is
//! rebuilt, and tool calls that match an existing result across the page
//! boundary are merged instead of duplicated.

use loom_app_client::Message;
use loom_protocol::SnapshotMessage;

use crate::tool::ToolStatus;

use super::activity_group;
use super::cell::{ActivityEntry, ToolCellData};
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
        older.tool_renderers = self.tool_renderers.clone();
        for message in messages {
            older.push_snapshot_message(message);
        }
        let older_cells = std::mem::take(&mut older.cells);
        for (call_id, imgs) in older.tool_images {
            // Preserve newer live results when the same call_id appears in both.
            self.tool_images.entry(call_id).or_insert(imgs);
        }
        let mut kept: Vec<Cell> = Vec::with_capacity(older_cells.len());
        let mut merged_any = false;
        for mut cell in older_cells {
            match &mut cell.kind {
                CellKind::Tool { call_id, .. } => {
                    if let Some(&existing_index) = self.tool_cells.get(call_id)
                        && merge_tool_cell(
                            &mut self.cells[existing_index],
                            &cell,
                            &self.tool_renderers,
                            &self.render_descriptors,
                        )
                    {
                        merged_any = true;
                        continue;
                    }
                    kept.push(cell);
                }
                CellKind::ActivityGroup { entries, .. } => {
                    let old_entries = std::mem::take(entries);
                    let mut remaining = Vec::with_capacity(old_entries.len());
                    let mut has_tool = false;
                    for entry in old_entries {
                        match entry {
                            ActivityEntry::Tool { item_summary, tool } => {
                                if let Some(&existing_index) = self.tool_cells.get(&tool.call_id)
                                    && merge_tool_into_cell(
                                        &mut self.cells[existing_index],
                                        &tool,
                                        &self.tool_renderers,
                                        &self.render_descriptors,
                                    )
                                {
                                    merged_any = true;
                                    continue;
                                }
                                has_tool = true;
                                remaining.push(ActivityEntry::Tool { item_summary, tool });
                            }
                            other => remaining.push(other),
                        }
                    }
                    if has_tool {
                        *entries = remaining;
                        activity_group::update_group_state(&mut cell);
                        kept.push(cell);
                    }
                }
                _ => kept.push(cell),
            }
        }
        if kept.is_empty() {
            if merged_any {
                self.generation = super::next_generation();
            }
            return;
        }
        // Any tool call remaining in `kept` had no matching result in either
        // the older page or the live transcript, so finalize it rather than
        // leaving a historical entry stuck in `Running`.
        for cell in &mut kept {
            match &mut cell.kind {
                CellKind::Tool {
                    status,
                    started_at,
                    live_output,
                    ..
                } if *status == ToolStatus::Running => {
                    *status = ToolStatus::Done;
                    *started_at = None;
                    *live_output = None;
                    cell.set_finalized(true);
                    cell.invalidate();
                }
                CellKind::ActivityGroup { entries, .. } => {
                    let mut changed = false;
                    for entry in entries.iter_mut() {
                        if let ActivityEntry::Tool { tool, .. } = entry
                            && tool.status == ToolStatus::Running
                        {
                            tool.status = ToolStatus::Done;
                            tool.started_at = None;
                            tool.live_output = None;
                            changed = true;
                        }
                    }
                    if changed {
                        activity_group::update_group_state(cell);
                        cell.set_finalized(true);
                        cell.invalidate();
                    }
                }
                _ => {}
            }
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
        if let Some(compaction_index) = self.active_compaction_cell.as_mut() {
            *compaction_index += prepended;
        }
        if self.committed_cell_count > 0 {
            self.committed_cell_count += prepended;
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

struct ToolFieldsMut<'a> {
    name: &'a mut String,
    arguments: &'a mut serde_json::Value,
    output: &'a mut String,
    status: &'a mut ToolStatus,
    is_error: &'a mut bool,
    error_kind: &'a mut Option<loom_app_client::ErrorKind>,
    duration_ms: &'a mut Option<u64>,
    started_at: &'a mut Option<std::time::Instant>,
    truncated: &'a mut Option<loom_protocol::TruncatedOutput>,
    structured_output: &'a mut Option<serde_json::Value>,
    render_text: &'a mut Option<String>,
}

struct ToolFieldsRef<'a> {
    call_id: &'a str,
    name: &'a str,
    arguments: &'a serde_json::Value,
    output: &'a str,
    status: ToolStatus,
    is_error: bool,
    error_kind: Option<loom_app_client::ErrorKind>,
    duration_ms: Option<u64>,
    truncated: Option<&'a loom_protocol::TruncatedOutput>,
    structured_output: Option<&'a serde_json::Value>,
    render_text: Option<&'a str>,
}

fn apply_older_tool_fields(existing: ToolFieldsMut<'_>, older: ToolFieldsRef<'_>) {
    if (existing.name.is_empty() || existing.name == "tool") && !older.name.is_empty() {
        *existing.name = older.name.to_string();
    }
    if existing.arguments.is_null() && !older.arguments.is_null() {
        *existing.arguments = older.arguments.clone();
    }
    if existing.render_text.is_none()
        && let Some(rt) = older.render_text
    {
        *existing.render_text = Some(rt.to_string());
    }
    let adopt_result = (existing.output.is_empty() && !older.output.is_empty())
        || (*existing.status == ToolStatus::Running && older.status == ToolStatus::Done);
    if adopt_result {
        if existing.output.is_empty() {
            *existing.output = older.output.to_string();
        }
        *existing.status = older.status;
        *existing.is_error = older.is_error;
        *existing.error_kind = older.error_kind;
        *existing.duration_ms = older.duration_ms;
        if older.status == ToolStatus::Done {
            *existing.started_at = None;
        }
        *existing.truncated = older.truncated.cloned();
        *existing.structured_output = older.structured_output.cloned();
    }
}

fn merge_fields_into_cell(
    existing: &mut Cell,
    older: ToolFieldsRef<'_>,
    renderers: &crate::tool::ToolRendererRegistry,
    descriptors: &super::descriptors::RenderDescriptorMap,
) -> bool {
    match &mut existing.kind {
        CellKind::Tool {
            call_id,
            name,
            arguments,
            output,
            status,
            is_error,
            error_kind,
            duration_ms,
            started_at,
            truncated,
            structured_output,
            render_text,
            ..
        } if call_id == older.call_id => {
            apply_older_tool_fields(
                ToolFieldsMut {
                    name,
                    arguments,
                    output,
                    status,
                    is_error,
                    error_kind,
                    duration_ms,
                    started_at,
                    truncated,
                    structured_output,
                    render_text,
                },
                older,
            );
            if *status == ToolStatus::Done {
                existing.set_finalized(true);
            }
            existing.invalidate();
            true
        }
        CellKind::ActivityGroup { entries, .. } => {
            let Some((item_summary, tool)) = activity_group::group_tool_mut(entries, older.call_id)
            else {
                return false;
            };
            apply_older_tool_fields(
                ToolFieldsMut {
                    name: &mut tool.name,
                    arguments: &mut tool.arguments,
                    output: &mut tool.output,
                    status: &mut tool.status,
                    is_error: &mut tool.is_error,
                    error_kind: &mut tool.error_kind,
                    duration_ms: &mut tool.duration_ms,
                    started_at: &mut tool.started_at,
                    truncated: &mut tool.truncated,
                    structured_output: &mut tool.structured_output,
                    render_text: &mut tool.render_text,
                },
                older,
            );
            if let Some(hint) = activity_group::resolve_group_hint(
                &tool.name,
                &tool.arguments,
                renderers,
                descriptors,
            ) {
                *item_summary = hint.item_summary;
            }
            activity_group::update_group_state(existing);
            true
        }
        _ => false,
    }
}

fn merge_tool_into_cell(
    existing: &mut Cell,
    older: &ToolCellData,
    renderers: &crate::tool::ToolRendererRegistry,
    descriptors: &super::descriptors::RenderDescriptorMap,
) -> bool {
    merge_fields_into_cell(
        existing,
        ToolFieldsRef {
            call_id: &older.call_id,
            name: &older.name,
            arguments: &older.arguments,
            output: &older.output,
            status: older.status,
            is_error: older.is_error,
            error_kind: older.error_kind,
            duration_ms: older.duration_ms,
            truncated: older.truncated.as_ref(),
            structured_output: older.structured_output.as_ref(),
            render_text: older.render_text.as_deref(),
        },
        renderers,
        descriptors,
    )
}

fn merge_tool_cell(
    existing: &mut Cell,
    older: &Cell,
    renderers: &crate::tool::ToolRendererRegistry,
    descriptors: &super::descriptors::RenderDescriptorMap,
) -> bool {
    let CellKind::Tool {
        call_id,
        name,
        arguments,
        output,
        status,
        is_error,
        error_kind,
        duration_ms,
        truncated,
        structured_output,
        render_text,
        ..
    } = &older.kind
    else {
        return false;
    };
    merge_fields_into_cell(
        existing,
        ToolFieldsRef {
            call_id,
            name,
            arguments,
            output,
            status: *status,
            is_error: *is_error,
            error_kind: *error_kind,
            duration_ms: *duration_ms,
            truncated: truncated.as_ref(),
            structured_output: structured_output.as_ref(),
            render_text: render_text.as_deref(),
        },
        renderers,
        descriptors,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{ContentBlock, MediaKind, MediaSource};

    fn tool_image_msg(call_id: &str, data: &str, name: &str) -> SnapshotMessage {
        SnapshotMessage {
            entry_id: Some(format!("e-{call_id}-{name}")),
            message: Message::tool_results(vec![ContentBlock::tool_result(
                call_id,
                Some("screenshot".to_string()),
                vec![ContentBlock::Media {
                    kind: MediaKind::Image,
                    media_type: "image/png".to_string(),
                    source: MediaSource::Base64 {
                        data: data.to_string(),
                    },
                    name: Some(name.to_string()),
                }],
                false,
            )]),
        }
    }

    #[test]
    fn prepend_snapshot_messages_preserves_older_tool_images_without_overwriting_newer() {
        let mut transcript = Transcript::new();
        let newer = tool_image_msg("call-shared", "bmV3", "new.png");
        transcript.push_snapshot_message(&newer.message);

        let older_unique = tool_image_msg("call-old", "b2xk", "old.png");
        let older_shared = tool_image_msg("call-shared", "b2xkLXNoYXJlZA==", "old-shared.png");
        transcript.prepend_snapshot_messages(&[older_unique, older_shared]);

        assert_eq!(transcript.tool_images("call-old").len(), 1);
        assert_eq!(
            transcript.tool_images("call-old")[0].name.as_deref(),
            Some("old.png")
        );
        assert_eq!(transcript.tool_images("call-shared").len(), 1);
        assert_eq!(
            transcript.tool_images("call-shared")[0].name.as_deref(),
            Some("new.png")
        );
    }

    #[test]
    fn prepend_snapshot_messages_preserves_tool_images_when_all_cells_merge() {
        let mut transcript = Transcript::new();
        let call = Message::assistant(vec![ContentBlock::tool_call(
            "call-merge",
            "screenshot",
            serde_json::json!({}),
        )]);
        transcript.push_snapshot_message(&call);
        assert!(transcript.tool_images("call-merge").is_empty());

        let older_result = tool_image_msg("call-merge", "b2xk", "merged.png");
        transcript.prepend_snapshot_messages(&[older_result]);

        assert_eq!(transcript.tool_images("call-merge").len(), 1);
        assert_eq!(
            transcript.tool_images("call-merge")[0].name.as_deref(),
            Some("merged.png")
        );
    }

    #[test]
    fn prepend_snapshot_messages_advances_committed_cell_count() {
        let mut transcript = Transcript::new();
        transcript.push_snapshot_message(&Message::user("existing"));
        transcript.committed_cell_count = 1;
        let older = SnapshotMessage {
            entry_id: Some("e-old".to_string()),
            message: Message::user("older"),
        };
        transcript.prepend_snapshot_messages(&[older]);
        assert_eq!(transcript.committed_cell_count, 2);
    }

    #[test]
    fn prepend_messages_finalizes_orphaned_standalone_and_grouped_running_tools() {
        // Standalone orphaned ToolCall.
        let mut transcript = Transcript::new();
        transcript.push_snapshot_message(&Message::user("newer"));
        let orphan_standalone = Message::assistant(vec![ContentBlock::tool_call(
            "call-orphan-1",
            "read",
            serde_json::json!({ "path": "a.txt" }),
        )]);
        transcript.prepend_messages(&[&orphan_standalone]);
        let tool_cell = transcript
            .cells()
            .iter()
            .find(
                |c| matches!(&c.kind, CellKind::Tool { call_id, .. } if call_id == "call-orphan-1"),
            )
            .expect("standalone tool cell prepended");
        assert!(tool_cell.is_finalized());
        match &tool_cell.kind {
            CellKind::Tool {
                status,
                started_at,
                live_output,
                ..
            } => {
                assert_eq!(*status, ToolStatus::Done);
                assert!(started_at.is_none());
                assert!(live_output.is_none());
            }
            _ => unreachable!(),
        }

        // Grouped orphaned ToolCalls (using a tool renderer that supplies group hint).
        use crate::tool::{ToolGroupHint, ToolRenderer, ToolRendererRegistry, ToolView};
        use ratatui::text::Line;
        use std::sync::Arc;
        struct GroupRenderer;
        impl ToolRenderer for GroupRenderer {
            fn render_header(
                &self,
                _name: &str,
                _arguments: &serde_json::Value,
                _theme: &crate::theme::Theme,
                _width: usize,
            ) -> Vec<Line<'static>> {
                Vec::new()
            }
            fn render_output(
                &self,
                _view: &ToolView<'_>,
                _expanded: bool,
                _theme: &crate::theme::Theme,
                _width: usize,
            ) -> Vec<Line<'static>> {
                Vec::new()
            }
            fn activity_group(
                &self,
                _name: &str,
                _args: &serde_json::Value,
            ) -> Option<ToolGroupHint> {
                Some(ToolGroupHint {
                    key: "grp".into(),
                    active_label: "Working".into(),
                    done_label: "Done".into(),
                    item_summary: "item".to_string(),
                })
            }
        }
        let mut renderers = ToolRendererRegistry::new();
        renderers.register("grouped_tool", Arc::new(GroupRenderer));
        let mut grouped_transcript = Transcript::new().with_tool_renderers(renderers);
        grouped_transcript.push_snapshot_message(&Message::user("newer"));
        let orphan_grouped = Message::assistant(vec![
            ContentBlock::tool_call("g-1", "grouped_tool", serde_json::json!({})),
            ContentBlock::tool_call("g-2", "grouped_tool", serde_json::json!({})),
        ]);
        grouped_transcript.prepend_messages(&[&orphan_grouped]);
        let group_cell = grouped_transcript
            .cells()
            .iter()
            .find(|c| matches!(&c.kind, CellKind::ActivityGroup { .. }))
            .expect("activity group prepended");
        assert!(group_cell.is_finalized());
        match &group_cell.kind {
            CellKind::ActivityGroup { entries, .. } => {
                for entry in entries {
                    if let ActivityEntry::Tool { tool, .. } = entry {
                        assert_eq!(tool.status, ToolStatus::Done);
                        assert!(tool.started_at.is_none());
                        assert!(tool.live_output.is_none());
                    }
                }
            }
            _ => unreachable!(),
        }
    }
}
