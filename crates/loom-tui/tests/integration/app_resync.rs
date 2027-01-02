use crate::app_support::*;
use loom_app_client::{
    ClientEvent, ExtensionUiShowParams, Message, SessionEvent, SessionEventParams,
    SessionHistoryResult, SessionLoadResult, SnapshotMessage, UiDocument, UiNode,
};
use loom_tui::{AppState, Effect, Modal, RpcOutcome, SidePanelStatus};

fn resynced(snapshot: loom_app_client::Snapshot) -> RpcOutcome {
    RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot }),
    }
}

fn show_extension_ui(state: &mut AppState, request_id: &str) {
    let document = UiDocument {
        title: Some("Pick".to_string()),
        body: vec![UiNode::Text {
            text: "choose".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    };
    state.handle_client_event(ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: SESSION.to_string(),
        request_id: request_id.to_string(),
        extension: "demo-ext".to_string(),
        generation: 1,
        document,
    }));
}

fn has_extension_ui_modal(state: &AppState, request_id: &str) -> bool {
    state
        .modals
        .iter()
        .any(|modal| matches!(modal, Modal::ExtensionUi { request_id: id, .. } if id == request_id))
}

fn child_event(seq: u64, log_epoch: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "child-1".to_string(),
        log_epoch,
        seq,
        event_id: format!("child-evt-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        execution: None,
        frame: None,
        event,
    }
}

fn child_message(seq: u64, text: &str) -> SessionEventParams {
    child_event(
        seq,
        1,
        SessionEvent::MessageEnd {
            message_id: format!("child-m-{seq}"),
            message: Message::assistant_text(text),
            context: None,
        },
    )
}

fn child_history(text: &str, child_event_cursor: Option<u64>, load_id: u64) -> RpcOutcome {
    RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id,
        result: Ok(SessionHistoryResult {
            session_id: "child-1".to_string(),
            leaf: None,
            messages: vec![SnapshotMessage {
                entry_id: None,
                message: Message::assistant_text(text),
            }],
            next_cursor: None,
            child_event_cursor,
        }),
    }
}

#[test]
fn repeated_gap_events_request_a_single_resync() {
    let mut state = new_state();
    let first = state.handle_session_event(&event(15, SessionEvent::AgentStart));
    assert_eq!(first, vec![Effect::ResyncTranscript]);
    let second = state.handle_session_event(&event(16, SessionEvent::AgentStart));
    let third = state.handle_session_event(&event(18, SessionEvent::AgentStart));
    assert!(second.is_empty(), "{second:?}");
    assert!(third.is_empty(), "{third:?}");

    // The resync completes; a later gap may request a new one.
    let mut snap = snapshot();
    snap.seq = 18;
    state.apply_rpc(resynced(snap));
    let again = state.handle_session_event(&event(25, SessionEvent::AgentStart));
    assert_eq!(again, vec![Effect::ResyncTranscript]);
}

#[test]
fn failed_resync_allows_a_later_gap_to_retry() {
    let mut state = new_state();
    assert_eq!(
        state.handle_session_event(&event(15, SessionEvent::AgentStart)),
        vec![Effect::ResyncTranscript]
    );
    state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Err(transport_error()),
    });
    assert_eq!(
        state.handle_session_event(&event(16, SessionEvent::AgentStart)),
        vec![Effect::ResyncTranscript]
    );
}

#[test]
fn same_session_resync_preserves_extension_ui_and_modals() {
    let mut state = new_state();
    show_extension_ui(&mut state, "req-1");
    assert!(has_extension_ui_modal(&state, "req-1"));
    state.handle_session_event(&event(15, SessionEvent::AgentStart));

    // When the authoritative snapshot still lists req-1, it stays open.
    let mut snap = snapshot();
    snap.seq = 15;
    snap.pending_extension_ui = vec![ExtensionUiShowParams {
        session_id: SESSION.to_string(),
        request_id: "req-1".to_string(),
        extension: "demo-ext".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Pick".to_string()),
            body: vec![UiNode::Text {
                text: "choose".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        },
    }];
    let effects = state.apply_rpc(resynced(snap.clone()));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::ExtensionUiResolve { .. })),
        "resync of the same session must not cancel extension UI: {effects:?}"
    );
    assert!(has_extension_ui_modal(&state, "req-1"));

    // A duplicate resync result is still non-destructive.
    let effects = state.apply_rpc(resynced(snap));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::ExtensionUiResolve { .. })),
        "{effects:?}"
    );
    assert!(has_extension_ui_modal(&state, "req-1"));

    // Once the server drops req-1 from pending_extension_ui, resync closes it.
    let mut closed_snap = snapshot();
    closed_snap.seq = 16;
    let effects = state.apply_rpc(resynced(closed_snap));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::ExtensionUiResolve { .. })),
        "{effects:?}"
    );
    assert!(!has_extension_ui_modal(&state, "req-1"));
}

#[test]
fn stale_snapshot_does_not_rewind_cursor_or_transcript() {
    let mut state = new_state();
    let start = state.cursor().expect("cursor").seq;
    state.handle_session_event(&event(
        start + 1,
        SessionEvent::MessageEnd {
            message_id: "m-live".to_string(),
            message: Message::assistant_text("live reply"),
            context: None,
        },
    ));
    assert_eq!(state.cursor().expect("cursor").seq, start + 1);

    let mut older = snapshot_with(vec![entry("old", user_message("older snapshot"))]);
    older.seq = start;
    let effects = state.apply_rpc(resynced(older.clone()));
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(state.cursor().expect("cursor").seq, start + 1);
    let text = render(&mut state);
    assert!(text.contains("live reply"), "{text}");
    assert!(!text.contains("older snapshot"), "{text}");

    let effects = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: older }),
    });
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(state.cursor().expect("cursor").seq, start + 1);
}

#[test]
fn resync_reloads_open_side_panel_history() {
    let mut state = new_state();
    state.side_panel = Some(loom_tui::SubagentSidePanel::loading("child-1"));
    state.apply_rpc(child_history("first history", Some(40), 0));
    assert!(state.side_panel.as_ref().expect("panel").is_ready());

    let mut snap = snapshot();
    snap.seq = 20;
    let effects = state.apply_rpc(resynced(snap));
    let reload_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::LoadSubagentHistory {
                session_id,
                load_id,
            } if session_id == "child-1" => Some(*load_id),
            _ => None,
        })
        .expect("expected LoadSubagentHistory reload effect");
    let panel = state.side_panel.as_ref().expect("panel");
    assert_eq!(panel.status, SidePanelStatus::Loading);

    // After a reconnect the forwarded sequence restarted; the reloaded page
    // reseeds the gate so newer live events apply again.
    state.handle_side_panel_event(&child_message(3, "buffered after reconnect"));
    state.apply_rpc(child_history("reloaded history", Some(2), reload_id));
    assert!(state.side_panel.as_ref().expect("panel").is_ready());
    assert!(state.handle_side_panel_event(&child_message(4, "live after reconnect")));
    let cells = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .cells()
        .len();
    assert_eq!(cells, 3, "history + buffered + live");
}

#[test]
fn side_panel_ignores_events_outside_the_forwarded_child_stream() {
    let mut state = new_state();
    state.side_panel = Some(loom_tui::SubagentSidePanel::loading("child-1"));
    state.apply_rpc(child_history("history", Some(5), 0));

    // The child's own runtime broadcasts to parent subscribers in its own
    // log epoch and sequence; it must not move the forwarded-event gate.
    let foreign = child_event(
        100,
        77,
        SessionEvent::MessageEnd {
            message_id: "foreign".to_string(),
            message: Message::assistant_text("child runtime echo"),
            context: None,
        },
    );
    assert!(!state.side_panel_accepts(&foreign));
    assert!(!state.handle_side_panel_event(&foreign));
    assert!(state.handle_side_panel_event(&child_message(6, "forwarded live")));
    let cells = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .cells()
        .len();
    assert_eq!(cells, 2, "history + forwarded live only");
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
fn open_resync_and_reload_classify_snapshot_with_item_renderers() {
    let mut item_renderers = loom_tui::TranscriptItemRendererRegistry::new();
    item_renderers.register(std::sync::Arc::new(PrefixItemRenderer));
    let mut state = new_state();
    state.set_item_renderers(item_renderers);

    let custom_snapshot = |seq: u64, body: &str| {
        let mut snap = snapshot_with(vec![entry("u1", user_message(&format!("[custom] {body}")))]);
        snap.seq = seq;
        snap
    };

    state.apply_rpc(RpcOutcome::Opened(Ok(loom_tui::OpenedSession {
        session_id: SESSION.to_string(),
        snapshot: Box::new(custom_snapshot(10, "opened")),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert!(
        matches!(
            state.transcript.cells()[0].kind(),
            loom_tui::CellKind::CustomItem { text, .. } if text == "opened"
        ),
        "opened cell: {:?}",
        state.transcript.cells()[0].kind()
    );

    state.apply_rpc(resynced(custom_snapshot(11, "resynced")));
    assert!(
        matches!(
            state.transcript.cells()[0].kind(),
            loom_tui::CellKind::CustomItem { text, .. } if text == "resynced"
        ),
        "resynced cell: {:?}",
        state.transcript.cells()[0].kind()
    );

    state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: custom_snapshot(12, "reloaded"),
        }),
    });
    assert!(
        matches!(
            state.transcript.cells()[0].kind(),
            loom_tui::CellKind::CustomItem { text, .. } if text == "reloaded"
        ),
        "reloaded cell: {:?}",
        state.transcript.cells()[0].kind()
    );
}

#[test]
fn resync_reconciles_existing_and_missing_pending_extension_ui() {
    let mut state = new_state();
    show_extension_ui(&mut state, "existing-ui");
    if let Some(Modal::ExtensionUi { focus, .. }) = state.modals.top_mut() {
        *focus = 1;
    }

    let mut snap = snapshot();
    snap.seq = 20;
    snap.pending_extension_ui = vec![
        ExtensionUiShowParams {
            session_id: SESSION.to_string(),
            request_id: "existing-ui".to_string(),
            extension: "demo-ext".to_string(),
            generation: 1,
            document: UiDocument {
                title: Some("Replacement".to_string()),
                body: vec![UiNode::Text {
                    text: "updated content".to_string(),
                    link: None,
                }],
                actions: Vec::new(),
            },
        },
        ExtensionUiShowParams {
            session_id: SESSION.to_string(),
            request_id: "restored-ui".to_string(),
            extension: "demo-ext".to_string(),
            generation: 2,
            document: UiDocument {
                title: Some("Restored".to_string()),
                body: vec![UiNode::Text {
                    text: "reconnected prompt".to_string(),
                    link: None,
                }],
                actions: Vec::new(),
            },
        },
    ];

    state.apply_rpc(resynced(snap));
    assert!(has_extension_ui_modal(&state, "existing-ui"));
    assert!(has_extension_ui_modal(&state, "restored-ui"));
    let existing = state
        .modals
        .iter()
        .find_map(|modal| match modal {
            Modal::ExtensionUi {
                request_id,
                focus,
                document,
                ..
            } if request_id == "existing-ui" => Some((*focus, document.title.as_deref())),
            _ => None,
        })
        .expect("existing modal");
    assert_eq!(existing, (0, Some("Replacement")));
}
