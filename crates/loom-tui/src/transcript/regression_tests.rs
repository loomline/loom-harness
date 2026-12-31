//! Targeted regression tests for transcript invariants.

use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_app_client::{
    CompactionTrigger, ContentBlock, ErrorKind, Message, Role, SessionStatus, ToolResult,
};
use loom_protocol::ui_descriptors::UiRenderKind;
use loom_protocol::{
    MessageDelta, SessionEvent, SessionInfo, Snapshot, SnapshotMessage, ToolUpdate,
};
use serde_json::json;

use crate::theme::Theme;
use crate::tool::{ToolGroupHint, ToolRenderer, ToolRendererRegistry, ToolStatus};
use crate::width::display_width;

use super::error_card::append_tool_error_tag;
use super::{ActivityEntry, CellKind, NoticeLevel, RenderOptions, Transcript};

fn base_snapshot(status: SessionStatus, messages: Vec<Message>) -> Snapshot {
    Snapshot {
        session_id: "s-reg".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: messages
            .into_iter()
            .map(|message| SnapshotMessage {
                entry_id: None,
                message,
            })
            .collect(),
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    }
}

#[derive(Debug)]
struct GroupingRenderer;

impl ToolRenderer for GroupingRenderer {
    fn render_header(
        &self,
        name: &str,
        _arguments: &serde_json::Value,
        theme: &Theme,
        _width: usize,
    ) -> Vec<ratatui::text::Line<'static>> {
        vec![ratatui::text::Line::from(ratatui::text::Span::styled(
            name.to_string(),
            theme.tool,
        ))]
    }

    fn render_output(
        &self,
        view: &crate::tool::ToolView<'_>,
        _expanded: bool,
        theme: &Theme,
        _width: usize,
    ) -> Vec<ratatui::text::Line<'static>> {
        view.output
            .map(|text| {
                vec![ratatui::text::Line::from(ratatui::text::Span::styled(
                    text.to_string(),
                    theme.dim,
                ))]
            })
            .unwrap_or_default()
    }

    fn activity_group(&self, name: &str, _args: &serde_json::Value) -> Option<ToolGroupHint> {
        (name == "read").then(|| ToolGroupHint {
            key: "read_group".into(),
            active_label: "reading".into(),
            done_label: "read files".into(),
            item_summary: "read item".to_string(),
        })
    }
}

fn grouping_registry() -> ToolRendererRegistry {
    let mut registry = ToolRendererRegistry::new();
    registry.register("read", Arc::new(GroupingRenderer));
    registry
}

#[test]
fn prepend_merges_tool_call_into_existing_activity_group() {
    let mut transcript = Transcript::new().with_tool_renderers(grouping_registry());
    let snap = base_snapshot(
        SessionStatus::Running,
        vec![
            Message::assistant(vec![
                ContentBlock::tool_call("c1", "read", json!({})),
                ContentBlock::tool_call("c2", "read", json!({})),
            ]),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c2",
                Some("read".to_string()),
                vec![ContentBlock::text("result-2")],
                false,
            )]),
        ],
    );
    transcript.replace_snapshot(&snap);
    assert!(matches!(
        transcript.cells()[1].kind(),
        CellKind::ActivityGroup { .. }
    ));

    let older = [SnapshotMessage {
        entry_id: None,
        message: Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("read".to_string()),
            vec![ContentBlock::text("result-1")],
            false,
        )]),
    }];
    transcript.prepend_snapshot_messages(&older);

    let group_cells: Vec<_> = transcript
        .cells()
        .iter()
        .filter(|cell| matches!(cell.kind(), CellKind::ActivityGroup { .. }))
        .collect();
    assert_eq!(group_cells.len(), 1);
    let standalone_c1 = transcript
        .cells()
        .iter()
        .any(|cell| matches!(cell.kind(), CellKind::Tool { call_id, .. } if call_id == "c1"));
    assert!(!standalone_c1, "c1 must merge into existing ActivityGroup");

    if let CellKind::ActivityGroup { entries, .. } = group_cells[0].kind() {
        let c1 = entries
            .iter()
            .find_map(|entry| match entry {
                ActivityEntry::Tool { tool, .. } if tool.call_id == "c1" => Some(tool),
                _ => None,
            })
            .expect("c1 inside group");
        assert_eq!(c1.output, "result-1");
        assert_eq!(c1.status, ToolStatus::Done);
    }
    assert!(group_cells[0].is_finalized());
}

#[test]
fn prepend_merges_older_activity_group_entries_without_duplication() {
    let mut transcript = Transcript::new().with_tool_renderers(grouping_registry());
    let snap = base_snapshot(
        SessionStatus::Idle,
        vec![Message::tool_results(vec![ContentBlock::tool_result(
            "c2",
            Some("read".to_string()),
            vec![ContentBlock::text("new-out")],
            false,
        )])],
    );
    transcript.replace_snapshot(&snap);

    let older = [SnapshotMessage {
        entry_id: None,
        message: Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({"path": "a.rs"})),
            ContentBlock::tool_call("c2", "read", json!({"path": "b.rs"})),
        ]),
    }];
    transcript.prepend_snapshot_messages(&older);

    let c2_standalone = transcript
        .cells()
        .iter()
        .find_map(|cell| match cell.kind() {
            CellKind::Tool {
                call_id,
                arguments,
                output,
                ..
            } if call_id == "c2" => Some((arguments, output)),
            _ => None,
        })
        .expect("existing c2 standalone cell preserved");
    assert_eq!(c2_standalone.0, &json!({"path": "b.rs"}));
    assert_eq!(c2_standalone.1, "new-out");

    let c1_in_group = transcript.cells().iter().any(|cell| match cell.kind() {
        CellKind::ActivityGroup { entries, .. } => entries
            .iter()
            .any(|entry| matches!(entry, ActivityEntry::Tool { tool, .. } if tool.call_id == "c1")),
        _ => false,
    });
    assert!(c1_in_group, "unmatched c1 stays in prepended group");
    let c2_dup_in_group = transcript.cells().iter().any(|cell| match cell.kind() {
        CellKind::ActivityGroup { entries, .. } => entries
            .iter()
            .any(|entry| matches!(entry, ActivityEntry::Tool { tool, .. } if tool.call_id == "c2")),
        _ => false,
    });
    assert!(!c2_dup_in_group, "merged c2 must not duplicate in group");
}

#[test]
fn prepend_shifts_active_compaction_cell_index() {
    let mut transcript = Transcript::new();
    transcript.apply_event(&SessionEvent::CompactionStart {
        trigger: CompactionTrigger::Manual,
    });
    assert_eq!(transcript.active_compaction_cell, Some(0));

    transcript.prepend_snapshot_messages(&[
        SnapshotMessage {
            entry_id: None,
            message: Message::user("older 1"),
        },
        SnapshotMessage {
            entry_id: None,
            message: Message::user("older 2"),
        },
    ]);
    assert_eq!(transcript.active_compaction_cell, Some(2));
}

#[test]
fn assistant_uses_distinct_markdown_cache_slots_across_thinking() {
    let mut transcript = Transcript::from_snapshot(&base_snapshot(
        SessionStatus::Idle,
        vec![Message::assistant(vec![
            ContentBlock::text("first **bold** paragraph"),
            ContentBlock::thinking("reasoning block"),
            ContentBlock::text("second *italic* paragraph"),
        ])],
    ));
    let theme = Theme::dark();
    let _ = transcript.render_visible(60, 100, &theme, RenderOptions::default());
    match transcript.cells()[0].kind() {
        CellKind::Assistant { markdown_slots, .. } => {
            assert_eq!(markdown_slots.len(), 2);
        }
        other => panic!("expected assistant cell, got {other:?}"),
    }
}

#[test]
fn non_running_snapshot_finalizes_orphaned_tools_and_groups() {
    let mut transcript = Transcript::new().with_tool_renderers(grouping_registry());
    let snap = base_snapshot(
        SessionStatus::Idle,
        vec![Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({})),
            ContentBlock::tool_call("c2", "read", json!({})),
            ContentBlock::tool_call("c3", "bash", json!({"command": "sleep 10"})),
        ])],
    );
    transcript.replace_snapshot(&snap);

    for cell in transcript.cells() {
        assert!(cell.is_finalized(), "idle snapshot cells must be finalized");
        match cell.kind() {
            CellKind::Tool {
                status, started_at, ..
            } => {
                assert_eq!(*status, ToolStatus::Done);
                assert!(started_at.is_none());
            }
            CellKind::ActivityGroup {
                entries,
                started_at,
                ..
            } => {
                assert!(started_at.is_none());
                for entry in entries {
                    if let ActivityEntry::Tool { tool, .. } = entry {
                        assert_eq!(tool.status, ToolStatus::Done);
                        assert!(tool.started_at.is_none());
                    }
                }
            }
            _ => {}
        }
    }
}

#[test]
fn overlapping_message_start_and_mismatched_delta_finalize_previous_active_cell() {
    let mut transcript = Transcript::new();
    transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "m1".to_string(),
        role: Role::Assistant,
        turn_id: "t1".to_string(),
    });
    transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "m1".to_string(),
        delta: MessageDelta::TextDelta {
            index: 0,
            delta: "first".to_string(),
        },
    });
    assert!(!transcript.cells()[0].is_finalized());

    // Overlapping MessageStart for m2 finalizes m1.
    transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "m2".to_string(),
        role: Role::Assistant,
        turn_id: "t1".to_string(),
    });
    assert!(transcript.cells()[0].is_finalized());
    assert!(!transcript.cells()[1].is_finalized());

    // Mismatched delta for m3 finalizes m2.
    transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "m3".to_string(),
        delta: MessageDelta::TextDelta {
            index: 0,
            delta: "third".to_string(),
        },
    });
    assert!(transcript.cells()[1].is_finalized());
    assert!(!transcript.cells()[2].is_finalized());
}

#[test]
fn tool_updates_use_bounded_live_output_and_tool_end_clears_buffer() {
    let mut transcript = Transcript::new();
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "tc-live".to_string(),
        tool_name: "bash".to_string(),
        arguments: json!({"command": "yes"}),
    });
    let chunk = "a".repeat(super::live_output::LIVE_OUTPUT_MAX_LINE_BYTES * 3);
    transcript.apply_event(&SessionEvent::ToolUpdate {
        tool_call_id: "tc-live".to_string(),
        tool_name: "bash".to_string(),
        update: ToolUpdate::StdoutDelta { delta: chunk },
    });
    match transcript.cells()[0].kind() {
        CellKind::Tool {
            output,
            live_output,
            ..
        } => {
            assert!(live_output.as_ref().is_some_and(|b| b.is_bounded()));
            assert!(output.contains("bytes omitted)"));
        }
        other => panic!("expected tool cell, got {other:?}"),
    }
    transcript.apply_event(&SessionEvent::ToolEnd {
        tool_call_id: "tc-live".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult::text("final output"),
        is_error: false,
        error: None,
        duration_ms: Some(5),
        truncated: None,
    });
    match transcript.cells()[0].kind() {
        CellKind::Tool {
            output,
            live_output,
            ..
        } => {
            assert_eq!(output, "final output");
            assert!(live_output.is_none());
        }
        other => panic!("expected tool cell, got {other:?}"),
    }
}

#[test]
fn append_tool_error_tag_respects_width() {
    let theme = Theme::dark();
    let mut lines = vec![ratatui::text::Line::from("✓ bash very-long-command-name")];
    append_tool_error_tag(&mut lines, true, Some(ErrorKind::Timeout), &theme, 24);
    let rendered: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(display_width(&rendered) <= 24, "rendered={rendered:?}");
    assert!(rendered.contains("[timeout]"), "rendered={rendered:?}");

    let mut narrow = vec![ratatui::text::Line::from("✓ bash very-long-command-name")];
    append_tool_error_tag(&mut narrow, true, Some(ErrorKind::Timeout), &theme, 8);
    let narrow_text: String = narrow[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        display_width(&narrow_text) <= 8,
        "narrow_text={narrow_text:?}"
    );
}

#[test]
fn running_tool_elapsed_header_wraps_within_viewport_width() {
    let mut transcript = Transcript::new();
    let idx = transcript.push_cell(
        CellKind::Tool {
            call_id: "tc-run".to_string(),
            name: "bash".to_string(),
            arguments: json!({"command": "echo a-very-long-command-line"}),
            output: String::new(),
            live_output: None,
            progress: None,
            status: ToolStatus::Running,
            is_error: false,
            error_kind: None,
            duration_ms: None,
            started_at: Some(Instant::now() - Duration::from_secs(2)),
            truncated: None,
            structured_output: None,
            render_text: None,
        },
        false,
    );
    let theme = Theme::dark();
    let lines = transcript.render_visible(24, 20, &theme, RenderOptions::default());
    assert!(!lines.is_empty());
    let _ = idx;
    for line in &lines {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(display_width(&text) <= 24, "line overflowed: {text:?}");
    }
}

#[test]
fn custom_item_body_renders_as_markdown() {
    let theme = Theme::dark();
    let lines =
        super::render_items::render_custom_item("note", &[], "Hello **world**", true, 40, &theme);
    let has_bold_world = lines.iter().any(|line| {
        line.spans.iter().any(|span| {
            span.content.as_ref().contains("world")
                && span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
        })
    });
    assert!(has_bold_world, "expected bold markdown span in {lines:?}");
    let joined: String = lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        !joined.contains("**"),
        "raw markdown markers leaked: {joined}"
    );
    let _ = (UiRenderKind::Entry, NoticeLevel::Dim);
}

#[test]
fn scroll_to_cell_match_uses_live_render_width_before_first_render_and_on_resize() {
    let theme = Theme::dark();
    let opts = RenderOptions::default();

    // Case 1: before first render (viewport.width == 0), live width 40 keeps
    // short hard newlines from forming a false wrap match on line 0.
    let hard_newline_text = "alpha\nbeta\n\n\n\n\n\n\n\n\nalpha beta";
    let mut fresh = Transcript::from_snapshot(&base_snapshot(
        SessionStatus::Idle,
        vec![Message::user(hard_newline_text)],
    ));
    assert_eq!(fresh.viewport_width(), 0);
    let cell_id = fresh.cells()[0].id();
    fresh.scroll_to_cell_match(cell_id, "alpha beta".to_string(), false, 0, 0);
    let rows = fresh.render_rows(40, 3, &theme, opts);
    let joined: String = rows
        .iter()
        .map(|row| {
            row.line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("alpha beta"),
        "expected real match at live width 40, got:\n{joined}"
    );

    // Case 2: resize narrow (10) -> wide (40); stale width 10 would treat
    // "› alpha" + "beta" as a wrap break and jump to line 0 instead of line 10.
    let mut narrow_to_wide = Transcript::from_snapshot(&base_snapshot(
        SessionStatus::Idle,
        vec![Message::user(hard_newline_text)],
    ));
    let _ = narrow_to_wide.render_rows(10, 3, &theme, opts);
    assert_eq!(narrow_to_wide.viewport_width(), 10);
    let cell_id = narrow_to_wide.cells()[0].id();
    narrow_to_wide.scroll_to_cell_match(cell_id, "alpha beta".to_string(), false, 0, 0);
    let rows = narrow_to_wide.render_rows(40, 3, &theme, opts);
    let joined: String = rows
        .iter()
        .map(|row| {
            row.line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("alpha beta"),
        "expected narrow->wide resize to resolve real match at width 40, got:\n{joined}"
    );

    // Case 3: resize wide (40) -> narrow (10); stale width 40 would treat the
    // wrapped "› hello" / "  world" boundary as a hard break and fall back to
    // the end of the cell.
    let wrapped_text = "hello world\n\n\n\n\n\n\n\n\n\nend";
    let mut wide_to_narrow = Transcript::from_snapshot(&base_snapshot(
        SessionStatus::Idle,
        vec![Message::user(wrapped_text)],
    ));
    let _ = wide_to_narrow.render_rows(40, 3, &theme, opts);
    assert_eq!(wide_to_narrow.viewport_width(), 40);
    let cell_id = wide_to_narrow.cells()[0].id();
    wide_to_narrow.scroll_to_cell_match(cell_id, "hello world".to_string(), false, 0, 99);
    let rows = wide_to_narrow.render_rows(10, 3, &theme, opts);
    let joined: String = rows
        .iter()
        .map(|row| {
            row.line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("hello") && joined.contains("world"),
        "expected wide->narrow resize to resolve wrapped match at width 10, got:\n{joined}"
    );
    assert!(
        !joined.contains("end"),
        "must not fall back to bottom of cell on wide->narrow resize:\n{joined}"
    );
}
