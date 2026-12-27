mod app_support;

use app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{ContentBlock, Message};
use loom_app_client::{SessionHistoryResult, SnapshotMessage};
use loom_tui::{AppState, Effect, RpcOutcome, Scene, TermInput, Theme, compose, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::text::Line;
use serde_json::json;

fn alt_o() -> loom_tui::KeyStroke {
    loom_tui::KeyStroke::new(KeyCode::Char('o'), KeyModifiers::ALT)
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn history_result(session_id: &str, messages: Vec<Message>) -> SessionHistoryResult {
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

fn delegate_state() -> AppState {
    let snap = snapshot_with(vec![
        entry("u1", user_message("parent prompt marker")),
        entry(
            "a1",
            Message::assistant(vec![ContentBlock::tool_call(
                "d1",
                "delegating",
                json!({"goal": "inspect"}),
            )]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "d1",
                Some("delegating".to_string()),
                vec![ContentBlock::text(
                    "subagent session: child-panel\nstatus ok",
                )],
                false,
            )]),
        ),
    ]);
    state_with_subagent_renderers(&snap)
}

fn open_ready(state: &mut AppState, child_messages: Vec<Message>) {
    let effects = press(state, alt_o());
    let load_id = match effects.as_slice() {
        [
            Effect::LoadSubagentHistory {
                session_id,
                load_id,
            },
        ] if session_id == "child-panel" => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    let effects = state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-panel".to_string(),
        load_id,
        result: Ok(history_result("child-panel", child_messages)),
    });
    assert!(effects.is_empty());
}

fn compose_scene(state: &mut AppState, width: u16, height: u16) -> Scene {
    compose(state, Rect::new(0, 0, width, height), &Theme::dark())
}

fn frame_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            line.trim_end_matches(' ').to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn panel_lines(scene: &Scene) -> String {
    let panel = scene.side_panel.as_ref().expect("side panel scene");
    panel
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn wide_frame_splits_transcript_and_renders_child_panel_header_and_rows() {
    let mut state = delegate_state();
    open_ready(
        &mut state,
        vec![
            user_message("child question marker"),
            assistant_message("child output marker"),
        ],
    );
    let scene = compose_scene(&mut state, 100, 24);
    let transcript_lines = scene
        .transcript
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        transcript_lines.contains("parent prompt marker"),
        "{transcript_lines}"
    );
    assert!(!transcript_lines.contains("child output marker"));

    let panel = scene.side_panel.as_ref().expect("side panel scene");
    assert_eq!(
        panel.area,
        Rect::new(60, panel.area.y, 40, panel.area.height)
    );
    assert_eq!(
        panel.separator.area,
        Rect::new(60, panel.area.y, 1, panel.area.height)
    );
    assert_eq!(panel.separator.lines.len(), panel.area.height as usize);
    assert_eq!(panel.separator.lines[0].spans[0].content.as_ref(), "│");
    assert_eq!(panel.header.area.x, 61);
    assert_eq!(panel.header.area.width, 39);
    assert_eq!(panel.body.x, 61);
    assert_eq!(panel.body.width, 39);
    assert_eq!(scene.transcript.area.x, 0);
    assert_eq!(scene.transcript.area.width, 60);
    assert_eq!(
        scene.transcript.area.x + scene.transcript.area.width,
        panel.area.x
    );

    let header = line_text(&panel.header.lines[0]);
    assert!(header.contains("session child-panel"), "{header}");
    assert!(header.contains("esc close"), "{header}");
    let body = panel_lines(&scene);
    assert!(body.contains("child question marker"), "{body}");
    assert!(body.contains("child output marker"), "{body}");

    let rendered = frame_text(&mut state, 100, 24);
    assert!(rendered.contains("parent prompt marker"), "{rendered}");
    assert!(rendered.contains("session child-panel"), "{rendered}");
    assert!(rendered.contains("esc close"), "{rendered}");
    assert!(rendered.contains("child output marker"), "{rendered}");
    assert!(rendered.contains('│'), "{rendered}");
}

#[test]
fn side_panel_width_is_clamped_and_hidden_below_minimum_viewport_width() {
    let mut state = delegate_state();
    open_ready(&mut state, vec![assistant_message("child output marker")]);

    let at_80 = compose_scene(&mut state, 80, 20);
    let panel = at_80.side_panel.expect("panel at 80 columns");
    assert_eq!(panel.area.width, 32);
    assert_eq!(at_80.transcript.area.width, 48);

    let at_200 = compose_scene(&mut state, 200, 20);
    let panel = at_200.side_panel.expect("panel at 200 columns");
    assert_eq!(panel.area.width, 60);
    assert_eq!(at_200.transcript.area.width, 140);

    let narrow = compose_scene(&mut state, 79, 20);
    assert!(narrow.side_panel.is_none());
    assert_eq!(narrow.transcript.area.width, 79);
    assert!(state.side_panel.is_some());
    let rendered = frame_text(&mut state, 79, 20);
    assert!(!rendered.contains("session child-panel"), "{rendered}");
    assert!(!rendered.contains("child output marker"), "{rendered}");
    assert!(rendered.contains("parent prompt marker"), "{rendered}");

    let narrow60 = compose_scene(&mut state, 60, 20);
    assert!(narrow60.side_panel.is_none());
    assert_eq!(narrow60.transcript.area.width, 60);
}

#[test]
fn loading_and_error_panel_states_render_placeholders_beside_header() {
    let mut state = delegate_state();
    let effects = press(&mut state, alt_o());
    let load_id = match effects.as_slice() {
        [Effect::LoadSubagentHistory { load_id, .. }] => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    let loading = compose_scene(&mut state, 100, 20);
    let panel = loading.side_panel.as_ref().expect("panel scene");
    assert!(line_text(&panel.header.lines[0]).contains("session child-panel"));
    assert!(panel_lines(&loading).contains("loading..."));

    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-panel".to_string(),
        load_id,
        result: Err(rpc_error()),
    });
    let failed = compose_scene(&mut state, 100, 20);
    let text = panel_lines(&failed);
    assert!(text.contains("error:"), "{text}");
    assert!(text.contains("boom"), "{text}");
    let rendered = frame_text(&mut state, 100, 20);
    assert!(rendered.contains("error: rpc error"), "{rendered}");
    assert!(rendered.contains("boom"), "{rendered}");
}

#[test]
fn notification_cell_renders_header_and_body_not_a_user_bubble_in_frame() {
    let notification =
        "[subagent notification: completed]\nchild: child-view\ndefinition: explore\nfinished body";
    let state_snapshot = snapshot_with(vec![
        entry("u1", user_message("normal prompt")),
        entry("n1", Message::user(notification)),
    ]);
    let mut state = state_with(&state_snapshot);
    let scene = compose_scene(&mut state, 100, 24);
    let lines: Vec<String> = scene
        .transcript
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect();
    let text = lines.join("\n");
    assert!(text.contains("› normal prompt"), "{text}");
    assert!(
        text.contains("── subagent notification: completed ──"),
        "{text}"
    );
    assert!(text.contains("child: child-view"), "{text}");
    assert!(text.contains("definition: explore"), "{text}");
    assert!(text.contains("finished body"), "{text}");
    let header_row = lines
        .iter()
        .position(|line| line.contains("── subagent notification:"))
        .expect("notification header row");
    for line in &lines[header_row..] {
        if line.contains("finished body") || line.contains("child:") {
            assert!(!line.trim_start().starts_with('›'), "{line}");
            assert!(!line.trim_start().starts_with('>'), "{line}");
        }
    }
    assert!(!lines[header_row].contains('›'));
    assert!(!lines[header_row].contains('>'));

    let rendered = frame_text(&mut state, 100, 24);
    assert!(
        rendered.contains("── subagent notification: completed ──"),
        "{rendered}"
    );
    assert!(rendered.contains("child: child-view"), "{rendered}");
    assert!(rendered.contains("finished body"), "{rendered}");
    assert!(rendered.contains("› normal prompt"), "{rendered}");
    assert!(
        !rendered
            .lines()
            .any(|line| line.trim_start().starts_with("› [subagent notification")),
        "{rendered}"
    );
}

#[test]
fn side_panel_renders_bounded_rows_at_its_own_scroll_position() {
    let mut state = delegate_state();
    state.handle_term(TermInput::Resize {
        width: 100,
        height: 12,
    });
    let child_messages: Vec<Message> = (0..40)
        .map(|index| assistant_message(&format!("child row {index}")))
        .collect();
    open_ready(&mut state, child_messages);
    let initial = compose_scene(&mut state, 100, 12);
    let panel = initial.side_panel.as_ref().expect("panel scene");
    assert!(panel.rows.len() <= panel.body.height as usize);
    let initial_text = panel_lines(&initial);
    assert!(initial_text.contains("child row 39"), "{initial_text}");

    press(&mut state, key(KeyCode::PageUp));
    let scrolled = compose_scene(&mut state, 100, 12);
    let panel = scrolled.side_panel.as_ref().expect("panel scene");
    assert!(panel.rows.len() <= panel.body.height as usize);
    let scrolled_text = panel_lines(&scrolled);
    assert_ne!(scrolled_text, initial_text);
    assert!(!scrolled_text.contains("child row 39"), "{scrolled_text}");

    press(&mut state, key(KeyCode::Home));
    let top = compose_scene(&mut state, 100, 12);
    let panel = top.side_panel.as_ref().expect("panel scene");
    assert!(panel.rows.len() <= panel.body.height as usize);
    let top_text = panel_lines(&top);
    assert!(top_text.contains("child row 0"), "{top_text}");
    assert!(!top_text.contains("child row 39"), "{top_text}");
    // Parent transcript stays at its tail while the panel scrolls.
    assert!(state.transcript.is_following());
}
