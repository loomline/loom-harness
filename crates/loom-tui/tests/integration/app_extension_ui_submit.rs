use std::collections::BTreeMap;

use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    ClientEvent, ExtensionUiAction, ExtensionUiCloseParams, ExtensionUiResolveResult,
    ExtensionUiShowParams, SessionEvent, UiDocument, UiNode,
};
use loom_tui::{AppState, Effect, KeyStroke, Modal, RpcOutcome, TermInput, Theme, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value as JsonValue, json};

const REQUEST: &str = "req-1";

fn show(request_id: &str, document: UiDocument) -> ClientEvent {
    ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: SESSION.to_string(),
        request_id: request_id.to_string(),
        extension: "demo-ext".to_string(),
        generation: 1,
        document,
    })
}

fn input_document(default: &str) -> UiDocument {
    UiDocument {
        title: Some("Configure".to_string()),
        body: vec![
            UiNode::Input {
                id: "name".to_string(),
                label: "Name".to_string(),
                placeholder: None,
                default: Some(default.to_string()),
                secret: false,
                multiline: false,
            },
            UiNode::Confirm {
                id: "confirm".to_string(),
                label: "Confirm".to_string(),
                default: Some(false),
            },
        ],
        actions: Vec::new(),
    }
}

fn render_modal(state: &mut AppState, width: u16, height: u16) -> String {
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

fn submitted(effects: Vec<Effect>) -> (String, String, BTreeMap<String, JsonValue>) {
    match effects.as_slice() {
        [
            Effect::ExtensionUiResolve {
                session_id,
                request_id,
                action: ExtensionUiAction::Submitted,
                action_id: None,
                values,
            },
        ] => (session_id.clone(), request_id.clone(), values.clone()),
        other => panic!("expected one submitted resolve effect, got {other:?}"),
    }
}

fn cancelled(effects: Vec<Effect>) -> (String, String) {
    match effects.as_slice() {
        [
            Effect::ExtensionUiResolve {
                session_id,
                request_id,
                action: ExtensionUiAction::Cancelled,
                action_id: None,
                values,
            },
        ] if values.is_empty() => (session_id.clone(), request_id.clone()),
        other => panic!("expected one cancelled resolve effect, got {other:?}"),
    }
}

#[test]
fn submit_keeps_modal_and_pending_tracking_until_server_confirms() {
    let mut state = new_state();
    state.handle_term(TermInput::FocusLost);
    state.handle_client_event(show(REQUEST, input_document("Ada")));
    let _ = state.take_notifications();

    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    );
    let (session_id, request_id, values) = submitted(effects);
    assert_eq!(session_id, SESSION);
    assert_eq!(request_id, REQUEST);
    assert_eq!(values.get("name"), Some(&json!("Ada")));
    assert!(
        state.modals.has_extension_ui(REQUEST),
        "modal must stay open while submit is in flight"
    );
    let rendered = render_modal(&mut state, 80, 16);
    assert!(rendered.contains("submitting"), "{rendered}");

    // Duplicate submit, edits, paste, and focus movement are ignored while in flight.
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    type_text(&mut state, "XYZ");
    paste(&mut state, "123");
    assert!(press(&mut state, key(KeyCode::Tab)).is_empty());

    // Confirming closes the modal and clears pending tracking.
    let effects = state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: true,
        }),
    });
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());

    // Resolved requests must not notify again on focus loss.
    state.handle_term(TermInput::FocusGained);
    state.handle_term(TermInput::FocusLost);
    assert!(state.take_notifications().is_empty());
}

#[test]
fn submit_rpc_error_keeps_draft_shows_error_and_allows_resubmit_or_cancel() {
    let mut state = new_state();
    let long_draft = "x".repeat(4200);
    state.handle_client_event(show(REQUEST, input_document("")));
    type_text(&mut state, &long_draft);

    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    );
    assert_eq!(submitted(effects).2.get("name"), Some(&json!(long_draft)));
    assert!(state.modals.has_extension_ui(REQUEST));

    let effects = state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Err(rpc_error()),
    });
    assert!(effects.is_empty());
    assert!(
        state.modals.has_extension_ui(REQUEST),
        "modal must remain open after submit error"
    );
    let rendered = render_modal(&mut state, 80, 16);
    assert!(rendered.contains("boom"), "{rendered}");

    // User draft is intact and editable; resubmitting sends the edited value.
    press(&mut state, key(KeyCode::Backspace));
    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    );
    let (_, _, values) = submitted(effects);
    assert_eq!(
        values.get("name").and_then(JsonValue::as_str).map(str::len),
        Some(4199)
    );

    // Second error keeps the modal open; Esc cancels cleanly.
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Err(rpc_error()),
    });
    assert!(state.modals.has_extension_ui(REQUEST));
    let effects = press(&mut state, key(KeyCode::Esc));
    assert_eq!(
        cancelled(effects),
        (SESSION.to_string(), REQUEST.to_string())
    );
    assert!(state.modals.is_empty());
}

#[test]
fn submit_resolved_false_closes_modal_and_notifies_user() {
    let mut state = new_state();
    state.handle_term(TermInput::FocusLost);
    state.handle_client_event(show(REQUEST, input_document("Ada")));
    let _ = state.take_notifications();

    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    );
    let _ = submitted(effects);
    assert!(state.modals.has_extension_ui(REQUEST));

    let effects = state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: false,
        }),
    });
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    let rendered = render(&mut state);
    assert!(
        rendered.contains("no longer active"),
        "expected notice when server reports resolved=false, got: {rendered}"
    );
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("no longer active"))
    );

    state.handle_term(TermInput::FocusGained);
    state.handle_term(TermInput::FocusLost);
    assert!(state.take_notifications().is_empty());
}

#[test]
fn submit_resolve_correlates_by_request_id_and_session_id() {
    let mut state = new_state();
    state.handle_client_event(show(REQUEST, input_document("Ada")));
    let _ = submitted(press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    ));

    // Another extension UI request arrives on top while req-1 is submitting.
    state.handle_client_event(show("req-2", input_document("Grace")));
    // Also push an approval interaction on top of req-2.
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval("approval-1"),
        },
    ));
    assert_eq!(state.modals.len(), 3);

    // Wrong session id must not close req-1.
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: "other-session".to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: true,
        }),
    });
    assert_eq!(state.modals.len(), 3);
    assert!(state.modals.has_extension_ui(REQUEST));

    // Matching session + request_id removes only req-1, keeping req-2 and approval-1.
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: true,
        }),
    });
    assert!(!state.modals.has_extension_ui(REQUEST));
    assert!(state.modals.has_extension_ui("req-2"));
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));
}

#[test]
fn cancel_while_submitting_closes_modal_and_ignores_late_resolved_false() {
    let mut state = new_state();
    state.handle_client_event(show(REQUEST, input_document("Ada")));
    let _ = submitted(press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    ));
    assert!(state.modals.has_extension_ui(REQUEST));

    let effects = press(&mut state, key(KeyCode::Esc));
    assert_eq!(
        cancelled(effects),
        (SESSION.to_string(), REQUEST.to_string())
    );
    assert!(state.modals.is_empty());

    // Late resolved=false from the superseded submit is a benign no-op.
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: false,
        }),
    });
    assert!(state.modals.is_empty());
    assert!(!render(&mut state).contains("no longer active"));
}

#[test]
fn extension_ui_close_closes_modal_after_submit_error() {
    let mut state = new_state();
    state.handle_client_event(show(REQUEST, input_document("Ada")));
    let _ = submitted(press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL),
    ));
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Err(rpc_error()),
    });
    assert!(state.modals.has_extension_ui(REQUEST));

    state.handle_client_event(ClientEvent::ExtensionUiClose(ExtensionUiCloseParams {
        request_id: REQUEST.to_string(),
        reason: Some("timed out".to_string()),
    }));
    assert!(state.modals.is_empty());
}

#[test]
fn late_extension_ui_resolve_error_from_previous_session_does_not_pollute_transcript() {
    let mut state = new_state();
    let mut next_snap = snapshot();
    next_snap.session_id = "session-b".to_string();
    state.apply_rpc(RpcOutcome::Opened(Ok(loom_tui::OpenedSession {
        session_id: "session-b".to_string(),
        snapshot: Box::new(next_snap),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    let before = state.transcript.cells().len();

    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Err(rpc_error()),
    });

    assert_eq!(state.transcript.cells().len(), before);
    assert!(!render(&mut state).contains("resolve extension UI:"));
}
