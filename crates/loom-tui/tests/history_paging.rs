#![allow(clippy::result_large_err)]

mod app_support;

use app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{SessionHistoryResult, SnapshotMessage};
use loom_tui::input::{MouseAction, MouseInput};
use loom_tui::{Effect, KeyStroke, RpcOutcome, TermInput, TerminalMode};

fn history_state(messages: Vec<SnapshotMessage>, cursor: Option<&str>) -> loom_tui::AppState {
    let mut snap = snapshot_with(messages);
    snap.history_cursor = cursor.map(str::to_string);
    state_with(&snap)
}

fn history_page(messages: Vec<SnapshotMessage>, next_cursor: Option<&str>) -> SessionHistoryResult {
    SessionHistoryResult {
        session_id: SESSION.to_string(),
        leaf: None,
        messages,
        next_cursor: next_cursor.map(str::to_string),
        child_event_cursor: None,
    }
}

fn many_messages(count: usize) -> Vec<SnapshotMessage> {
    (0..count)
        .map(|i| entry(&format!("m{i}"), user_message(&format!("message row {i}"))))
        .collect()
}

#[test]
fn fullscreen_scroll_up_and_top_request_history_once_while_loading() {
    let mut state = history_state(many_messages(40), Some("cursor-1"));
    let _ = loom_tui::compose(
        &mut state,
        ratatui::layout::Rect::new(0, 0, 80, 12),
        &loom_tui::Theme::dark(),
    );

    // First PageUp scrolls away from the tail without reaching the top yet.
    let first = press(&mut state, key(KeyCode::PageUp));
    assert!(first.is_empty(), "mid-transcript scroll must not load");
    assert!(state.transcript.viewport_offset() > 0);
    assert!(!state.is_history_loading());

    // Pressing Home jumps to offset 0 and requests older history.
    let top_effects = press(&mut state, key(KeyCode::Home));
    assert_eq!(
        top_effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("cursor-1".to_string()),
        }]
    );
    assert!(state.is_history_loading());

    // Additional PageUp/Home presses while in flight must not duplicate requests.
    assert!(press(&mut state, key(KeyCode::PageUp)).is_empty());
    assert!(press(&mut state, key(KeyCode::Home)).is_empty());

    // Completing the page prepends older messages and clears loading state.
    let older = history_page(
        vec![entry("old-1", user_message("older history entry"))],
        Some("cursor-0"),
    );
    let _ = state.apply_rpc(RpcOutcome::History {
        session_id: SESSION.to_string(),
        before_entry_id: Some("cursor-1".to_string()),
        result: Ok(older),
    });
    assert!(!state.is_history_loading());
    assert_eq!(state.history_cursor.as_deref(), Some("cursor-0"));
    assert!(
        state
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell.kind(), loom_tui::CellKind::User { text, .. } if text == "older history entry"))
    );

    // After reaching the top again, the next cursor can be requested.
    let _ = loom_tui::compose(
        &mut state,
        ratatui::layout::Rect::new(0, 0, 80, 12),
        &loom_tui::Theme::dark(),
    );
    let next_effects = press(&mut state, key(KeyCode::Home));
    assert_eq!(
        next_effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("cursor-0".to_string()),
        }]
    );
}

#[test]
fn fullscreen_mouse_wheel_up_at_top_requests_history() {
    let mut state = history_state(vec![entry("e2", user_message("only row"))], Some("e1"));
    state.set_viewport(80, 20);
    let scene = loom_tui::compose(
        &mut state,
        ratatui::layout::Rect::new(0, 0, 80, 20),
        &loom_tui::Theme::dark(),
    );
    let transcript_area = (scene.transcript.area.x, scene.transcript.area.y);

    let effects = state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::ScrollUp,
        column: transcript_area.0,
        row: transcript_area.1,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e1".to_string()),
        }]
    );
    assert!(state.is_history_loading());

    // Repeated wheel-up while loading must not duplicate.
    let dup = state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::ScrollUp,
        column: transcript_area.0,
        row: transcript_area.1,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(dup.is_empty());
}

#[test]
fn inline_mode_shows_history_hint_loads_on_page_up_and_bumps_generation() {
    let mut state = history_state(vec![entry("e2", user_message("recent inline"))], Some("e1"));
    state.terminal_mode = TerminalMode::Inline;
    let initial_gen = state.transcript.generation();

    let scene = loom_tui::compose(
        &mut state,
        ratatui::layout::Rect::new(0, 0, 100, 20),
        &loom_tui::Theme::dark(),
    );
    let footer = scene
        .footer
        .expect("footer")
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(
        footer.contains("older history"),
        "inline footer should advertise older history shortcut:\n{footer}"
    );

    let effects = press(&mut state, key(KeyCode::PageUp));
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e1".to_string()),
        }]
    );
    assert!(state.is_history_loading());
    assert!(
        state.transcript.is_following(),
        "inline idle history load must not leave follow mode disabled"
    );

    let _ = state.apply_rpc(RpcOutcome::History {
        session_id: SESSION.to_string(),
        before_entry_id: Some("e1".to_string()),
        result: Ok(history_page(
            vec![entry("e0", user_message("oldest inline"))],
            None,
        )),
    });
    assert!(!state.is_history_loading());
    assert_eq!(state.history_cursor, None);
    assert_ne!(
        state.transcript.generation(),
        initial_gen,
        "prepending messages must bump transcript generation so InlineRenderer re-emits"
    );
}

#[test]
fn inline_mode_home_requests_history_without_disabling_follow() {
    let mut state = history_state(vec![entry("e2", user_message("recent"))], Some("e1"));
    state.terminal_mode = TerminalMode::Inline;
    let _ = render(&mut state);

    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Home, KeyModifiers::NONE),
    );
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e1".to_string()),
        }]
    );
    assert!(state.transcript.is_following());
}
