#![allow(clippy::result_large_err)]

use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    InteractionResolution, SessionEvent, SessionHistoryResult, SessionLoadResult, SnapshotMessage,
};
use loom_tui::app::modal_for_interaction;
use loom_tui::{Effect, KeyStroke, OpenedSession, RpcOutcome, TerminalMode};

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

fn history_outcome(
    session_id: &str,
    before_entry_id: Option<&str>,
    result: Result<SessionHistoryResult, loom_app_client::ClientError>,
) -> RpcOutcome {
    RpcOutcome::History {
        session_id: session_id.to_string(),
        before_entry_id: before_entry_id.map(str::to_string),
        result,
    }
}

fn open_search(state: &mut loom_tui::AppState) {
    let effects = press(state, ctrl('f'));
    assert!(effects.is_empty());
    assert!(state.search.is_active());
}

fn shift_enter() -> KeyStroke {
    KeyStroke::new(KeyCode::Enter, KeyModifiers::SHIFT)
}

#[test]
fn ctrl_f_opens_search_captures_keys_and_esc_restores_composer() {
    let mut state = history_state(
        vec![
            entry("u1", user_message("needle one")),
            entry("a1", assistant_message("needle two")),
        ],
        None,
    );
    state.composer.set_text("draft");
    press(&mut state, ctrl('f'));
    assert!(state.search.is_active());
    assert_eq!(state.search.query(), "");
    assert_eq!(state.composer.expanded_text(), "draft");

    type_text(&mut state, "needle");
    assert_eq!(state.search.query(), "needle");
    assert_eq!(state.composer.expanded_text(), "draft");
    assert_eq!(state.search.match_count(), 2);
    assert_eq!(state.search.selected_position(), Some((1, 2)));

    // Enter selects the next match, wraps, and never submits or edits the composer.
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.search.selected_position(), Some((2, 2)));
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.search.selected_position(), Some((1, 2)));
    assert!(press(&mut state, shift_enter()).is_empty());
    assert_eq!(state.search.selected_position(), Some((2, 2)));
    assert!(press(&mut state, key(KeyCode::BackTab)).is_empty());
    assert_eq!(state.search.selected_position(), Some((1, 2)));
    assert_eq!(state.composer.expanded_text(), "draft");

    assert!(press(&mut state, key(KeyCode::Backspace)).is_empty());
    assert_eq!(state.search.query(), "needl");
    assert_eq!(state.composer.expanded_text(), "draft");

    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(!state.search.is_active());
    assert_eq!(state.search.query(), "");
    assert_eq!(state.composer.expanded_text(), "draft");

    type_text(&mut state, "x");
    assert_eq!(state.composer.expanded_text(), "draftx");
}

#[test]
fn paste_goes_to_search_query_while_active() {
    let mut state = history_state(vec![entry("u1", user_message("hello needle value"))], None);
    open_search(&mut state);
    paste(&mut state, "needle\nvalue");
    assert_eq!(state.search.query(), "needle value");
    assert_eq!(state.composer.expanded_text(), "");
    assert_eq!(state.search.match_count(), 1);
}

#[test]
fn inline_mode_search_opens_temporary_transcript_pager_with_search() {
    let mut state = new_state();
    state.terminal_mode = TerminalMode::Inline;
    let effects = press(&mut state, ctrl('f'));
    assert_eq!(effects, vec![Effect::SetTranscriptPager(true)]);
    assert!(state.transcript_pager_active);
    assert!(state.search.is_active());

    let close_effects = press(&mut state, key(KeyCode::Esc));
    assert!(close_effects.is_empty());
    assert!(!state.search.is_active());
    assert!(state.transcript_pager_active);

    let exit_effects = press(&mut state, key(KeyCode::Char('q')));
    assert_eq!(exit_effects, vec![Effect::SetTranscriptPager(false)]);
    assert!(!state.transcript_pager_active);
}

#[test]
fn find_in_transcript_is_rebindable_and_unbindable() {
    let mut state = history_state(vec![entry("u1", user_message("needle"))], None);
    let custom = key(KeyCode::F(3));
    state
        .keymap
        .bind(
            loom_tui::Context::Global,
            custom,
            loom_tui::Action::FindInTranscript,
        )
        .expect("bind");
    press(&mut state, custom);
    assert!(state.search.is_active());
    press(&mut state, key(KeyCode::Esc));

    state.keymap.unbind(loom_tui::Context::Global, ctrl('f'));
    press(&mut state, ctrl('f'));
    assert!(!state.search.is_active());
}

#[test]
fn modal_takes_precedence_over_active_search_capture() {
    let mut state = history_state(vec![entry("u1", user_message("needle"))], None);
    open_search(&mut state);
    type_text(&mut state, "needle");
    state.modals.push(modal_for_interaction(&approval("int-1")));

    press(&mut state, ch('z'));
    assert_eq!(state.search.query(), "needle");
    assert_eq!(state.modals.len(), 1);
    assert_eq!(state.composer.expanded_text(), "");

    // Esc closes the modal (denial), not search.
    let effects = press(&mut state, key(KeyCode::Esc));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveInteraction {
            resolution: InteractionResolution::Denied { .. },
            ..
        }]
    ));
    assert!(state.modals.is_empty());
    assert!(state.search.is_active());
    assert_eq!(state.search.query(), "needle");

    press(&mut state, key(KeyCode::Esc));
    assert!(!state.search.is_active());
}

#[test]
fn search_requests_history_when_no_loaded_match_and_continues_until_found() {
    let mut state = history_state(vec![entry("e2", user_message("latest"))], Some("e1"));
    open_search(&mut state);

    // First query character finds no loaded match and starts one history load.
    let effects = press(&mut state, ch('n'));
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e1".to_string())
        }]
    );
    assert!(state.is_history_loading());
    assert!(!state.history_complete());

    // More typed characters while loading must not issue duplicate loads.
    for character in "eedle".chars() {
        let effects = press(&mut state, ch(character));
        assert!(effects.is_empty());
    }
    assert_eq!(state.search.query(), "needle");
    assert_eq!(state.search.match_count(), 0);
    assert_eq!(state.history_cursor.as_deref(), Some("e1"));
    assert!(state.is_history_loading());

    // Enter while still loading does not duplicate the in-flight request.
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(state.is_history_loading());

    // A page without matches but with an older cursor auto-continues loading.
    let effects = state.apply_rpc(history_outcome(
        SESSION,
        Some("e1"),
        Ok(history_page(
            vec![entry("e0", user_message("unrelated"))],
            Some("e0"),
        )),
    ));
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e0".to_string())
        }]
    );
    assert!(state.is_history_loading());
    assert_eq!(state.history_cursor.as_deref(), Some("e0"));

    // The final page contains matches and completes history.
    let effects = state.apply_rpc(history_outcome(
        SESSION,
        Some("e0"),
        Ok(history_page(
            vec![
                entry("e-1", user_message("old needle one")),
                entry("e-2", assistant_message("old needle two")),
            ],
            None,
        )),
    ));
    assert!(effects.is_empty());
    assert!(!state.is_history_loading());
    assert!(state.history_complete());
    assert_eq!(state.history_cursor, None);
    assert_eq!(state.search.match_count(), 2);
    assert_eq!(state.search.selected_position(), Some((1, 2)));
    let first_cell_id = state.transcript.cells()[0].id();
    assert_eq!(
        state.search.selected_match().map(|matched| matched.cell_id),
        Some(first_cell_id)
    );
    let rendered = render(&mut state);
    assert!(rendered.contains("old needle one"));
    assert!(rendered.contains("latest"));
    assert!(rendered.find("old needle one") < rendered.find("latest"));
}

#[test]
fn previous_at_first_match_loads_older_matches_until_found() {
    let mut state = history_state(vec![entry("e2", user_message("needle loaded"))], Some("e1"));
    open_search(&mut state);
    type_text(&mut state, "needle");
    assert_eq!(state.search.selected_position(), Some((1, 1)));
    assert!(!state.is_history_loading());

    // Previous from the first match asks for older history instead of wrapping.
    let effects = press(&mut state, shift_enter());
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e1".to_string())
        }]
    );
    assert!(state.is_history_loading());

    // A page with no matches keeps looking further back.
    let effects = state.apply_rpc(history_outcome(
        SESSION,
        Some("e1"),
        Ok(history_page(
            vec![entry("e0", user_message("unrelated"))],
            Some("e0"),
        )),
    ));
    assert_eq!(
        effects,
        vec![Effect::LoadHistory {
            before_entry_id: Some("e0".to_string())
        }]
    );
    assert!(state.is_history_loading());

    let effects = state.apply_rpc(history_outcome(
        SESSION,
        Some("e0"),
        Ok(history_page(
            vec![
                entry("e-1", user_message("needle old one")),
                entry("e-2", user_message("needle old two")),
            ],
            None,
        )),
    ));
    assert!(effects.is_empty());
    assert!(!state.is_history_loading());
    assert_eq!(state.search.match_count(), 3);
    // The nearest older match (the last match of the prepended page) is selected.
    assert_eq!(state.search.selected_position(), Some((2, 3)));
    let older_cell = state.transcript.cells()[1].id();
    assert_eq!(
        state.search.selected_match().map(|matched| matched.cell_id),
        Some(older_cell)
    );
}

#[test]
fn stale_or_mismatched_history_results_are_ignored() {
    let mut state = history_state(vec![entry("e2", user_message("latest"))], Some("e1"));
    open_search(&mut state);
    let effects = press(&mut state, ch('n'));
    assert!(matches!(effects.as_slice(), [Effect::LoadHistory { .. }]));
    assert!(state.is_history_loading());

    let stale_page = || {
        Ok(history_page(
            vec![entry("stale", user_message("stale needle"))],
            None,
        ))
    };

    // Wrong session id: ignored while the current request stays in flight.
    state.apply_rpc(history_outcome("other-session", Some("e1"), stale_page()));
    assert!(state.is_history_loading());
    assert_eq!(state.history_cursor.as_deref(), Some("e1"));
    assert_eq!(state.search.match_count(), 0);
    assert!(!render(&mut state).contains("stale needle"));

    // Wrong before_entry_id: ignored.
    state.apply_rpc(history_outcome(SESSION, Some("older"), stale_page()));
    assert!(state.is_history_loading());
    assert_eq!(state.history_cursor.as_deref(), Some("e1"));
    assert_eq!(state.search.match_count(), 0);

    // Mismatched page session id: clears loading but does not apply content.
    let mut mismatched = history_page(vec![entry("stale", user_message("stale needle"))], None);
    mismatched.session_id = "other-session".to_string();
    state.apply_rpc(history_outcome(SESSION, Some("e1"), Ok(mismatched)));
    assert!(!state.is_history_loading());
    assert_eq!(state.history_cursor.as_deref(), Some("e1"));
    assert_eq!(state.search.match_count(), 0);
    assert!(!render(&mut state).contains("stale needle"));

    // A cursor that does not advance is treated as history completion.
    let mut state = history_state(vec![entry("e2", user_message("latest"))], Some("e1"));
    open_search(&mut state);
    press(&mut state, ch('n'));
    let effects = state.apply_rpc(history_outcome(
        SESSION,
        Some("e1"),
        Ok(history_page(vec![], Some("e1"))),
    ));
    assert!(effects.is_empty());
    assert_eq!(state.history_cursor, None);
    assert!(state.history_complete());
}

#[test]
fn search_clears_on_session_switch_and_reload_and_ignores_old_outcomes() {
    let mut state = history_state(vec![entry("e2", user_message("needle latest"))], Some("e1"));
    open_search(&mut state);
    type_text(&mut state, "needle");
    assert_eq!(state.search.match_count(), 1);

    let mut new_snapshot = snapshot_with(vec![entry("n1", user_message("fresh session"))]);
    new_snapshot.session_id = "session-2".to_string();
    new_snapshot.history_cursor = Some("new-cursor".to_string());
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "session-2".to_string(),
        snapshot: Box::new(new_snapshot),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert!(!state.search.is_active());
    assert_eq!(state.search.query(), "");
    assert_eq!(state.search.match_count(), 0);
    assert!(!state.history_loading);
    assert_eq!(state.history_cursor.as_deref(), Some("new-cursor"));

    // Stale history response from the previous session is ignored.
    let effects = state.apply_rpc(history_outcome(
        SESSION,
        Some("e1"),
        Ok(history_page(
            vec![entry("old", user_message("old needle"))],
            None,
        )),
    ));
    assert!(effects.is_empty());
    assert_eq!(state.history_cursor.as_deref(), Some("new-cursor"));
    assert!(!render(&mut state).contains("old needle"));

    // Reload resets search state and adopts the reloaded history cursor.
    state.transcript.push_error("marker");
    open_search(&mut state);
    type_text(&mut state, "fresh");
    assert_eq!(state.search.match_count(), 1);
    let mut reloaded = snapshot_with(vec![entry("r1", user_message("reloaded needle"))]);
    reloaded.session_id = "session-2".to_string();
    reloaded.history_cursor = Some("reload-cursor".to_string());
    let effects = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: reloaded.session_id.clone(),
        result: Ok(SessionLoadResult { snapshot: reloaded }),
    });
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);
    assert!(!state.search.is_active());
    assert_eq!(state.search.query(), "");
    assert_eq!(state.search.match_count(), 0);
    assert!(!state.history_loading);
    assert_eq!(state.history_cursor.as_deref(), Some("reload-cursor"));
}

#[test]
fn history_error_clears_loading_and_reports_error() {
    let mut state = history_state(vec![entry("e2", user_message("latest"))], Some("e1"));
    open_search(&mut state);
    let effects = press(&mut state, ch('n'));
    assert!(matches!(effects.as_slice(), [Effect::LoadHistory { .. }]));
    let effects = state.apply_rpc(history_outcome(SESSION, Some("e1"), Err(transport_error())));
    assert!(effects.is_empty());
    assert!(!state.is_history_loading());
    assert_eq!(state.history_cursor.as_deref(), Some("e1"));
    assert!(render(&mut state).contains("load history"));
}

#[test]
fn live_transcript_events_refresh_active_search_matches() {
    let mut state = history_state(vec![entry("u1", user_message("needle one"))], None);
    open_search(&mut state);
    type_text(&mut state, "needle");
    assert_eq!(state.search.match_count(), 1);
    assert_eq!(state.search.selected_position(), Some((1, 1)));

    let mut assistant = assistant_message("streamed needle");
    assistant.role = loom_app_client::Role::Assistant;
    let effects = state.handle_session_event(&event(
        11,
        SessionEvent::MessageEnd {
            message_id: "a1".to_string(),
            message: assistant,
            context: None,
        },
    ));
    assert!(effects.is_empty());
    assert_eq!(state.search.match_count(), 2);
    // Existing selection is preserved when a later match appears.
    assert_eq!(state.search.selected_position(), Some((1, 2)));
}
