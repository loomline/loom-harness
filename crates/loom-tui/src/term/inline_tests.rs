use super::*;
use loom_app_client::{ContentBlock, Message, Role, ToolResult};
use loom_app_client::{SessionInfo, SessionStatus, Snapshot, SnapshotMessage};
use loom_protocol::{MessageDelta, SessionEvent};
use serde_json::json;
use vt100::Parser;

use crate::app::{AppState, Modal, SidePanelStatus, SubagentSidePanel};
use crate::transcript::{RenderOptions, Transcript};

fn snapshot(messages: Vec<Message>) -> Snapshot {
    Snapshot {
        session_id: "session".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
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

fn state_from(messages: Vec<Message>) -> AppState {
    AppState::from_snapshot(&snapshot(messages)).with_workspace("/work")
}

fn frame(renderer: &mut InlineRenderer, state: &mut AppState, w: u16, h: u16) -> String {
    let bytes = renderer.build_frame(state, w, h, &Theme::dark());
    String::from_utf8_lossy(&bytes).into_owned()
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn streaming_delta(index: usize, delta: &str) -> SessionEvent {
    SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::TextDelta {
            index,
            delta: delta.to_string(),
        },
    }
}

fn state_with_panel(parent: Vec<Message>) -> AppState {
    let mut state = state_from(parent);
    let mut panel = SubagentSidePanel::loading("child-inline");
    panel.status = SidePanelStatus::Ready;
    panel.transcript = Transcript::from_snapshot_messages(&[SnapshotMessage {
        entry_id: None,
        message: Message::assistant_text("CHILD_PANEL_OUTPUT"),
    }]);
    state.side_panel = Some(panel);
    state
}

fn screen_rows(screen: &vt100::Screen, width: u16, height: u16) -> Vec<String> {
    (0..height)
        .map(|row| {
            (0..width)
                .map(|col| {
                    screen
                        .cell(row, col)
                        .map(|cell| cell.contents())
                        .unwrap_or_default()
                })
                .collect::<String>()
        })
        .collect()
}

#[test]
fn startup_replay_commits_finalized_history_once() {
    let mut state = state_from(vec![
        Message::user("STARTUP_PROMPT"),
        Message::assistant_text("STARTUP_ANSWER"),
    ]);
    let mut renderer = InlineRenderer::default();

    let first = frame(&mut renderer, &mut state, 80, 24);
    assert!(first.contains("STARTUP_PROMPT"), "{first}");
    assert!(first.contains("STARTUP_ANSWER"), "{first}");
    assert_eq!(renderer.committed_cells, 2);
    assert!(renderer.committed_content);
    assert!(renderer.live_height <= 24);

    let second = frame(&mut renderer, &mut state, 80, 24);
    assert!(!second.contains("STARTUP_PROMPT"), "{second}");
    assert!(!second.contains("STARTUP_ANSWER"), "{second}");
    assert_eq!(renderer.committed_cells, 2);
    assert!(
        second.is_empty(),
        "unchanged live frame should skip repaint completely: {second:?}"
    );
}

#[test]
fn streaming_rows_stay_live_until_finalized_then_commit_once() {
    let mut state = state_from(Vec::new());
    let mut renderer = InlineRenderer::default();
    state.transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "a1".to_string(),
        role: Role::Assistant,
        turn_id: "turn-1".to_string(),
    });
    state
        .transcript
        .set_reveal_mode(crate::transcript::StreamingRevealMode::Instant);
    state
        .transcript
        .apply_event(&streaming_delta(0, "STREAM_OLD"));

    let mut parser = Parser::new(24, 80, 100);
    let live = frame(&mut renderer, &mut state, 80, 24);
    assert!(live.contains("STREAM_OLD"), "{live}");
    assert_eq!(renderer.committed_cells, 0);
    parser.process(live.as_bytes());
    assert!(parser.screen().contents().contains("STREAM_OLD"));

    state.transcript.apply_event(&SessionEvent::MessageEnd {
        message_id: "a1".to_string(),
        message: Message::assistant_text("FINAL_ANSWER"),
        context: None,
    });
    let committed = frame(&mut renderer, &mut state, 80, 24);
    assert!(committed.contains("FINAL_ANSWER"), "{committed}");
    assert_eq!(renderer.committed_cells, 1);
    parser.process(committed.as_bytes());
    let screen = parser.screen().contents();
    assert!(screen.contains("FINAL_ANSWER"), "{screen}");
    assert!(!screen.contains("STREAM_OLD"), "{screen}");

    let idle = frame(&mut renderer, &mut state, 80, 24);
    assert!(!idle.contains("FINAL_ANSWER"), "{idle}");
    assert_eq!(renderer.committed_cells, 1);
}

#[test]
fn commit_boundary_stops_at_unfinalized_cell_and_resumes() {
    let mut sn = snapshot(vec![
        Message::user("COMMITTED_USER"),
        Message::assistant(vec![ContentBlock::tool_call(
            "call-1",
            "demo_tool",
            json!({"action": "run"}),
        )]),
    ]);
    sn.status = SessionStatus::Running;
    let mut transcript = Transcript::from_snapshot(&sn);
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let (rows, next, content) = transcript.commit_finalized_lines(0, false, 80, &theme, options);
    let text: Vec<String> = rows.iter().map(line_text).collect();
    assert!(text.iter().any(|line| line.contains("COMMITTED_USER")));
    assert!(!text.iter().any(|line| line.contains("demo_tool")));
    // The finalized user cell and empty finalized assistant cell are
    // consumed; the running tool cell stops the commit.
    assert_eq!(next, 2);
    assert!(content);

    let (again, next_again, _) =
        transcript.commit_finalized_lines(next, content, 80, &theme, options);
    assert!(again.is_empty());
    assert_eq!(next_again, next);

    transcript.apply_event(&SessionEvent::ToolEnd {
        tool_call_id: "call-1".to_string(),
        tool_name: "demo_tool".to_string(),
        result: ToolResult::text("DONE_OUTPUT"),
        is_error: false,
        error: None,
        duration_ms: Some(5),
        truncated: None,
    });
    let (rows, next, _) = transcript.commit_finalized_lines(next, content, 80, &theme, options);
    assert_eq!(next, 3);
    assert!(!rows.is_empty());
    assert!(
        rows[0].spans.is_empty(),
        "separator is inserted before the resumed cell"
    );
    let text: Vec<String> = rows.iter().map(line_text).collect();
    assert!(
        text.iter().any(|line| line.contains("DONE_OUTPUT")),
        "{text:?}"
    );
}

#[test]
fn resize_redraws_live_region_without_rewriting_committed_history() {
    let mut state = state_from(vec![Message::user("RESIZE_HISTORY")]);
    let mut renderer = InlineRenderer::default();
    let mut parser = Parser::new(12, 80, 100);
    let first = frame(&mut renderer, &mut state, 80, 12);
    parser.process(first.as_bytes());
    assert!(parser.screen().contents().contains("RESIZE_HISTORY"));
    assert_eq!(renderer.committed_cells, 1);

    parser.set_size(8, 60);
    let resized = frame(&mut renderer, &mut state, 60, 8);
    assert!(!resized.contains("RESIZE_HISTORY"), "{resized}");
    assert_eq!(renderer.committed_cells, 1);
    assert!(renderer.live_height <= 8);
    parser.process(resized.as_bytes());
    assert!(parser.screen().contents().contains("RESIZE_HISTORY"));
    assert!(parser.screen().contents().contains("session"));

    parser.set_size(10, 100);
    let widened = frame(&mut renderer, &mut state, 100, 10);
    assert!(!widened.contains("RESIZE_HISTORY"), "{widened}");
    assert_eq!(renderer.committed_cells, 1);
    assert!(renderer.live_height <= 10);
}

#[test]
fn modal_and_palette_render_inside_bounded_live_region() {
    let mut state = state_from(vec![Message::user("COMMITTED")]);
    let mut renderer = InlineRenderer::default();
    let initial = frame(&mut renderer, &mut state, 60, 20);
    assert!(initial.contains("COMMITTED"));
    assert_eq!(renderer.committed_cells, 1);

    state.modals.push(Modal::Info {
        title: "InlineModalTitle".to_string(),
        body: "InlineModalBody".to_string(),
        scroll: 0,
    });
    let modal = frame(&mut renderer, &mut state, 60, 20);
    assert_eq!(renderer.committed_cells, 1);
    assert!(renderer.live_height <= 20);
    assert!(modal.contains("InlineModalTitle"), "{modal}");
    assert!(modal.contains("InlineModalBody"), "{modal}");
    assert!(
        modal.contains("\x1b[?25l"),
        "composer cursor is suppressed while a modal is open"
    );
    assert!(!modal.contains("COMMITTED"), "history is not recommitted");

    state.modals.clear();
    state.composer.set_text("/dis");
    state.sync_palette();
    let palette = frame(&mut renderer, &mut state, 60, 20);
    assert_eq!(renderer.committed_cells, 1);
    assert!(renderer.live_height <= 20);
    assert!(palette.contains("Commands"), "{palette}");
    assert!(palette.contains("/display"), "{palette}");
    assert!(!palette.contains("COMMITTED"));
}

#[test]
fn snapshot_replacement_starts_new_segment_without_erasing_history() {
    let mut state = state_from(vec![Message::user("OLD_HISTORY")]);
    let mut renderer = InlineRenderer::default();
    let mut parser = Parser::new(20, 80, 100);
    let first = frame(&mut renderer, &mut state, 80, 20);
    assert!(first.contains("OLD_HISTORY"));
    assert_eq!(renderer.committed_cells, 1);
    parser.process(first.as_bytes());

    state
        .transcript
        .replace_snapshot(&snapshot(vec![Message::user("NEW_HISTORY")]));
    let next = frame(&mut renderer, &mut state, 80, 20);
    assert_eq!(renderer.committed_cells, 1);
    assert!(next.contains("NEW_HISTORY"), "{next}");
    assert!(!next.contains("OLD_HISTORY"), "{next}");
    assert!(!next.contains("\x1b[2J"), "history is never cleared");
    parser.process(next.as_bytes());
    let screen = parser.screen().contents();
    assert!(screen.contains("OLD_HISTORY"), "{screen}");
    assert!(screen.contains("NEW_HISTORY"), "{screen}");
}

#[test]
fn tiny_terminals_and_long_live_content_degrade_safely() {
    let mut state = state_from(vec![Message::user("SMALL")]);
    let mut renderer = InlineRenderer::default();
    assert!(
        renderer
            .build_frame(&mut state, 0, 0, &Theme::dark())
            .is_empty()
    );
    assert!(
        renderer
            .build_frame(&mut state, 80, 0, &Theme::dark())
            .is_empty()
    );
    assert!(
        renderer
            .build_frame(&mut state, 0, 24, &Theme::dark())
            .is_empty()
    );
    let one = renderer.build_frame(&mut state, 1, 1, &Theme::dark());
    assert!(!one.is_empty());
    assert!(renderer.live_height <= 1);

    let long = "LIVE_LINE\n".repeat(200);
    let mut state = state_from(Vec::new());
    let mut renderer = InlineRenderer::default();
    state.transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "a1".to_string(),
        role: Role::Assistant,
        turn_id: "turn-1".to_string(),
    });
    state.transcript.apply_event(&streaming_delta(0, &long));
    let output = frame(&mut renderer, &mut state, 40, 10);
    assert!(renderer.live_height <= 10);
    assert!(renderer.live_height > 0);
    assert_eq!(renderer.committed_cells, 0);
    assert!(output.len() < long.len() * 8, "live output stays bounded");
    assert!(
        !output.contains("LIVE_LINE\nLIVE_LINE\nLIVE_LINE"),
        "bounded rows"
    );
}

#[test]
fn inline_commits_finalized_lines_at_main_width_with_side_panel_open() {
    let mut state = state_with_panel(vec![Message::user("PARENTWORD ".repeat(12))]);
    let mut renderer = InlineRenderer::default();
    let output = renderer.build_frame(&mut state, 100, 20, &Theme::dark());
    assert_eq!(renderer.committed_cells, 1);

    let mut parser = Parser::new(30, 100, 1000);
    parser.process(&output);
    let rows = screen_rows(parser.screen(), 100, 30);
    let parent_rows: Vec<&String> = rows
        .iter()
        .filter(|line| line.contains("PARENTWORD"))
        .collect();
    assert!(
        parent_rows.len() >= 3,
        "parent should wrap at the main width: {parent_rows:?}"
    );
    for line in &parent_rows {
        assert!(
            line.chars().skip(60).all(|c| c == ' '),
            "finalized line crossed main width: {line:?}"
        );
    }
    let joined = rows.join("\n");
    assert!(joined.contains("CHILD_PANEL_OUTPUT"), "{joined}");
    assert!(joined.contains("session child-inline"), "{joined}");

    state.transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "a1".to_string(),
        role: Role::Assistant,
        turn_id: "turn-1".to_string(),
    });
    state
        .transcript
        .set_reveal_mode(crate::transcript::StreamingRevealMode::Instant);
    state
        .transcript
        .apply_event(&streaming_delta(0, &"LIVEWORD ".repeat(10)));
    let live_output = renderer.build_frame(&mut state, 100, 20, &Theme::dark());
    assert_eq!(renderer.committed_cells, 1);
    // Feed the incremental diff frame into the same terminal parser so
    // unchanged rows (such as the side panel header) stay on screen.
    parser.process(&live_output);
    let live_rows = screen_rows(parser.screen(), 100, 30);
    let main_of = |line: &String| -> String { line.chars().take(60).collect() };
    let live_word_rows = live_rows
        .iter()
        .filter(|line| main_of(line).contains("LIVEWORD"))
        .count();
    assert!(live_word_rows >= 2, "{live_rows:?}");
    for line in &live_rows {
        let main = main_of(line);
        assert!(
            !main.contains("CHILD_PANEL_OUTPUT"),
            "panel output crossed into main width: {line:?}"
        );
        if main.contains("LIVEWORD") {
            assert!(
                !main.contains('│'),
                "live transcript row crossed into panel columns: {line:?}"
            );
        }
    }
    let live_word_count: usize = live_rows
        .iter()
        .map(|line| main_of(line).matches("LIVEWORD").count())
        .sum();
    assert_eq!(live_word_count, 10, "{live_rows:?}");
    let side_of = |line: &String| -> String { line.chars().skip(60).collect() };
    let side_joined = live_rows.iter().map(side_of).collect::<Vec<_>>().join("\n");
    assert!(side_joined.contains("CHILD_PANEL_OUTPUT"), "{live_rows:?}");
    assert!(
        side_joined.contains("session child-inline"),
        "{live_rows:?}"
    );
    assert!(
        live_rows
            .iter()
            .any(|line| line.chars().nth(60) == Some('│')),
        "panel separator missing at column 60: {live_rows:?}"
    );
}

#[test]
fn ansi_serializer_emits_theme_styles_for_vt100() {
    let mut state = state_from(vec![Message::user("STYLED")]);
    let mut renderer = InlineRenderer::default();
    let output = renderer.build_frame(&mut state, 80, 24, &Theme::dark());
    let mut parser = Parser::new(24, 80, 100);
    parser.process(&output);
    let screen = parser.screen();
    assert!(screen.contents().contains("STYLED"));
    let cells: Vec<_> = screen.cell(0, 0).into_iter().collect();
    assert!(!cells.is_empty());
    assert!(
        !matches!(cells[0].fgcolor(), vt100::Color::Default),
        "user marker should carry a resolved foreground color"
    );
}

#[test]
fn switching_tabs_preserves_per_transcript_commit_watermarks() {
    let mut tab_a = state_from(vec![
        Message::user("TAB_A_ONE"),
        Message::assistant_text("TAB_A_TWO"),
    ]);
    let mut tab_b = state_from(vec![
        Message::user("TAB_B_ONE"),
        Message::assistant_text("TAB_B_TWO"),
    ]);
    let mut renderer = InlineRenderer::default();

    let first_a = frame(&mut renderer, &mut tab_a, 80, 24);
    assert!(first_a.contains("TAB_A_ONE"), "{first_a}");
    assert!(first_a.contains("TAB_A_TWO"), "{first_a}");
    assert_eq!(renderer.committed_cells, 2);

    let to_b = frame(&mut renderer, &mut tab_b, 80, 24);
    assert!(to_b.contains("TAB_B_ONE"), "{to_b}");
    assert!(to_b.contains("TAB_B_TWO"), "{to_b}");
    assert_eq!(renderer.committed_cells, 2);

    let back_to_a = frame(&mut renderer, &mut tab_a, 80, 24);
    assert!(!back_to_a.contains("TAB_A_ONE"), "{back_to_a}");
    assert!(!back_to_a.contains("TAB_A_TWO"), "{back_to_a}");
    assert_eq!(renderer.committed_cells, 2);

    // Reloading via a fresh live-only transcript starts at watermark 0.
    let mut live_a = state_from(Vec::new());
    live_a.transcript = Transcript::new();
    live_a
        .transcript
        .push_notice("LIVE_A", crate::transcript::NoticeLevel::Dim);
    let mut live_b = state_from(Vec::new());
    live_b.transcript = Transcript::new();
    live_b
        .transcript
        .push_notice("LIVE_B", crate::transcript::NoticeLevel::Dim);

    let out_live_a = frame(&mut renderer, &mut live_a, 80, 24);
    assert!(out_live_a.contains("LIVE_A"), "{out_live_a}");
    let out_live_b = frame(&mut renderer, &mut live_b, 80, 24);
    assert!(out_live_b.contains("LIVE_B"), "{out_live_b}");
}

#[test]
fn width_shrink_preserves_committed_scrollback_history() {
    let mut state = state_from(vec![
        Message::user("COMMITTED_MARKER_ONE"),
        Message::user("COMMITTED_MARKER_TWO"),
    ]);
    let mut renderer = InlineRenderer::default();
    let mut parser = vt100::Parser::new(24, 80, 0);

    let initial = frame(&mut renderer, &mut state, 80, 24);
    parser.process(initial.as_bytes());
    assert!(parser.screen().contents().contains("COMMITTED_MARKER_ONE"));
    assert!(parser.screen().contents().contains("COMMITTED_MARKER_TWO"));

    // Narrow without shrinking height: committed history must stay intact.
    let narrowed = frame(&mut renderer, &mut state, 39, 24);
    parser.set_size(24, 39);
    parser.process(narrowed.as_bytes());
    let contents = parser.screen().contents();
    assert!(
        contents.contains("COMMITTED_MARKER_ONE") && contents.contains("COMMITTED_MARKER_TWO"),
        "width shrink erased committed scrollback:\n{contents}"
    );
}

#[test]
fn width_widen_never_climbs_with_stale_cursor_row() {
    let mut state = state_from(vec![
        Message::user("COMMITTED_SCROLLBACK_KEEP_A"),
        Message::user("COMMITTED_SCROLLBACK_KEEP_B"),
    ]);
    // Multi-line composer text puts the parked cursor on a row > 0 inside
    // the live region at the narrow width.
    state.composer.set_text("line1\nline2\nline3\nline4");
    let mut renderer = InlineRenderer::default();
    let mut parser = vt100::Parser::new(24, 40, 100);

    let initial = frame(&mut renderer, &mut state, 40, 24);
    parser.process(initial.as_bytes());
    let old_cursor_row = renderer.cursor_row;
    assert!(
        old_cursor_row > 0,
        "expected cursor below live home row, got {old_cursor_row}"
    );

    let widened = frame(&mut renderer, &mut state, 100, 24);
    let stale_cuu = format!("\x1b[{old_cursor_row}A");
    assert!(
        widened.starts_with("\r\n\x1b[0m\r\x1b[J"),
        "width widen must move to a fresh line before clearing: {widened:?}"
    );
    assert!(
        !widened.starts_with(&format!("\r\x1b[0m{stale_cuu}")),
        "width widen must not emit stale CUU into scrollback: {widened:?}"
    );
    parser.set_size(24, 100);
    parser.process(widened.as_bytes());
    let contents = parser.screen().contents();
    assert!(
        contents.contains("COMMITTED_SCROLLBACK_KEEP_A")
            && contents.contains("COMMITTED_SCROLLBACK_KEEP_B"),
        "width widen erased committed scrollback:\n{contents}"
    );
}

#[test]
fn row_diff_skips_unchanged_rows_and_preserves_right_border() {
    let mut state = state_from(Vec::new());
    state.transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "a1".to_string(),
        role: Role::Assistant,
        turn_id: "turn-1".to_string(),
    });
    state
        .transcript
        .set_reveal_mode(crate::transcript::StreamingRevealMode::Instant);
    state
        .transcript
        .apply_event(&streaming_delta(0, "HEADER_KEEP\n\nBODY_V1"));

    let mut renderer = InlineRenderer::default();
    let mut parser = Parser::new(16, 60, 100);

    let first = frame(&mut renderer, &mut state, 60, 16);
    parser.process(first.as_bytes());
    assert!(parser.screen().contents().contains("HEADER_KEEP"));
    assert!(parser.screen().contents().contains("BODY_V1"));

    // Modify only the second paragraph row; the unchanged header row must be skipped.
    state
        .transcript
        .apply_event(&streaming_delta(0, " BODY_V2"));
    let second = frame(&mut renderer, &mut state, 60, 16);
    assert!(
        !second.contains("HEADER_KEEP"),
        "unchanged row should not be repainted: {second:?}"
    );
    assert!(second.contains("BODY_V2"), "{second:?}");
    parser.process(second.as_bytes());
    let rows = screen_rows(parser.screen(), 60, 16);
    let joined = rows.join("\n");
    assert!(joined.contains("HEADER_KEEP"), "{joined}");
    assert!(joined.contains("BODY_V1"), "{joined}");
    assert!(joined.contains("BODY_V2"), "{joined}");

    // Also update composer text so the full-width top border row repaints via diff.
    state.composer.set_text("typed");
    let third = frame(&mut renderer, &mut state, 60, 16);
    parser.process(third.as_bytes());
    let rows = screen_rows(parser.screen(), 60, 16);
    let composer_row = rows
        .iter()
        .find(|row| row.starts_with('┌') || row.starts_with('╭'))
        .expect("composer top border row should be present");
    let last_char = composer_row.chars().nth(59);
    assert!(
        matches!(last_char, Some('┐' | '╮')),
        "full-width diff repaint clobbered right border: {composer_row:?}"
    );
}

#[test]
fn row_diff_shrink_clears_stale_trailing_rows() {
    let mut state = state_from(vec![Message::user("KEEP_HISTORY")]);
    let mut renderer = InlineRenderer::default();
    let mut parser = Parser::new(20, 60, 100);

    let initial = frame(&mut renderer, &mut state, 60, 20);
    parser.process(initial.as_bytes());
    let short_height = renderer.live_height;

    // Open a modal to grow the live region well beyond the base composer height.
    state.modals.push(Modal::Info {
        title: "TallModal".to_string(),
        body: "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8".to_string(),
        scroll: 0,
    });
    let tall = frame(&mut renderer, &mut state, 60, 20);
    let tall_height = renderer.live_height;
    assert!(tall_height > short_height, "expected live region to grow");
    parser.process(tall.as_bytes());
    assert!(parser.screen().contents().contains("TallModal"));

    // Close the modal so the live region shrinks in place.
    state.modals.clear();
    let shrunk = frame(&mut renderer, &mut state, 60, 20);
    assert!(
        renderer.live_height < tall_height,
        "expected live region to shrink"
    );
    assert!(
        shrunk.contains("\x1b[J"),
        "shrink path must clear trailing rows: {shrunk:?}"
    );

    parser.process(shrunk.as_bytes());
    let screen = parser.screen().contents();
    assert!(screen.contains("KEEP_HISTORY"), "{screen}");
    assert!(
        !screen.contains("TallModal"),
        "stale modal title remained after shrink:\n{screen}"
    );
    assert!(
        !screen.contains("line8"),
        "stale trailing line remained after shrink:\n{screen}"
    );
}

#[test]
fn row_diff_growth_at_bottom_scrolls_instead_of_clamping_cud() {
    let mut state = state_from(vec![Message::user("SCROLL_HISTORY")]);
    let mut renderer = InlineRenderer::default();
    let mut parser = Parser::new(10, 50, 100);

    let initial = frame(&mut renderer, &mut state, 50, 10);
    parser.process(initial.as_bytes());
    let old_height = renderer.live_height;

    // Stream live paragraphs so the live region grows across the bottom row of
    // the 10-row terminal.
    state.transcript.apply_event(&SessionEvent::MessageStart {
        message_id: "a1".to_string(),
        role: Role::Assistant,
        turn_id: "turn-1".to_string(),
    });
    state
        .transcript
        .set_reveal_mode(crate::transcript::StreamingRevealMode::Instant);
    state
        .transcript
        .apply_event(&streaming_delta(0, "row1\n\nrow2\n\nrow3"));
    let grown_once = frame(&mut renderer, &mut state, 50, 10);
    parser.process(grown_once.as_bytes());
    assert!(
        renderer.live_height > old_height,
        "expected live region to grow: old={old_height}, new={}",
        renderer.live_height
    );

    state
        .transcript
        .apply_event(&streaming_delta(0, "\n\nrow4\n\nrow5"));
    let grown_bottom = frame(&mut renderer, &mut state, 50, 10);
    parser.process(grown_bottom.as_bytes());
    let screen = parser.screen().contents();
    assert!(
        screen.contains("row5"),
        "grown row missing at bottom of terminal:\n{screen}"
    );
    // In vt100, scrollback() reports the current view offset, so scroll up
    // to confirm the committed history line survived in native scrollback.
    parser.set_scrollback(usize::MAX);
    let scrolled = parser.screen().contents();
    parser.set_scrollback(0);
    assert!(
        screen.contains("SCROLL_HISTORY") || scrolled.contains("SCROLL_HISTORY"),
        "history should stay intact or scroll into scrollback:\nvisible:\n{screen}\nscrolled:\n{scrolled}"
    );
}

#[test]
fn reset_leave_and_reflow_clear_previous_live_rows() {
    let mut state = state_from(vec![Message::user("ANCHOR_TEST")]);
    let mut renderer = InlineRenderer::default();

    let _ = frame(&mut renderer, &mut state, 60, 16);
    assert!(!renderer.previous_live_rows.is_empty());

    renderer.reset_anchor();
    assert!(renderer.previous_live_rows.is_empty());

    let _ = frame(&mut renderer, &mut state, 60, 16);
    assert!(!renderer.previous_live_rows.is_empty());

    let _ = renderer.leave_normal_screen();
    assert!(renderer.previous_live_rows.is_empty());

    let _ = frame(&mut renderer, &mut state, 60, 16);
    assert!(!renderer.previous_live_rows.is_empty());

    let reflowed = renderer.reflow(&mut state, 60, 16, &Theme::dark(), false);
    assert!(String::from_utf8_lossy(&reflowed).contains("\x1b[3J"));
    assert_eq!(
        renderer.previous_live_rows.len(),
        renderer.live_height as usize
    );
}

#[test]
fn scrollback_strategy_and_reflow_row_caps_match_terminal_profiles() {
    assert_eq!(
        scrollback_strategy_for_family(TerminalFamily::WindowsTerminal, None),
        ScrollbackStrategy::FullScreen
    );
    assert_eq!(
        scrollback_strategy_for_family(TerminalFamily::Iterm2, Some(Multiplexer::Zellij)),
        ScrollbackStrategy::ScrollRegionUp
    );
    assert_eq!(
        scrollback_strategy_for_family(TerminalFamily::WindowsTerminal, Some(Multiplexer::Zellij)),
        ScrollbackStrategy::ScrollRegionUp
    );
    assert_eq!(
        scrollback_strategy_for_family(TerminalFamily::Ghostty, None),
        ScrollbackStrategy::Standard
    );
    assert_eq!(
        scrollback_strategy_for_family(TerminalFamily::Kitty, Some(Multiplexer::Tmux)),
        ScrollbackStrategy::Standard
    );

    assert_eq!(reflow_row_cap_for_family(TerminalFamily::VSCode), 1000);
    assert_eq!(reflow_row_cap_for_family(TerminalFamily::WezTerm), 3500);
    assert_eq!(
        reflow_row_cap_for_family(TerminalFamily::WindowsTerminal),
        9000
    );
    assert_eq!(reflow_row_cap_for_family(TerminalFamily::Alacritty), 10000);
    assert_eq!(reflow_row_cap_for_family(TerminalFamily::Kitty), 4000);
    assert_eq!(reflow_row_cap_for_family(TerminalFamily::Unknown), 4000);
}

#[test]
fn reflow_applies_row_cap_and_advances_watermark_past_skipped_rows() {
    let messages: Vec<Message> = (0..12)
        .map(|i| Message::user(format!("MSG_ITEM_{i:02}")))
        .collect();
    let mut state = state_from(messages);
    let mut renderer = InlineRenderer::default();
    renderer.set_scrollback_strategy(ScrollbackStrategy::ScrollRegionUp);

    let out = renderer.reflow_with_cap(&mut state, 80, 24, &Theme::dark(), false, 3);
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.starts_with("\r\x1b[0m\x1b[r\x1b[H\x1b[2J\x1b[3J"),
        "ScrollRegionUp should reset scroll region before clearing: {text:?}"
    );
    assert!(
        !text.contains("MSG_ITEM_00"),
        "older committed rows should be capped out on reflow"
    );
    assert!(
        text.contains("MSG_ITEM_11"),
        "newest committed rows should be preserved on reflow: {text}"
    );
    assert_eq!(renderer.committed_cells, 12);

    // Subsequent frame must not re-emit the skipped older rows.
    let next = frame(&mut renderer, &mut state, 80, 24);
    assert!(
        !next.contains("MSG_ITEM_00"),
        "skipped rows must not reappear after watermark advance: {next:?}"
    );
}

#[test]
fn write_buffer_row_closes_osc8_and_sgr_even_when_empty() {
    let buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 0, 1));
    let mut out = Vec::new();
    let written = write_buffer_row(&mut out, &buf, 0, 0);
    assert_eq!(written, 0);
    assert_eq!(out, b"\x1b]8;;\x07\x1b[0m");
}
