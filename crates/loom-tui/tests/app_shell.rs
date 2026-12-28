mod app_support;

use app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::AgentEndReason;
use loom_app_client::SessionEvent;
use loom_tui::{
    Action, AppState, CloseTabChoice, Context, Effect, FocusState, KeyStroke, KeymapSettings,
    Modal, TabBarState, TabSummary, TermInput, Theme, compose, default_keymap,
};
use ratatui::layout::Rect;

fn alt(code: KeyCode) -> KeyStroke {
    KeyStroke::new(code, KeyModifiers::ALT)
}

fn pending_state() -> AppState {
    let mut state = state_with(&snapshot_with(vec![entry("u1", user_message("hello"))]));
    state.handle_term(TermInput::FocusGained);
    assert_eq!(state.focus, FocusState::Focused);
    state
}

#[test]
fn default_tab_actions_resolve_in_global_context() {
    let keymap = default_keymap();
    let cases = [
        (ctrl('n'), Action::NewTab),
        (alt(KeyCode::Char('w')), Action::CloseTab),
        (alt(KeyCode::Right), Action::NextTab),
        (alt(KeyCode::Left), Action::PreviousTab),
    ];
    for (stroke, action) in cases {
        assert_eq!(keymap.resolve(&[Context::Global], stroke), Some(action));
    }
    assert_eq!(Action::from_id("new_tab"), Some(Action::NewTab));
    assert_eq!(Action::from_id("close_tab"), Some(Action::CloseTab));
    assert_eq!(Action::from_id("next_tab"), Some(Action::NextTab));
    assert_eq!(Action::from_id("previous_tab"), Some(Action::PreviousTab));
}

#[test]
fn tab_actions_are_rebindable_through_keymap_settings() {
    let settings: KeymapSettings = serde_json::from_value(serde_json::json!({
        "global": {
            "new_tab": "ctrl+b",
            "close_tab": "ctrl+e",
            "next_tab": "alt+n",
            "previous_tab": "alt+p",
        }
    }))
    .expect("settings");
    let keymap = settings.resolve().expect("resolves");
    let mut state = new_state();
    state.set_keymap(keymap.clone());

    assert_eq!(state.shell_tab_action(ctrl('b')), Some(Action::NewTab));
    assert_eq!(state.shell_tab_action(ctrl('e')), Some(Action::CloseTab));
    assert_eq!(
        state.shell_tab_action(alt(KeyCode::Char('n'))),
        Some(Action::NextTab)
    );
    assert_eq!(
        state.shell_tab_action(alt(KeyCode::Char('p'))),
        Some(Action::PreviousTab)
    );
    // Replacing a binding removes the default key for that action.
    assert_eq!(state.shell_tab_action(ctrl('n')), None);
    assert_eq!(
        keymap.resolve(&[Context::Global], alt(KeyCode::Char('w'))),
        None
    );
}

#[test]
fn open_modal_suppresses_shell_tab_actions() {
    let mut state = pending_state();
    state.modals.push(Modal::CloseTabConfirm {
        selected: CloseTabChoice::CancelRunAndClose,
    });
    assert_eq!(state.shell_tab_action(ctrl('n')), None);
    assert_eq!(state.shell_tab_action(alt(KeyCode::Char('w'))), None);
    assert_eq!(state.shell_tab_action(alt(KeyCode::Right)), None);
    assert_eq!(state.shell_tab_action(alt(KeyCode::Left)), None);

    state.modals.pop();
    assert_eq!(state.shell_tab_action(ctrl('n')), Some(Action::NewTab));
    assert_eq!(
        state.shell_tab_action(alt(KeyCode::Char('w'))),
        Some(Action::CloseTab)
    );
}

#[test]
fn higher_precedence_context_binding_shadows_tab_action() {
    let mut state = new_state();
    let mut keymap = default_keymap();
    keymap
        .bind(Context::Composer, ctrl('n'), Action::ToggleTools)
        .expect("bind composer");
    state.set_keymap(keymap);
    assert_eq!(state.shell_tab_action(ctrl('n')), None);
    assert_eq!(
        state.shell_tab_action(alt(KeyCode::Char('w'))),
        Some(Action::CloseTab)
    );
}

#[test]
fn select_mode_suppresses_tab_actions() {
    let mut state = pending_state();
    compose(&mut state, Rect::new(0, 0, 60, 12), &Theme::dark());
    assert!(
        press(&mut state, key(KeyCode::F(2))).is_empty(),
        "select mode entry emits no effects"
    );
    assert!(state.select_mode.is_active());
    assert_eq!(state.shell_tab_action(ctrl('n')), None);
    assert_eq!(state.shell_tab_action(alt(KeyCode::Char('w'))), None);
    assert_eq!(state.shell_tab_action(alt(KeyCode::Right)), None);
    assert_eq!(state.shell_tab_action(alt(KeyCode::Left)), None);
}

#[test]
fn ctrl_w_kills_previous_word_instead_of_closing_tab() {
    let mut state = new_state();
    assert_eq!(state.shell_tab_action(ctrl('w')), None);
    assert_eq!(
        state.shell_tab_action(alt(KeyCode::Char('w'))),
        Some(Action::CloseTab)
    );

    type_text(&mut state, "hello world");
    assert!(press(&mut state, ctrl('w')).is_empty());
    assert_eq!(state.composer.expanded_text(), "hello ");
    assert_eq!(state.composer.kill_buffer(), "world");

    state.vim.set_enabled(true);
    state.composer.set_text("foo bar");
    press(&mut state, key(KeyCode::Char('i')));
    assert!(press(&mut state, ctrl('w')).is_empty());
    assert_eq!(state.composer.expanded_text(), "foo ");
}

#[test]
fn close_tab_confirm_modal_emits_both_choices() {
    let mut state = new_state();
    state.modals.push(Modal::CloseTabConfirm {
        selected: CloseTabChoice::CancelRunAndClose,
    });
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::CloseTab {
            choice: CloseTabChoice::CancelRunAndClose,
        }]
    );
    assert!(state.modals.is_empty());

    let mut state = new_state();
    state.modals.push(Modal::CloseTabConfirm {
        selected: CloseTabChoice::CancelRunAndClose,
    });
    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::CloseTab {
            choice: CloseTabChoice::LeaveRunning,
        }]
    );
    assert!(state.modals.is_empty());

    let mut state = new_state();
    state.modals.push(Modal::CloseTabConfirm {
        selected: CloseTabChoice::CancelRunAndClose,
    });
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn background_tab_notifies_pending_interaction_even_when_terminal_focused() {
    let mut state = pending_state();
    state.set_background(true);
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval("bg-1"),
        },
    ));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].body.contains("approval needed for bash"));

    // The same event on the focused active tab stays silent.
    let mut active = pending_state();
    active.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending {
            interaction: approval("fg-1"),
        },
    ));
    assert!(active.take_notifications().is_empty());
}

#[test]
fn background_tab_notifies_agent_end_even_when_terminal_focused() {
    let mut state = pending_state();
    state.set_background(true);
    state.handle_session_event(&event(
        11,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ));
    assert_eq!(state.take_notifications().len(), 1);

    let mut active = pending_state();
    active.handle_session_event(&event(
        12,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ));
    assert!(active.take_notifications().is_empty());

    // Returning to the foreground restores focused-tab suppression.
    state.set_background(false);
    state.handle_session_event(&event(
        13,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ));
    assert!(state.take_notifications().is_empty());
}

#[test]
fn background_flag_cleared_on_activation_is_reversible() {
    let mut state = pending_state();
    state.set_background(true);
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval("bg-2"),
        },
    ));
    assert_eq!(state.take_notifications().len(), 1);
    state.set_background(false);
    state.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending {
            interaction: user_input("fg-2", "which file?"),
        },
    ));
    assert!(state.take_notifications().is_empty());
    assert_eq!(
        state.tab_bar(),
        None,
        "tab bar is only attached by the shell when multiple tabs exist"
    );
    let bar = TabBarState::new(vec![TabSummary {
        id: "tab-1".to_string(),
        label: "demo".to_string(),
        connection_label: "local".to_string(),
        active: true,
        unread: true,
        disconnected: false,
        running: false,
        approval_needed: false,
        errored: false,
        reconnecting: false,
    }]);
    state.set_tab_bar(Some(bar.clone()));
    assert_eq!(state.tab_bar(), Some(&bar));
}

#[test]
fn tick_advances_smooth_reveal_only_for_active_tab() {
    use loom_protocol::MessageDelta;
    use loom_tui::transcript::StreamingRevealMode;

    let mut state = pending_state();
    let initial_cells = state.transcript.cells().len();
    state
        .transcript
        .set_reveal_mode(StreamingRevealMode::Smooth);
    state.set_background(true);
    state.handle_session_event(&event(
        11,
        SessionEvent::MessageDelta {
            message_id: "m1".to_string(),
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "hello world stream".to_string(),
            },
        },
    ));
    assert!(state.transcript.has_pending_reveal());
    let _ = state.handle_tick();
    assert_eq!(
        state.transcript.cells().len(),
        initial_cells,
        "background tab tick must not advance smooth reveal"
    );

    state.set_background(false);
    let _ = state.handle_tick();
    assert!(
        state.transcript.cells().len() > initial_cells,
        "active tab tick must advance smooth reveal"
    );
}
