mod transcript_support;

use loom_app_client::{Message, ToolResult};
use loom_protocol::SnapshotMessage;
use loom_tui::{AssistantPart, CellKind, ToolStatus, Transcript, TranscriptSearch};
use ratatui::text::Line;
use serde_json::json;
use transcript_support::*;

fn lines_to_text(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn entry(id: &str, message: Message) -> SnapshotMessage {
    SnapshotMessage {
        entry_id: Some(id.to_string()),
        message,
    }
}

fn assistant_text(cell: &loom_tui::Cell) -> String {
    match cell.kind() {
        CellKind::Assistant { parts, .. } => parts
            .iter()
            .filter_map(|part| match part {
                AssistantPart::Text(text) => Some(text.as_str()),
                AssistantPart::Thinking(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("not an assistant cell: {other:?}"),
    }
}

#[test]
fn prepend_keeps_chronological_order_ids_and_live_streaming_cell() {
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::user("newer prompt"),
        Message::assistant_text("newest reply"),
    ]));
    let existing_ids: Vec<_> = transcript.cells().iter().map(|cell| cell.id()).collect();
    // Start a live streaming assistant cell before backfilling older history.
    assert!(transcript.apply_event(&text_delta("live", 0, "stream")));
    let live_id = transcript.cells()[2].id();
    assert!(!transcript.cells()[2].is_finalized());

    transcript.prepend_snapshot_messages(&[
        entry("e0", Message::user("oldest prompt")),
        entry("e1", Message::assistant_text("older reply")),
    ]);

    assert_eq!(transcript.cells().len(), 5);
    assert_eq!(transcript.cells()[2].id(), existing_ids[0]);
    assert_eq!(transcript.cells()[3].id(), existing_ids[1]);
    assert_eq!(transcript.cells()[4].id(), live_id);
    let all_ids: std::collections::HashSet<_> =
        transcript.cells().iter().map(|cell| cell.id()).collect();
    assert_eq!(all_ids.len(), 5);

    let rendered = lines_to_text(&render_all(&mut transcript, 80));
    let positions: Vec<usize> = [
        "oldest prompt",
        "older reply",
        "newer prompt",
        "newest reply",
        "stream",
    ]
    .iter()
    .map(|needle| rendered.find(needle).expect("rendered content"))
    .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));

    // The live cell index shifted but deltas still update the streaming cell.
    assert!(transcript.apply_event(&text_delta("live", 0, " more")));
    assert_eq!(assistant_text(&transcript.cells()[4]), "stream more");
}

#[test]
fn prepend_merges_cross_boundary_tool_cell_and_rebuilds_tool_index() {
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::tool_results(vec![tool_result(
            "c0",
            Some("bash"),
            vec![text_block("new output")],
            false,
        )]),
        Message::user("newer prompt"),
    ]));
    let tool_index = transcript
        .cells()
        .iter()
        .position(|cell| matches!(cell.kind(), CellKind::Tool { call_id, .. } if call_id == "c0"))
        .expect("existing standalone tool cell");
    let existing_tool_id = transcript.cells()[tool_index].id();
    let existing_tool_finalized = transcript.cells()[tool_index].is_finalized();

    transcript.prepend_snapshot_messages(&[
        entry(
            "a0",
            Message::assistant(vec![tool_call("c0", "bash", bash_args("ls"))]),
        ),
        entry(
            "t0",
            Message::tool_results(vec![tool_result(
                "c0",
                Some("bash"),
                vec![text_block("older output")],
                false,
            )]),
        ),
        entry(
            "a1",
            Message::assistant(vec![tool_call("c1", "read", json!({"path": "a.rs"}))]),
        ),
        entry(
            "t1",
            Message::tool_results(vec![tool_result(
                "c1",
                Some("read"),
                vec![text_block("file contents")],
                false,
            )]),
        ),
    ]);

    let c0_cells: Vec<_> = transcript
        .cells()
        .iter()
        .filter(|cell| matches!(cell.kind(), CellKind::Tool { call_id, .. } if call_id == "c0"))
        .collect();
    assert_eq!(
        c0_cells.len(),
        1,
        "cross-boundary tool cell must not duplicate"
    );
    assert_eq!(c0_cells[0].id(), existing_tool_id);
    assert_eq!(c0_cells[0].is_finalized(), existing_tool_finalized);
    match c0_cells[0].kind() {
        CellKind::Tool {
            call_id,
            name,
            arguments,
            output,
            status,
            ..
        } => {
            assert_eq!(call_id, "c0");
            assert_eq!(name, "bash");
            assert_eq!(arguments, &bash_args("ls"));
            assert_eq!(output, "new output");
            assert_eq!(*status, ToolStatus::Done);
        }
        other => panic!("unexpected kind: {other:?}"),
    }

    let c1_index = transcript
        .cells()
        .iter()
        .position(|cell| matches!(cell.kind(), CellKind::Tool { call_id, .. } if call_id == "c1"))
        .expect("prepended c1 tool cell");
    let c1_id = transcript.cells()[c1_index].id();
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "read",
        ToolResult::text("updated output"),
        false,
        None,
        Some(12),
        None,
    )));
    assert_eq!(transcript.cells()[c1_index].id(), c1_id);
    assert!(transcript.cells()[c1_index].is_finalized());
    match transcript.cells()[c1_index].kind() {
        CellKind::Tool { output, .. } => assert_eq!(output, "updated output"),
        other => panic!("unexpected kind: {other:?}"),
    }

    // Search recomputation sees both the mixed tool cell and newer cells.
    let mut search = TranscriptSearch::new();
    search.open();
    search.set_query("ls");
    search.recompute(&transcript, true);
    assert!(
        search
            .matches()
            .iter()
            .any(|matched| matched.cell_id == existing_tool_id)
    );
}

#[test]
fn prepend_preserves_history_search_matches_in_order() {
    let transcript = Transcript::from_snapshot(&snapshot(vec![Message::user("needle newer")]));
    let mut transcript = transcript;
    transcript.prepend_snapshot_messages(&[
        entry("e1", Message::user("needle older one")),
        entry("e2", Message::assistant_text("no match")),
        entry(
            "e3",
            Message::assistant(vec![thinking_block("needle in thinking")]),
        ),
    ]);
    let mut search = TranscriptSearch::new();
    search.open();
    search.set_query("needle");
    search.recompute(&transcript, true);
    assert_eq!(search.match_count(), 3);
    let offsets: Vec<usize> = search
        .matches()
        .iter()
        .map(|matched| matched.start)
        .collect();
    assert_eq!(offsets, vec![0, 0, 0]);
    // Matches follow cell order: prepended cells first, existing last.
    let cell_ids: Vec<_> = search
        .matches()
        .iter()
        .map(|matched| matched.cell_id)
        .collect();
    assert_eq!(cell_ids[0], transcript.cells()[0].id());
    assert_eq!(cell_ids[1], transcript.cells()[2].id());
    assert_eq!(cell_ids[2], transcript.cells()[3].id());
}

#[test]
fn prepend_keeps_viewport_stable_when_top_row_is_a_separator() {
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::user("newer one"),
        Message::user("newer two"),
        Message::user("newer three"),
    ]));
    let theme = loom_tui::Theme::dark();
    let rows = transcript.render_rows(80, 4, &theme, Default::default());
    // The tail viewport starts on the separator row before the second cell.
    assert_eq!(rows[0].cell_id, None);
    let anchored_id = rows[1].cell_id.expect("cell below separator");
    assert_eq!(rows[1].line_index, Some(0));

    transcript.prepend_snapshot_messages(&[
        entry("o1", Message::user("older one")),
        entry("o2", Message::user("older two")),
    ]);
    let rows = transcript.render_rows(80, 4, &theme, Default::default());
    assert_eq!(
        rows[0].cell_id, None,
        "the separator above the anchored cell stays at the viewport top"
    );
    assert_eq!(rows[1].cell_id, Some(anchored_id));
    assert_eq!(rows[1].line_index, Some(0));
}

struct PrefixItemRenderer;

impl loom_tui::TranscriptItemRenderer for PrefixItemRenderer {
    fn classify(&self, message: &Message) -> Option<loom_tui::TranscriptItem> {
        let text = message.content.iter().find_map(|block| match block {
            loom_app_client::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })?;
        let body = text.strip_prefix("[custom] ")?;
        Some(loom_tui::TranscriptItem {
            custom_type: "custom".to_string(),
            header: "custom header".to_string(),
            meta: Vec::new(),
            text: body.to_string(),
            child_session_id: None,
        })
    }
}

#[test]
fn prepend_preserves_item_renderers_and_render_descriptors() {
    use loom_app_client::{ContentBlock, MessageProvenance, Role};
    use loom_protocol::ui_descriptors::{UiRenderDescriptor, UiRenderKind};
    use std::collections::BTreeMap;

    let mut descriptors = BTreeMap::new();
    descriptors.insert(
        (
            "demo".to_string(),
            UiRenderKind::Message,
            "card".to_string(),
        ),
        UiRenderDescriptor {
            extension: "demo".to_string(),
            kind: UiRenderKind::Message,
            custom_type: "card".to_string(),
            title: Some("Card".to_string()),
            label: None,
            accent: None,
            fallback_text: "descriptor body".to_string(),
            structured_content: None,
            slots: None,
            group_key: None,
            group_label: None,
        },
    );
    descriptors.insert(
        (
            "demo".to_string(),
            UiRenderKind::Tool,
            "custom_tool".to_string(),
        ),
        UiRenderDescriptor {
            extension: "demo".to_string(),
            kind: UiRenderKind::Tool,
            custom_type: "custom_tool".to_string(),
            title: None,
            label: None,
            accent: None,
            fallback_text: "tool fallback".to_string(),
            structured_content: None,
            slots: None,
            group_key: None,
            group_label: None,
        },
    );
    let mut item_renderers = loom_tui::TranscriptItemRendererRegistry::new();
    item_renderers.register(std::sync::Arc::new(PrefixItemRenderer));

    let mut transcript = Transcript::from_snapshot_with_renderers(
        &snapshot(vec![Message::user("newest")]),
        item_renderers,
        descriptors,
    );

    let mut ext_message = Message::new(
        Role::Assistant,
        vec![ContentBlock::Custom {
            kind: "card".to_string(),
            data: json!({"ok": true}),
        }],
    );
    ext_message.provenance = Some(MessageProvenance {
        source: "extension:demo".to_string(),
        trust: loom_app_client::ContextTrust::Trusted,
        kind: "card".to_string(),
    });

    transcript.prepend_snapshot_messages(&[
        entry("c1", Message::user("[custom] older item")),
        entry("m1", ext_message),
        entry(
            "t1",
            Message::tool_results(vec![tool_result(
                "call-1",
                Some("custom_tool"),
                vec![text_block("ok")],
                false,
            )]),
        ),
    ]);

    assert!(
        matches!(
            transcript.cells()[0].kind(),
            CellKind::CustomItem { text, .. } if text == "older item"
        ),
        "prepended custom item: {:?}",
        transcript.cells()[0].kind()
    );
    assert!(
        matches!(
            transcript.cells()[1].kind(),
            CellKind::Rendered { text, .. } if text == "descriptor body"
        ),
        "prepended rendered descriptor: {:?}",
        transcript.cells()[1].kind()
    );
    assert!(
        matches!(
            transcript.cells()[2].kind(),
            CellKind::Tool { render_text: Some(text), .. } if text == "tool fallback"
        ),
        "prepended tool descriptor: {:?}",
        transcript.cells()[2].kind()
    );
}
