use std::collections::BTreeMap;

use crate::app_support::*;
use loom_app_client::{
    ClientEvent, ExtensionUiAction, ExtensionUiCloseParams, ExtensionUiResolveResult,
    ExtensionUiShowParams, ExtensionUiUpdateParams, SessionEvent, SessionLoadResult, UiDocument,
    UiListItem, UiNode,
};
use loom_tui::{
    AppState, Effect, KeyStroke, Modal, OpenedSession, RpcOutcome, TermInput,
    app::ExtensionUiControlState,
};
use serde_json::{Value as JsonValue, json};

const REQUEST: &str = "req-1";

fn ctrl_s() -> KeyStroke {
    KeyStroke::new(
        crossterm::event::KeyCode::Char('s'),
        crossterm::event::KeyModifiers::CONTROL,
    )
}

fn text(text: &str) -> UiNode {
    UiNode::Text {
        text: text.to_string(),
        link: None,
    }
}

fn show_in(session_id: &str, request_id: &str, document: UiDocument) -> ClientEvent {
    ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: session_id.to_string(),
        request_id: request_id.to_string(),
        extension: "demo-ext".to_string(),
        generation: 4,
        document,
    })
}

fn show(request_id: &str, document: UiDocument) -> ClientEvent {
    show_in(SESSION, request_id, document)
}

fn update(request_id: &str, document: UiDocument) -> ClientEvent {
    ClientEvent::ExtensionUiUpdate(ExtensionUiUpdateParams {
        request_id: request_id.to_string(),
        document,
    })
}

fn close(request_id: &str) -> ClientEvent {
    ClientEvent::ExtensionUiClose(ExtensionUiCloseParams {
        request_id: request_id.to_string(),
        reason: None,
    })
}

fn focus_lost(state: &mut AppState) {
    state.handle_term(TermInput::FocusLost);
}

fn focus_gained(state: &mut AppState) {
    state.handle_term(TermInput::FocusGained);
}

fn rich_document() -> UiDocument {
    UiDocument {
        title: Some("Configure".to_string()),
        body: vec![
            text("Pick options"),
            UiNode::Select {
                id: "color".to_string(),
                label: "Color".to_string(),
                options: vec!["red".into(), "green".into(), "blue".into()],
                default: Some("green".to_string()),
            },
            UiNode::Confirm {
                id: "verbose".to_string(),
                label: "Verbose".to_string(),
                default: Some(false),
            },
            UiNode::Input {
                id: "name".to_string(),
                label: "Name".to_string(),
                placeholder: Some("type here".to_string()),
                default: Some("Ada".to_string()),
                secret: false,
                multiline: false,
            },
        ],
        actions: Vec::new(),
    }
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

fn cancelled(effects: Vec<Effect>) -> (String, String, BTreeMap<String, JsonValue>) {
    match effects.as_slice() {
        [
            Effect::ExtensionUiResolve {
                session_id,
                request_id,
                action: ExtensionUiAction::Cancelled,
                action_id: None,
                values,
            },
        ] => (session_id.clone(), request_id.clone(), values.clone()),
        other => panic!("expected one cancelled resolve effect, got {other:?}"),
    }
}

fn extension_modal(state: &AppState) -> (&UiDocument, &[ExtensionUiControlState], usize) {
    match state.modals.top() {
        Some(Modal::ExtensionUi {
            document,
            controls,
            focus,
            ..
        }) => (document, controls.as_slice(), *focus),
        other => panic!("expected extension UI modal on top, got {other:?}"),
    }
}

#[test]
fn show_opens_modal_and_notifies_once() {
    let mut state = new_state();
    focus_lost(&mut state);

    let effects = state.handle_client_event(show(REQUEST, rich_document()));
    assert!(effects.is_empty());
    assert!(state.modals.has_extension_ui(REQUEST));
    match state.modals.top() {
        Some(Modal::ExtensionUi {
            request_id,
            session_id,
            extension,
            generation,
            focus,
            scroll,
            ..
        }) => {
            assert_eq!(request_id, REQUEST);
            assert_eq!(session_id, SESSION);
            assert_eq!(extension, "demo-ext");
            assert_eq!(*generation, 4);
            assert_eq!(*focus, 0);
            assert_eq!(*scroll, 0);
        }
        other => panic!("expected extension UI modal, got {other:?}"),
    }
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "demo");
    assert_eq!(notes[0].body, "waiting for input: Configure (/work)");

    // A second show for the same request updates the document in place without
    // stacking a duplicate modal or notifying again.
    let replacement = UiDocument {
        title: Some("Configure v2".to_string()),
        body: vec![UiNode::Confirm {
            id: "verbose".to_string(),
            label: "Verbose".to_string(),
            default: Some(true),
        }],
        actions: Vec::new(),
    };
    state.handle_client_event(show(REQUEST, replacement));
    assert_eq!(state.modals.len(), 1);
    let (document, controls, focus) = extension_modal(&state);
    assert_eq!(document.title.as_deref(), Some("Configure v2"));
    assert_eq!(controls.len(), 1);
    assert_eq!(focus, 0);
    assert!(state.take_notifications().is_empty());
}

#[test]
fn update_close_lifecycle_ignores_late_events() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_client_event(show(REQUEST, rich_document()));
    assert_eq!(state.take_notifications().len(), 1);

    let updated = UiDocument {
        title: Some("Updated".to_string()),
        body: vec![text("new body")],
        actions: Vec::new(),
    };
    state.handle_client_event(update(REQUEST, updated));
    let (document, controls, _) = extension_modal(&state);
    assert_eq!(document.title.as_deref(), Some("Updated"));
    assert!(controls.is_empty());
    assert!(state.take_notifications().is_empty());

    state.handle_client_event(close(REQUEST));
    assert!(state.modals.is_empty());
    assert!(state.take_notifications().is_empty());

    state.handle_client_event(update(REQUEST, rich_document()));
    state.handle_client_event(close(REQUEST));
    assert!(state.modals.is_empty());
}

#[test]
fn submit_collects_select_confirm_and_input_values() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_client_event(show(REQUEST, rich_document()));
    let _ = state.take_notifications();

    // Select cycles with Down from "green" to "blue".
    press(&mut state, key(crossterm::event::KeyCode::Down));
    // Tab moves to confirm; Right toggles it.
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    press(&mut state, key(crossterm::event::KeyCode::Right));
    // Tab moves to the input, which starts with its default and appends.
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    type_text(&mut state, "!");
    let effects = press(&mut state, ctrl_s());
    let (session_id, request_id, values) = submitted(effects);
    assert_eq!(session_id, SESSION);
    assert_eq!(request_id, REQUEST);
    assert_eq!(
        values,
        BTreeMap::from([
            ("color".to_string(), json!("blue")),
            ("verbose".to_string(), json!(true)),
            ("name".to_string(), json!("Ada!")),
        ])
    );
    assert!(state.modals.has_extension_ui(REQUEST));
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: true,
        }),
    });
    assert!(state.modals.is_empty());

    // Resolved requests do not notify on focus loss.
    focus_gained(&mut state);
    focus_lost(&mut state);
    assert!(state.take_notifications().is_empty());
}

#[test]
fn escape_cancels_with_empty_values() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_client_event(show(REQUEST, rich_document()));
    let _ = state.take_notifications();

    press(&mut state, key(crossterm::event::KeyCode::Tab));
    type_text(&mut state, "edit");
    let effects = press(&mut state, key(crossterm::event::KeyCode::Esc));
    let (session_id, request_id, values) = cancelled(effects);
    assert_eq!(session_id, SESSION);
    assert_eq!(request_id, REQUEST);
    assert!(values.is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn select_cycles_wrap_in_both_directions() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: None,
            body: vec![UiNode::Select {
                id: "mode".to_string(),
                label: "Mode".to_string(),
                options: vec!["a".into(), "b".into(), "c".into()],
                default: Some("a".to_string()),
            }],
            actions: Vec::new(),
        },
    ));
    let (_, controls, _) = extension_modal(&state);
    assert!(matches!(
        &controls[0],
        ExtensionUiControlState::Select { selected: 0, .. }
    ));
    press(&mut state, key(crossterm::event::KeyCode::Up));
    let (_, controls, _) = extension_modal(&state);
    assert!(matches!(
        &controls[0],
        ExtensionUiControlState::Select { selected: 2, .. }
    ));
    press(&mut state, key(crossterm::event::KeyCode::Left));
    let (_, controls, _) = extension_modal(&state);
    assert!(matches!(
        &controls[0],
        ExtensionUiControlState::Select { selected: 1, .. }
    ));
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([("mode".to_string(), json!("b"))])
    );
}

#[test]
fn confirm_toggles_with_keyboard_shortcuts() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: None,
            body: vec![UiNode::Confirm {
                id: "ok".to_string(),
                label: "Proceed".to_string(),
                default: None,
            }],
            actions: Vec::new(),
        },
    ));
    assert!(matches!(
        &extension_modal(&state).1[0],
        ExtensionUiControlState::Confirm { value: false, .. }
    ));
    press(&mut state, ch('y'));
    assert!(matches!(
        &extension_modal(&state).1[0],
        ExtensionUiControlState::Confirm { value: true, .. }
    ));
    press(&mut state, ch('n'));
    assert!(matches!(
        &extension_modal(&state).1[0],
        ExtensionUiControlState::Confirm { value: false, .. }
    ));
    press(&mut state, ch(' '));
    assert!(matches!(
        &extension_modal(&state).1[0],
        ExtensionUiControlState::Confirm { value: true, .. }
    ));
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([("ok".to_string(), json!(true))])
    );
}

#[test]
fn form_collects_nested_defaults_edits_and_newlines() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Form".to_string()),
            body: vec![UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "title".to_string(),
                        label: "Title".to_string(),
                        placeholder: None,
                        default: Some("Draft".to_string()),
                        secret: false,
                        multiline: false,
                    },
                    UiNode::Row {
                        children: vec![
                            UiNode::Select {
                                id: "mode".to_string(),
                                label: "Mode".to_string(),
                                options: vec!["a".into(), "b".into(), "c".into()],
                                default: Some("b".to_string()),
                            },
                            UiNode::Confirm {
                                id: "publish".to_string(),
                                label: "Publish".to_string(),
                                default: Some(true),
                            },
                        ],
                    },
                    UiNode::Input {
                        id: "notes".to_string(),
                        label: "Notes".to_string(),
                        placeholder: Some("Optional".to_string()),
                        default: None,
                        secret: false,
                        multiline: true,
                    },
                ],
                submit_label: Some("Save".to_string()),
            }],
            actions: Vec::new(),
        },
    ));
    type_text(&mut state, "!");
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    press(&mut state, key(crossterm::event::KeyCode::Down));
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    press(&mut state, ch(' '));
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    type_text(&mut state, "line1");
    press(&mut state, alt_enter());
    type_text(&mut state, "line2");
    let effects = press(&mut state, ctrl_s());
    let (_, _, values) = submitted(effects);
    assert_eq!(
        values,
        BTreeMap::from([
            ("title".to_string(), json!("Draft!")),
            ("mode".to_string(), json!("c")),
            ("publish".to_string(), json!(false)),
            ("notes".to_string(), json!("line1\nline2")),
        ])
    );
}

#[test]
fn form_defaults_submit_without_edits() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: None,
            body: vec![UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "title".to_string(),
                        label: "Title".to_string(),
                        placeholder: None,
                        default: Some("Draft".to_string()),
                        secret: false,
                        multiline: false,
                    },
                    UiNode::Select {
                        id: "mode".to_string(),
                        label: "Mode".to_string(),
                        options: vec!["a".into(), "b".into()],
                        default: Some("b".to_string()),
                    },
                    UiNode::Confirm {
                        id: "confirm".to_string(),
                        label: "Confirm".to_string(),
                        default: None,
                    },
                    UiNode::Input {
                        id: "notes".to_string(),
                        label: "Notes".to_string(),
                        placeholder: None,
                        default: None,
                        secret: false,
                        multiline: true,
                    },
                ],
                submit_label: Some("Save".to_string()),
            }],
            actions: Vec::new(),
        },
    ));
    let effects = press(&mut state, key(crossterm::event::KeyCode::Enter));
    assert!(
        effects.is_empty(),
        "Enter on non-last field should advance focus"
    );
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([
            ("title".to_string(), json!("Draft")),
            ("mode".to_string(), json!("b")),
            ("confirm".to_string(), json!(false)),
            ("notes".to_string(), json!("")),
        ])
    );
}

#[test]
fn multiline_newline_shortcut_is_ignored_for_single_line_input() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: None,
            body: vec![UiNode::Input {
                id: "single".to_string(),
                label: "Single".to_string(),
                placeholder: None,
                default: Some("a".to_string()),
                secret: false,
                multiline: false,
            }],
            actions: Vec::new(),
        },
    ));
    press(&mut state, alt_enter());
    type_text(&mut state, "b");
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([("single".to_string(), json!("ab"))])
    );
}

#[test]
fn paste_goes_to_focused_input_and_flattens_single_line() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: None,
            body: vec![
                UiNode::Input {
                    id: "single".to_string(),
                    label: "Single".to_string(),
                    placeholder: None,
                    default: None,
                    secret: false,
                    multiline: false,
                },
                UiNode::Input {
                    id: "multi".to_string(),
                    label: "Multi".to_string(),
                    placeholder: None,
                    default: None,
                    secret: false,
                    multiline: true,
                },
            ],
            actions: Vec::new(),
        },
    ));
    paste(&mut state, "one\ntwo");
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    paste(&mut state, "one\ntwo");
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([
            ("single".to_string(), json!("one two")),
            ("multi".to_string(), json!("one\ntwo")),
        ])
    );
}

#[test]
fn update_preserves_matching_values_focus_and_resets_missing_controls() {
    let mut state = new_state();
    state.handle_client_event(show(REQUEST, rich_document()));
    press(&mut state, key(crossterm::event::KeyCode::Down));
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    press(&mut state, key(crossterm::event::KeyCode::Right));
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    type_text(&mut state, "!");
    let (_, _, focus) = extension_modal(&state);
    assert_eq!(focus, 2);

    // Reorder controls, change defaults, and add a new control. The focused
    // input moved to index 0 and should keep focus and its entered value.
    state.handle_client_event(update(
        REQUEST,
        UiDocument {
            title: Some("Configure updated".to_string()),
            body: vec![
                UiNode::Input {
                    id: "name".to_string(),
                    label: "Name".to_string(),
                    placeholder: None,
                    default: Some("other".to_string()),
                    secret: false,
                    multiline: false,
                },
                UiNode::Confirm {
                    id: "verbose".to_string(),
                    label: "Verbose".to_string(),
                    default: Some(false),
                },
                UiNode::Select {
                    id: "color".to_string(),
                    label: "Color".to_string(),
                    options: vec!["red".into(), "green".into(), "blue".into()],
                    default: Some("red".to_string()),
                },
                UiNode::Input {
                    id: "extra".to_string(),
                    label: "Extra".to_string(),
                    placeholder: None,
                    default: Some("x".to_string()),
                    secret: false,
                    multiline: false,
                },
            ],
            actions: Vec::new(),
        },
    ));
    let (_, controls, focus) = extension_modal(&state);
    assert_eq!(focus, 0);
    assert_eq!(controls[0].id(), "name");
    type_text(&mut state, "?");
    let effects = press(&mut state, key(crossterm::event::KeyCode::Enter));
    assert!(
        effects.is_empty(),
        "Enter on non-last field should advance focus"
    );
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([
            ("name".to_string(), json!("Ada!?")),
            ("verbose".to_string(), json!(true)),
            ("color".to_string(), json!("blue")),
            ("extra".to_string(), json!("x")),
        ])
    );

    // Removing the focused control resets focus to the first remaining control.
    state.handle_client_event(show(
        "req-2",
        UiDocument {
            title: None,
            body: vec![
                UiNode::Input {
                    id: "a".to_string(),
                    label: "A".to_string(),
                    placeholder: None,
                    default: Some("one".to_string()),
                    secret: false,
                    multiline: false,
                },
                UiNode::Input {
                    id: "b".to_string(),
                    label: "B".to_string(),
                    placeholder: None,
                    default: Some("two".to_string()),
                    secret: false,
                    multiline: false,
                },
                UiNode::Input {
                    id: "c".to_string(),
                    label: "C".to_string(),
                    placeholder: None,
                    default: Some("three".to_string()),
                    secret: false,
                    multiline: false,
                },
            ],
            actions: Vec::new(),
        },
    ));
    type_text(&mut state, "!");
    press(&mut state, key(crossterm::event::KeyCode::Tab));
    type_text(&mut state, "B");
    state.handle_client_event(update(
        "req-2",
        UiDocument {
            title: None,
            body: vec![
                UiNode::Input {
                    id: "a".to_string(),
                    label: "A".to_string(),
                    placeholder: None,
                    default: Some("one".to_string()),
                    secret: false,
                    multiline: false,
                },
                UiNode::Input {
                    id: "c".to_string(),
                    label: "C".to_string(),
                    placeholder: None,
                    default: Some("three".to_string()),
                    secret: false,
                    multiline: false,
                },
            ],
            actions: Vec::new(),
        },
    ));
    let (_, controls, focus) = extension_modal(&state);
    assert_eq!(focus, 0);
    assert_eq!(controls.len(), 2);
    let effects = press(&mut state, ctrl_s());
    assert_eq!(
        submitted(effects).2,
        BTreeMap::from([
            ("a".to_string(), json!("one!")),
            ("c".to_string(), json!("three")),
        ])
    );
}

#[test]
fn non_interactive_document_submits_or_cancels() {
    let mut state = new_state();
    let document = UiDocument {
        title: Some("Report".to_string()),
        body: vec![
            text("Done"),
            UiNode::List {
                items: vec![UiListItem {
                    label: "item".to_string(),
                    detail: Some("detail".to_string()),
                    link: Some("https://example.com".to_string()),
                }],
            },
            UiNode::Progress {
                label: Some("Progress".to_string()),
                current: 1,
                total: Some(2),
            },
        ],
        actions: Vec::new(),
    };
    state.handle_client_event(show(REQUEST, document.clone()));
    let effects = press(&mut state, ctrl_s());
    let (_, _, values) = submitted(effects);
    assert!(values.is_empty());
    assert!(state.modals.has_extension_ui(REQUEST));
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: true,
        }),
    });
    assert!(state.modals.is_empty());

    state.handle_client_event(show("req-2", document));
    let effects = press(&mut state, key(crossterm::event::KeyCode::Esc));
    assert!(cancelled(effects).2.is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn malformed_and_unbound_events_are_ignored() {
    let mut state = new_state();
    focus_lost(&mut state);

    // Wrong session and empty request id.
    state.handle_client_event(show_in("other-session", REQUEST, rich_document()));
    state.handle_client_event(show("", rich_document()));
    // Invalid document: link must be http(s), duplicate ids are rejected too.
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: None,
            body: vec![UiNode::Text {
                text: "bad".to_string(),
                link: Some("javascript:alert(1)".to_string()),
            }],
            actions: Vec::new(),
        },
    ));
    assert!(state.modals.is_empty());
    assert!(state.take_notifications().is_empty());

    // Unbound update/close are ignored.
    state.handle_client_event(update("unknown", rich_document()));
    state.handle_client_event(close("unknown"));
    assert!(state.modals.is_empty());

    // A malformed update leaves the existing document untouched.
    state.handle_client_event(show(REQUEST, rich_document()));
    let _ = state.take_notifications();
    state.handle_client_event(update(
        REQUEST,
        UiDocument {
            title: Some("bad update".to_string()),
            body: vec![
                UiNode::Confirm {
                    id: "dup".to_string(),
                    label: "A".to_string(),
                    default: None,
                },
                UiNode::Confirm {
                    id: "dup".to_string(),
                    label: "B".to_string(),
                    default: None,
                },
            ],
            actions: Vec::new(),
        },
    ));
    let (document, _, _) = extension_modal(&state);
    assert_eq!(document.title.as_deref(), Some("Configure"));
}

#[test]
fn session_switch_cancels_pending_request_with_outgoing_session_id() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_client_event(show(REQUEST, rich_document()));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);

    let mut next = snapshot_with(Vec::new());
    next.session_id = "session-2".to_string();
    next.info.name = Some("next".to_string());
    let effects = state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "session-2".to_string(),
        snapshot: Box::new(next),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    let (session_id, request_id, values) = cancelled(effects);
    assert_eq!(session_id, SESSION);
    assert_eq!(request_id, REQUEST);
    assert!(values.is_empty());
    assert!(state.modals.is_empty());

    // Late events for the cancelled request and outgoing session are ignored.
    state.handle_client_event(update(REQUEST, rich_document()));
    state.handle_client_event(close(REQUEST));
    state.handle_client_event(show_in(SESSION, "stale", rich_document()));
    assert!(state.modals.is_empty());

    // The switch cleared both the pending request and notification dedupe.
    focus_gained(&mut state);
    focus_lost(&mut state);
    assert!(state.take_notifications().is_empty());

    // A new request on the new session resolves with its own session id.
    state.handle_client_event(show_in("session-2", "req-2", rich_document()));
    let effects = press(&mut state, key(crossterm::event::KeyCode::Esc));
    let (session_id, request_id, _) = cancelled(effects);
    assert_eq!(session_id, "session-2");
    assert_eq!(request_id, "req-2");
}

#[test]
fn reload_cancels_pending_requests_for_current_session() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_client_event(show(REQUEST, rich_document()));
    let _ = state.take_notifications();

    // Same-session reload reconciles pending extension UI against the snapshot:
    // a request absent from `snapshot.pending_extension_ui` is closed, while
    // one still present is preserved (tested in `sync_cancel_and_tools.rs`).
    let effects = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snapshot(),
        }),
    });
    assert!(effects.contains(&Effect::RefreshCommands));
    let resolve_effects: Vec<Effect> = effects
        .into_iter()
        .filter(|effect| !matches!(effect, Effect::RefreshCommands | Effect::LoadModels))
        .collect();
    assert!(resolve_effects.is_empty());
    assert!(state.modals.is_empty());

    state.handle_client_event(update(REQUEST, rich_document()));
    state.handle_client_event(close(REQUEST));
    assert!(state.modals.is_empty());
}

#[test]
fn notifications_use_title_text_or_label_and_skip_updates_close_and_resolved() {
    let mut state = new_state();
    focus_lost(&mut state);

    state.handle_client_event(show(
        "r-title",
        UiDocument {
            title: Some("Choose target".to_string()),
            body: vec![text("body text")],
            actions: Vec::new(),
        },
    ));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, "waiting for input: Choose target (/work)");

    state.handle_client_event(show(
        "r-text",
        UiDocument {
            title: None,
            body: vec![text("Pick a file")],
            actions: Vec::new(),
        },
    ));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, "waiting for input: Pick a file (/work)");

    state.handle_client_event(show(
        "r-label",
        UiDocument {
            title: Some("  ".to_string()),
            body: vec![UiNode::Confirm {
                id: "confirm".to_string(),
                label: "Proceed?".to_string(),
                default: None,
            }],
            actions: Vec::new(),
        },
    ));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, "waiting for input: Proceed? (/work)");

    // Updates and closes never notify, including prompt changes.
    state.handle_client_event(update(
        "r-label",
        UiDocument {
            title: Some("New title".to_string()),
            body: vec![text("New body")],
            actions: Vec::new(),
        },
    ));
    state.handle_client_event(update(
        "r-title",
        UiDocument {
            title: Some("Changed".to_string()),
            body: Vec::new(),
            actions: Vec::new(),
        },
    ));
    assert!(state.take_notifications().is_empty());
    state.handle_client_event(close("r-title"));
    state.handle_client_event(close("r-text"));
    assert!(state.take_notifications().is_empty());
}

#[test]
fn focus_loss_flushes_pending_extension_ui_with_latest_prompt() {
    let mut state = new_state();
    focus_gained(&mut state);
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Initial".to_string()),
            body: vec![text("body")],
            actions: Vec::new(),
        },
    ));
    assert!(state.take_notifications().is_empty());

    // Updates refresh the pending prompt without notifying while focused.
    state.handle_client_event(update(
        REQUEST,
        UiDocument {
            title: Some("Latest".to_string()),
            body: vec![text("body")],
            actions: Vec::new(),
        },
    ));
    assert!(state.take_notifications().is_empty());

    focus_lost(&mut state);
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, "waiting for input: Latest (/work)");

    // A later focus loss stays deduplicated for the same request.
    focus_gained(&mut state);
    focus_lost(&mut state);
    assert!(state.take_notifications().is_empty());
}

#[test]
fn extension_modal_shares_stack_with_interaction_modals() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval("approval-1"),
        },
    ));
    assert_eq!(state.modals.len(), 1);
    state.handle_client_event(show(REQUEST, rich_document()));
    assert_eq!(state.modals.len(), 2);
    assert!(matches!(
        state.modals.top(),
        Some(Modal::ExtensionUi { .. })
    ));

    // Esc resolves the extension modal without touching the approval below.
    let effects = press(&mut state, key(crossterm::event::KeyCode::Esc));
    let (_, request_id, _) = cancelled(effects);
    assert_eq!(request_id, REQUEST);
    assert_eq!(state.modals.len(), 1);
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));

    // The approval modal still handles its own keys.
    let effects = press(&mut state, ch('y'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveInteraction { interaction_id, .. }] if interaction_id == "approval-1"
    ));
}

#[test]
fn resolve_outcome_handles_idempotent_and_rpc_errors() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: false,
        }),
    });
    assert!(effects.is_empty());
    assert!(!render(&mut state).contains("resolve extension UI:"));

    let effects = state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Err(rpc_error()),
    });
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("resolve extension UI: rpc error (-32000): boom"));
}

#[test]
fn controls_from_document_handles_all_node_kinds() {
    let document = UiDocument {
        title: None,
        body: vec![
            text("intro"),
            UiNode::Row {
                children: vec![UiNode::Select {
                    id: "row_select".to_string(),
                    label: "Row select".to_string(),
                    options: vec!["x".into(), "y".into()],
                    default: Some("missing".to_string()),
                }],
            },
            UiNode::Form {
                fields: vec![
                    UiNode::Confirm {
                        id: "confirm".to_string(),
                        label: "Confirm".to_string(),
                        default: Some(true),
                    },
                    UiNode::Input {
                        id: "secret".to_string(),
                        label: "Secret".to_string(),
                        placeholder: None,
                        default: Some("hunter2".to_string()),
                        secret: true,
                        multiline: false,
                    },
                ],
                submit_label: None,
            },
            UiNode::List { items: Vec::new() },
            UiNode::Progress {
                label: None,
                current: 0,
                total: None,
            },
        ],
        actions: Vec::new(),
    };
    let controls = loom_tui::app::controls_from_document(&document);
    let ids: Vec<&str> = controls.iter().map(ExtensionUiControlState::id).collect();
    assert_eq!(ids, ["row_select", "confirm", "secret"]);
    assert_eq!(
        loom_tui::app::extension_ui_values(&controls),
        BTreeMap::from([
            ("row_select".to_string(), json!("x")),
            ("confirm".to_string(), json!(true)),
            ("secret".to_string(), json!("hunter2")),
        ])
    );
}
