use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::ContentBlock;
use loom_app_client::{SessionHistoryResult, SessionLoadResult, Snapshot, SnapshotMessage};
use loom_tui::app::modal_for_interaction;
use loom_tui::input::{MouseAction, MouseButton, MouseInput};
use loom_tui::{
    AppState, Effect, KeyStroke, MouseSettings, OpenedSession, RpcOutcome, Scene, SidePanelStatus,
    TermInput, Theme, compose, display_width,
};
use ratatui::layout::Rect;

fn compose_scene(state: &mut AppState, width: u16, height: u16) -> Scene {
    compose(state, Rect::new(0, 0, width, height), &Theme::dark())
}

fn row_text(row: &loom_tui::TranscriptRow) -> String {
    row.line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn locate(scene: &Scene, needle: &str) -> (u16, u16) {
    let area = scene.transcript.area;
    for (index, row) in scene.transcript.rows.iter().enumerate() {
        let text = row_text(row);
        if let Some(byte) = text.find(needle) {
            let column = display_width(&text[..byte]) as u16;
            return (area.x + column, area.y + index as u16);
        }
    }
    panic!("{needle:?} not visible in transcript");
}

fn mouse(state: &mut AppState, action: MouseAction, column: u16, row: u16) -> Vec<Effect> {
    state.handle_term(TermInput::Mouse(MouseInput {
        action,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }))
}

fn down(state: &mut AppState, column: u16, row: u16) -> Vec<Effect> {
    mouse(state, MouseAction::Down(MouseButton::Left), column, row)
}

fn drag(state: &mut AppState, column: u16, row: u16) -> Vec<Effect> {
    mouse(state, MouseAction::Drag(MouseButton::Left), column, row)
}

fn up(state: &mut AppState, column: u16, row: u16) -> Vec<Effect> {
    mouse(state, MouseAction::Up(MouseButton::Left), column, row)
}

fn message_state(text: &str) -> AppState {
    state_with(&snapshot_with(vec![entry("a1", assistant_message(text))]))
}

fn cursor_order(state: &AppState) -> (usize, usize, usize) {
    let point = state.select_mode.cursor().expect("select cursor");
    let cell = state
        .transcript
        .cells()
        .iter()
        .position(|cell| cell.id() == point.cell_id)
        .expect("cursor cell exists");
    (cell, point.line_index, point.char_offset)
}

#[test]
fn mouse_drag_selects_text_and_copy_on_select_emits_copy_effect() {
    let mut state = message_state("alpha beta gamma");
    state.set_mouse_settings(MouseSettings::default().with_copy_on_select(true));
    let scene = compose_scene(&mut state, 60, 12);
    let (column, row) = locate(&scene, "beta");

    assert!(down(&mut state, column, row).is_empty());
    assert!(drag(&mut state, column + 4, row).is_empty());
    assert_eq!(state.selection.text(&state.transcript), "beta");
    let effects = up(&mut state, column + 4, row);
    assert_eq!(effects, vec![Effect::CopySelection("beta".to_string())]);
    assert!(!state.selection.is_empty());
}

#[test]
fn copy_on_select_default_off_keeps_selection_until_copy_action() {
    let mut state = message_state("alpha beta gamma");
    let scene = compose_scene(&mut state, 60, 12);
    let (column, row) = locate(&scene, "alpha");

    down(&mut state, column, row);
    drag(&mut state, column + 5, row);
    assert!(up(&mut state, column + 5, row).is_empty());
    assert_eq!(state.selection.text(&state.transcript), "alpha");

    let effects = press(&mut state, key(KeyCode::F(4)));
    assert_eq!(effects, vec![Effect::CopySelection("alpha".to_string())]);
}

#[test]
fn double_and_triple_click_select_word_and_line() {
    let mut state = message_state("alpha beta gamma");
    let scene = compose_scene(&mut state, 60, 12);
    let (column, row) = locate(&scene, "beta");

    down(&mut state, column, row);
    up(&mut state, column, row);
    assert!(state.selection.is_empty());

    down(&mut state, column, row);
    up(&mut state, column, row);
    assert_eq!(state.selection.text(&state.transcript), "beta");

    down(&mut state, column, row);
    up(&mut state, column, row);
    assert_eq!(state.selection.text(&state.transcript), "alpha beta gamma");

    let effects = press(&mut state, key(KeyCode::F(4)));
    assert_eq!(
        effects,
        vec![Effect::CopySelection("alpha beta gamma".to_string())]
    );
}

#[test]
fn double_click_maps_wide_characters_and_combining_graphemes() {
    let mut state = message_state("你好世界 ok");
    let scene = compose_scene(&mut state, 60, 12);
    let (column, row) = locate(&scene, "好");
    down(&mut state, column, row);
    up(&mut state, column, row);
    down(&mut state, column, row);
    up(&mut state, column, row);
    assert_eq!(state.selection.text(&state.transcript), "你好世界");

    let mut state = message_state("e\u{301}cole test");
    let scene = compose_scene(&mut state, 60, 12);
    let (column, row) = locate(&scene, "cole");
    down(&mut state, column, row);
    up(&mut state, column, row);
    down(&mut state, column, row);
    up(&mut state, column, row);
    assert_eq!(state.selection.text(&state.transcript), "e\u{301}cole");
}

#[test]
fn mouse_drag_across_wrapped_rows_extracts_newline_joined_text() {
    let mut state =
        message_state("alpha beta gamma delta epsilon zeta eta theta iota kappa lambda");
    state.set_mouse_settings(MouseSettings::default().with_copy_on_select(true));
    let scene = compose_scene(&mut state, 16, 20);
    let rows = &scene.transcript.rows;
    assert!(rows.len() >= 2, "message must wrap across rows");
    let first = row_text(&rows[0]);
    let second = row_text(&rows[1]);
    let area = scene.transcript.area;
    let second_end = area.x + display_width(&second) as u16;

    down(&mut state, area.x, area.y);
    drag(&mut state, second_end, area.y + 1);
    let expected = format!("{first}\n{second}");
    assert_eq!(state.selection.text(&state.transcript), expected);
    let effects = up(&mut state, second_end, area.y + 1);
    assert_eq!(effects, vec![Effect::CopySelection(expected)]);
}

#[test]
fn wheel_scrolls_fullscreen_transcript_and_is_ignored_inline() {
    let messages: Vec<_> = (0..20)
        .map(|index| {
            entry(
                &format!("m{index}"),
                user_message(&format!("message {index}")),
            )
        })
        .collect();
    let mut state = state_with(&snapshot_with(messages.clone()));
    let scene = compose_scene(&mut state, 40, 8);
    let area = scene.transcript.area;
    let row = area.y;
    let before = state.transcript.viewport_offset();
    assert!(state.transcript.is_following());
    mouse(&mut state, MouseAction::ScrollUp, area.x + 1, row);
    assert!(!state.transcript.is_following());
    let after = state.transcript.viewport_offset();
    assert!(after < before, "offset {before} -> {after}");

    let mut inline = state_with(&snapshot_with(messages));
    inline.terminal_mode = loom_tui::TerminalMode::Inline;
    let scene = compose_scene(&mut inline, 40, 8);
    let area = scene.transcript.area;
    let before = inline.transcript.viewport_offset();
    assert!(mouse(&mut inline, MouseAction::ScrollUp, area.x + 1, area.y).is_empty());
    assert!(inline.transcript.is_following());
    assert_eq!(inline.transcript.viewport_offset(), before);
}

#[test]
fn select_mode_navigates_selects_copies_and_exits_without_touching_composer() {
    let mut state = state_with(&snapshot_with(vec![
        entry("u1", user_message("alpha beta")),
        entry("u2", user_message("second line")),
    ]));
    state.composer.set_text("draft");
    compose_scene(&mut state, 60, 12);

    assert!(press(&mut state, key(KeyCode::F(2))).is_empty());
    assert!(state.select_mode.is_active());
    assert!(state.selection.is_empty());
    let start = state.select_mode.cursor().expect("select cursor");
    assert_eq!(start.line_index, 0);
    assert_eq!(start.char_offset, 0);

    press(&mut state, key(KeyCode::Right));
    assert_eq!(state.select_mode.cursor().unwrap().char_offset, 1);
    press(&mut state, key(KeyCode::Left));
    assert_eq!(state.select_mode.cursor().unwrap().char_offset, 0);

    press(&mut state, ch('v'));
    assert!(state.select_mode.anchor().is_some());
    const SELECTED: &str = "\u{203a} alpha beta\n\u{203a} second line";
    press(&mut state, key(KeyCode::End));
    let last = state.select_mode.cursor().expect("select cursor");
    assert_ne!(last.cell_id, start.cell_id);
    assert_eq!(state.selection.text(&state.transcript), SELECTED);

    // Keys stay captured by select mode; the composer draft is untouched.
    let effects = press(&mut state, ch('y'));
    assert_eq!(effects, vec![Effect::CopySelection(SELECTED.to_string())]);
    assert!(state.composer.expanded_text() == "draft");
    press(&mut state, ch('x'));
    assert_eq!(state.composer.expanded_text(), "draft");

    let scene = compose_scene(&mut state, 60, 12);
    let footer = scene.footer.as_ref().expect("footer").lines[0]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(footer.contains("select:"), "{footer}");
    assert!(footer.contains("v select"), "{footer}");

    press(&mut state, key(KeyCode::Esc));
    assert!(!state.select_mode.is_active());
    assert!(state.selection.is_empty());
    assert_eq!(state.composer.expanded_text(), "draft");
    let scene = compose_scene(&mut state, 60, 12);
    let footer = scene.footer.as_ref().expect("footer").lines[0]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(!footer.contains("select:"), "{footer}");
}

#[test]
fn select_mode_navigation_supports_pages_home_end_and_g() {
    let messages: Vec<_> = (0..12)
        .map(|index| entry(&format!("m{index}"), user_message(&format!("line {index}"))))
        .collect();
    let mut state = state_with(&snapshot_with(messages));
    compose_scene(&mut state, 40, 12);

    press(&mut state, key(KeyCode::F(2)));
    let start = cursor_order(&state);
    press(&mut state, key(KeyCode::PageDown));
    let paged = cursor_order(&state);
    assert!(paged > start);
    press(&mut state, key(KeyCode::PageUp));
    let page_up = cursor_order(&state);
    assert!(page_up < paged);
    press(&mut state, ch('G'));
    let bottom = cursor_order(&state);
    assert!(bottom > start);
    assert!(state.select_mode.cursor().unwrap().char_offset > 0);
    press(&mut state, ch('g'));
    assert_eq!(cursor_order(&state), (0, 0, 0));
    press(&mut state, key(KeyCode::End));
    assert_eq!(cursor_order(&state), bottom);
    press(&mut state, key(KeyCode::Home));
    assert_eq!(cursor_order(&state), (0, 0, 0));

    // `v` toggles selection off at the current cursor.
    press(&mut state, ch('v'));
    press(&mut state, key(KeyCode::Down));
    assert!(!state.selection.is_empty());
    press(&mut state, ch('v'));
    assert!(state.selection.is_empty());
    assert!(state.select_mode.anchor().is_none());

    // F2 toggles select mode off as well.
    press(&mut state, key(KeyCode::F(2)));
    assert!(!state.select_mode.is_active());
}

#[test]
fn inline_and_empty_transcript_reject_selection_and_copy() {
    let mut inline = message_state("hello");
    inline.terminal_mode = loom_tui::TerminalMode::Inline;
    let scene = compose_scene(&mut inline, 60, 12);
    let (column, row) = locate(&scene, "hello");
    assert!(down(&mut inline, column, row).is_empty());
    assert!(drag(&mut inline, column + 3, row).is_empty());
    assert!(up(&mut inline, column + 3, row).is_empty());
    assert!(inline.selection.is_empty());

    let effects = press(&mut inline, key(KeyCode::F(2)));
    assert!(effects.is_empty());
    assert!(!inline.select_mode.is_active());
    let hint = inline.status_hint.clone().unwrap_or_default();
    assert!(hint.contains("fullscreen"), "{hint}");
    let effects = press(&mut inline, key(KeyCode::F(4)));
    assert!(effects.is_empty());
    let hint = inline.status_hint.clone().unwrap_or_default();
    assert!(hint.contains("fullscreen"), "{hint}");

    let mut empty = new_state();
    compose_scene(&mut empty, 60, 12);
    assert!(press(&mut empty, key(KeyCode::F(2))).is_empty());
    assert!(!empty.select_mode.is_active());
    assert!(press(&mut empty, key(KeyCode::F(4))).is_empty());
    assert!(down(&mut empty, 0, 0).is_empty());
    assert!(empty.selection.is_empty());
}

#[test]
fn modal_takes_precedence_over_select_mode_capture() {
    let mut state = message_state("alpha beta");
    compose_scene(&mut state, 60, 12);
    press(&mut state, key(KeyCode::F(2)));
    let before = state.select_mode.cursor();
    state.modals.push(modal_for_interaction(&approval("int-1")));

    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    assert_eq!(state.select_mode.cursor(), before);
    assert!(state.select_mode.is_active());

    let effects = press(&mut state, key(KeyCode::Esc));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveInteraction { .. }]
    ));
    assert!(state.modals.is_empty());
    assert!(state.select_mode.is_active());

    press(&mut state, key(KeyCode::Esc));
    assert!(!state.select_mode.is_active());
}

#[test]
fn scene_highlights_selection_and_cursor_and_keeps_search_modifiers() {
    let theme = Theme::dark();
    let mut state = message_state("alpha needle beta");
    press(&mut state, ctrl('f'));
    type_text(&mut state, "needle");
    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let (column, row) = locate(&scene, "needle");

    down(&mut state, column, row);
    drag(&mut state, column + 6, row);
    up(&mut state, column + 6, row);
    assert_eq!(state.selection.text(&state.transcript), "needle");

    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let mut highlighted = false;
    let mut kept_bold = false;
    for transcript_row in &scene.transcript.rows {
        if row_text(transcript_row) != "alpha needle beta" {
            continue;
        }
        for span in &transcript_row.line.spans {
            if span.style.bg == theme.selection.bg {
                highlighted = true;
                if span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
                {
                    kept_bold = true;
                }
            }
        }
    }
    assert!(highlighted, "selection style applied over search row");
    assert!(
        kept_bold,
        "search emphasis modifiers stay on selected match"
    );
    assert_eq!(state.search.query(), "needle");

    press(&mut state, key(KeyCode::Esc));
    assert!(!state.search.is_active());

    let mut state = message_state("plain text");
    compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    press(&mut state, key(KeyCode::F(2)));
    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let mut cursor_styled = false;
    for transcript_row in &scene.transcript.rows {
        for span in &transcript_row.line.spans {
            if span
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
            {
                cursor_styled = true;
            }
        }
    }
    assert!(cursor_styled, "select-mode cursor highlighted");

    press(&mut state, key(KeyCode::Esc));
    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let mut silent = true;
    for transcript_row in &scene.transcript.rows {
        for span in &transcript_row.line.spans {
            if span
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
            {
                silent = false;
            }
        }
    }
    assert!(silent, "no cursor highlight after exit");
}

#[test]
fn snapshot_replacement_and_session_switch_clear_selection() {
    let mut state = message_state("alpha beta");
    let scene = compose_scene(&mut state, 60, 12);
    let (column, row) = locate(&scene, "alpha");
    down(&mut state, column, row);
    drag(&mut state, column + 5, row);
    up(&mut state, column + 5, row);
    assert!(!state.selection.is_empty());

    state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snapshot_with(vec![entry("a2", assistant_message("fresh"))]),
        }),
    });
    assert!(state.selection.is_empty());
    assert!(!state.select_mode.is_active());

    let mut state = message_state("alpha beta");
    compose_scene(&mut state, 60, 12);
    press(&mut state, key(KeyCode::F(2)));
    assert!(state.select_mode.is_active());
    let snapshot: Snapshot = snapshot_with(vec![entry("a3", assistant_message("other"))]);
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: SESSION.to_string(),
        snapshot: Box::new(snapshot),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert!(state.selection.is_empty());
    assert!(!state.select_mode.is_active());
}

fn panel_history(
    session_id: &str,
    messages: Vec<loom_app_client::Message>,
) -> SessionHistoryResult {
    SessionHistoryResult {
        session_id: session_id.to_string(),
        leaf: None,
        messages: messages
            .into_iter()
            .map(|message| SnapshotMessage {
                entry_id: None,
                message,
            })
            .collect(),
        next_cursor: None,
        child_event_cursor: None,
    }
}

fn state_with_ready_panel() -> AppState {
    let mut messages: Vec<SnapshotMessage> = (0..40)
        .map(|index| {
            entry(
                &format!("p{index}"),
                user_message(&format!("parent line {index}")),
            )
        })
        .collect();
    messages.push(entry(
        "delegate-call",
        loom_app_client::Message::assistant(vec![ContentBlock::tool_call(
            "d1",
            "delegating",
            serde_json::json!({"goal": "inspect"}),
        )]),
    ));
    messages.push(entry(
        "delegate-result",
        loom_app_client::Message::tool_results(vec![ContentBlock::tool_result(
            "d1",
            Some("delegating".to_string()),
            vec![ContentBlock::text("subagent session: child-1")],
            false,
        )]),
    ));
    let mut state = state_with_subagent_renderers(&snapshot_with(messages));
    let alt_o = KeyStroke::new(KeyCode::Char('o'), KeyModifiers::ALT);
    let effects = press(&mut state, alt_o);
    let load_id = match effects.as_slice() {
        [
            Effect::LoadSubagentHistory {
                session_id,
                load_id,
            },
        ] if session_id == "child-1" => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    let child_messages: Vec<_> = (0..40)
        .map(|index| assistant_message(&format!("child line {index}")))
        .collect();
    let outcome = state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id,
        result: Ok(panel_history("child-1", child_messages)),
    });
    assert!(outcome.is_empty());
    assert_eq!(
        state.side_panel.as_ref().expect("panel").status,
        SidePanelStatus::Ready
    );
    state
}

#[test]
fn mouse_selection_and_wheel_respect_recorded_panel_columns() {
    let mut state = state_with_ready_panel();
    let scene = compose_scene(&mut state, 100, 12);
    let panel_area = scene
        .side_panel
        .as_ref()
        .expect("panel visible at width 100")
        .area;
    let transcript_area = scene.transcript.area;
    assert!(panel_area.x >= transcript_area.right());

    // Clicking or dragging in panel columns cannot anchor or extend a
    // transcript selection.
    assert!(down(&mut state, panel_area.x + 4, panel_area.y + 2).is_empty());
    assert!(state.selection.is_empty());
    assert!(drag(&mut state, panel_area.x + 6, panel_area.y + 3).is_empty());
    assert!(state.selection.is_empty());

    let (column, row) = locate(&scene, "parent line");
    down(&mut state, column, row);
    drag(&mut state, column + 4, row);
    let selected = state.selection.text(&state.transcript);
    assert!(!selected.is_empty());
    drag(&mut state, panel_area.x + 3, row);
    assert_eq!(state.selection.text(&state.transcript), selected);
    up(&mut state, panel_area.x + 3, row);

    // Wheel over panel columns scrolls only the panel.
    let parent_offset = state.transcript.viewport_offset();
    let panel_offset = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .viewport_offset();
    mouse(
        &mut state,
        MouseAction::ScrollUp,
        panel_area.x + 5,
        panel_area.y + 2,
    );
    assert_eq!(state.transcript.viewport_offset(), parent_offset);
    assert!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .viewport_offset()
            < panel_offset
    );

    // Wheel over transcript columns scrolls only the parent transcript.
    compose_scene(&mut state, 100, 12);
    let parent_before = state.transcript.viewport_offset();
    let panel_before = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .viewport_offset();
    mouse(
        &mut state,
        MouseAction::ScrollUp,
        transcript_area.x + 2,
        transcript_area.y + 2,
    );
    assert!(state.transcript.viewport_offset() < parent_before);
    assert_eq!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .viewport_offset(),
        panel_before
    );

    // Wheel outside both transcript rows and columns does nothing.
    let parent_outside = state.transcript.viewport_offset();
    let panel_outside = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .viewport_offset();
    mouse(&mut state, MouseAction::ScrollUp, 101, transcript_area.y);
    mouse(
        &mut state,
        MouseAction::ScrollUp,
        transcript_area.x,
        transcript_area.bottom() + 1,
    );
    assert_eq!(state.transcript.viewport_offset(), parent_outside);
    assert_eq!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .viewport_offset(),
        panel_outside
    );

    // When the viewport is too narrow to render the panel, panel columns
    // belong to the full-width transcript and scroll the parent.
    let scene = compose_scene(&mut state, 60, 12);
    assert!(scene.side_panel.is_none());
    let transcript_area = scene.transcript.area;
    let parent_before = state.transcript.viewport_offset();
    let panel_before = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .viewport_offset();
    mouse(&mut state, MouseAction::ScrollUp, 50, transcript_area.y + 2);
    assert!(state.transcript.viewport_offset() < parent_before);
    assert_eq!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .viewport_offset(),
        panel_before
    );
}
