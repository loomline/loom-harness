use super::*;
use crate::app::state::{QUIT_ARM_HINT, QUIT_ARM_TIMEOUT};
use crate::selection::SelectionPoint;
use crate::term::TerminalMode;
use crate::theme::Theme;
use loom_app_client::{Message, SessionInfo, SessionStatus, Snapshot, SnapshotMessage};
use std::time::Duration;

fn test_state(messages: Vec<SnapshotMessage>) -> AppState {
    let mut state = AppState::from_snapshot(&Snapshot {
        session_id: "s1".to_string(),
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
        messages,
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
    });
    state.terminal_mode = TerminalMode::Fullscreen;
    state
}

#[test]
fn ctrl_c_tier_order_copies_selection_clears_draft_cancels_then_arms_quit() {
    let mut state = test_state(vec![SnapshotMessage {
        entry_id: None,
        message: Message::user("hello world"),
    }]);
    let theme = Theme::dark();
    let _ = state.transcript.render_rows(80, 24, &theme, state.options);
    let cell_id = state.transcript.cells()[0].id();
    state.selection.set_range(
        SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 5,
        },
    );
    state.composer.set_text("draft");
    state.running = true;

    let t0 = Instant::now();
    // Tier 1: copy & clear selection without touching draft or running turn.
    let tier1 = state.handle_ctrl_c_at(t0);
    assert!(matches!(tier1.as_slice(), [Effect::CopySelection(text)] if !text.is_empty()));
    assert!(state.selection.is_empty());
    assert_eq!(state.status_hint.as_deref(), Some("copied selection"));
    assert_eq!(state.composer.expanded_text(), "draft");
    assert!(state.running);

    // Tier 2: clear composer draft before cancelling active turn.
    let tier2 = state.handle_ctrl_c_at(t0);
    assert!(tier2.is_empty());
    assert!(state.composer.is_empty());
    assert!(state.running);
    assert!(!state.quit_armed);

    // Tier 3: cancel active running turn before arming quit.
    let tier3 = state.handle_ctrl_c_at(t0);
    assert_eq!(tier3, vec![Effect::Cancel]);
    assert_eq!(state.status_hint.as_deref(), Some("cancelling turn..."));
    assert!(!state.quit_armed);
    assert!(!state.quit);

    // Tier 4: arm quit, expire after QUIT_ARM_TIMEOUT -> re-arm, then confirm inside window.
    state.running = false;
    assert!(state.handle_ctrl_c_at(t0).is_empty());
    assert!(state.quit_armed);
    assert_eq!(state.quit_armed_at, Some(t0));
    assert_eq!(state.status_hint.as_deref(), Some(QUIT_ARM_HINT));

    let expired = t0 + QUIT_ARM_TIMEOUT;
    assert!(state.handle_ctrl_c_at(expired).is_empty());
    assert!(state.quit_armed);
    assert_eq!(state.quit_armed_at, Some(expired));
    assert!(!state.quit);

    let within = expired + QUIT_ARM_TIMEOUT - Duration::from_millis(1);
    assert_eq!(state.handle_ctrl_c_at(within), vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn ctrl_c_in_select_mode_copies_non_empty_selection_and_exits() {
    let mut state = test_state(vec![SnapshotMessage {
        entry_id: None,
        message: Message::user("select me"),
    }]);
    let theme = Theme::dark();
    let _ = state.transcript.render_rows(80, 24, &theme, state.options);
    let cell_id = state.transcript.cells()[0].id();
    let anchor = SelectionPoint {
        cell_id,
        line_index: 0,
        char_offset: 0,
    };
    let head = SelectionPoint {
        cell_id,
        line_index: 0,
        char_offset: 6,
    };
    state.select_mode.enter(Some(head));
    state.selection.set_range(anchor, head);

    let effects = state.handle_key(KeyStroke::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(effects.as_slice(), [Effect::CopySelection(text)] if !text.is_empty()));
    assert!(!state.select_mode.is_active());
    assert!(state.selection.is_empty());
    assert_eq!(state.status_hint.as_deref(), Some("copied selection"));
}
