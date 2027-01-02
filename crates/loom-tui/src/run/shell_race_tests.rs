use std::collections::VecDeque;
use std::time::Duration;

use loom_app_client::{
    AgentEndReason, AppClient, ClientConfig, ClientError, ClientEvent, EventStream, RpcError,
    SessionEvent, SessionEventParams, SessionInfo, SessionLoadResult, SessionStatus,
    SessionSubscribeResult, Snapshot, UiDocument, UiNode, connect_stream, error_codes,
};
use serde_json::json;

use crate::app::{AppState, OpenedSession, RpcOutcome};

use super::reconnect::ResubscribeOutcome;
use super::shell::{ConnectionRuntime, Shell, Tab, UnsubscribeOutcome};

async fn connect_client() -> (AppClient, EventStream, tokio::io::DuplexStream) {
    let (client_io, peer_io) = tokio::io::duplex(64 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, peer_io)
}

fn snapshot(session_id: &str, log_epoch: u64, seq: u64) -> Snapshot {
    Snapshot {
        session_id: session_id.to_string(),
        log_epoch,
        seq,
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
        messages: Vec::new(),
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

fn tab(id: u64, connection_id: &str, session_id: &str) -> Tab {
    Tab {
        id,
        connection_id: connection_id.to_string(),
        state: AppState::from_snapshot(&snapshot(session_id, 1, 0)),
        unread: false,
        errored: false,
        disconnected: false,
        resubscribing: false,
        pending_switches: 0,
        buffered_events: Default::default(),
        copy_requests: VecDeque::new(),
    }
}

fn runtime(id: &str, client: AppClient) -> ConnectionRuntime {
    ConnectionRuntime {
        id: id.to_string(),
        label: id.to_string(),
        workspace: None,
        client,
        connected: true,
        reconnect: None,
        reconnect_backoff: super::reconnect::ReconnectBackoff::default(),
        reconnecting: false,
        resubscribing: false,
        pending_resubscribes: 0,
        generation: 1,
    }
}

fn ui_doc(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![UiNode::Text {
            text: title.to_string(),
            link: None,
        }],
        actions: Vec::new(),
    }
}

fn show_ui(session_id: &str, request_id: &str) -> ClientEvent {
    ClientEvent::ExtensionUiShow(loom_app_client::ExtensionUiShowParams {
        session_id: session_id.to_string(),
        request_id: request_id.to_string(),
        extension: "ext-a".to_string(),
        generation: 1,
        document: ui_doc("Confirm"),
    })
}

fn close_ui(request_id: &str) -> ClientEvent {
    ClientEvent::ExtensionUiClose(loom_app_client::ExtensionUiCloseParams {
        request_id: request_id.to_string(),
        reason: None,
    })
}

fn update_ui(request_id: &str, title: &str) -> ClientEvent {
    ClientEvent::ExtensionUiUpdate(loom_app_client::ExtensionUiUpdateParams {
        request_id: request_id.to_string(),
        document: ui_doc(title),
    })
}

fn agent_end_event(session_id: &str, seq: u64) -> ClientEvent {
    ClientEvent::Session(SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("ev-{seq}"),
        timestamp: 1_000 + seq,
        execution: None,
        frame: None,
        event: SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    })
}

fn busy_error() -> ClientError {
    ClientError::Rpc(RpcError {
        code: error_codes::INVALID_STATE,
        message: "session busy".to_string(),
        data: None,
    })
}

fn transient_error() -> ClientError {
    ClientError::Rpc(RpcError {
        code: error_codes::TIMED_OUT,
        message: "timed out".to_string(),
        data: None,
    })
}

#[tokio::test]
async fn resubscribe_for_superseded_session_clears_tab_flags_and_drains_buffered_events() {
    let (client, _events, _peer) = connect_client().await;
    let mut rt = runtime("conn-a", client);
    rt.resubscribing = true;
    rt.pending_resubscribes = 1;
    let mut t = tab(1, "conn-a", "sess-a");
    t.disconnected = true;
    t.resubscribing = true;
    let mut shell = Shell::new(vec![rt], vec![t]);

    // A newer OpenSession(sess-b) completes before the stale resubscribe for sess-a.
    let _ = shell.apply_tab_rpc(
        1,
        RpcOutcome::Opened(Ok(OpenedSession {
            session_id: "sess-b".to_string(),
            snapshot: Box::new(snapshot("sess-b", 1, 1)),
            commands: Vec::new(),
            command_diagnostics: Vec::new(),
            models: Vec::new(),
            capabilities: Default::default(),
            read_only: false,
        })),
    );
    // An event for sess-b arrives while tab.resubscribing is still true.
    let _ = shell.handle_connection_event("conn-a", show_ui("sess-b", "req-b"));
    assert!(shell.tabs[0].resubscribing);
    assert!(shell.tabs[0].disconnected);
    assert!(shell.tabs[0].state.modals.is_empty());

    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "sess-a".to_string(),
        generation: 1,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("sess-a", 1, 1),
            replayed: false,
        }),
    });
    assert!(applied.changed);
    assert!(!shell.tabs[0].resubscribing);
    assert!(!shell.tabs[0].disconnected);
    assert!(shell.tabs[0].state.modals.has_extension_ui("req-b"));
}

#[tokio::test]
async fn same_session_switch_buffers_extension_ui_show_update_and_close_in_order() {
    let (client, _events, _peer) = connect_client().await;
    let mut t = tab(1, "conn-a", "sess-a");
    t.pending_switches = 1;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![t]);

    // Show arrives while a reload/switch for the same session is in flight.
    let routed = shell.handle_connection_event("conn-a", show_ui("sess-a", "req-keep"));
    assert!(routed.effects.is_empty());
    assert!(shell.tabs[0].state.modals.is_empty());

    // Reload finishes; buffered Show must apply after reload so it is not cancelled.
    let applied = shell
        .apply_tab_rpc(
            1,
            RpcOutcome::Reloaded {
                session_id: "sess-a".to_string(),
                result: Ok(SessionLoadResult {
                    snapshot: snapshot("sess-a", 1, 2),
                }),
            },
        )
        .expect("tab applied");
    assert!(applied.effects.iter().all(|effect| {
        !matches!(
            effect,
            crate::app::Effect::ExtensionUiResolve { request_id, .. } if request_id == "req-keep"
        )
    }));
    assert!(shell.tabs[0].state.modals.has_extension_ui("req-keep"));

    // Now test Show + Update + Close arriving during a switch.
    shell.tabs[0].pending_switches = 1;
    let _ = shell.handle_connection_event("conn-a", show_ui("sess-a", "req-ephemeral"));
    let _ = shell.handle_connection_event("conn-a", update_ui("req-ephemeral", "Updated"));
    let _ = shell.handle_connection_event("conn-a", close_ui("req-ephemeral"));
    assert!(shell.tabs[0].state.modals.has_extension_ui("req-keep"));
    assert!(!shell.tabs[0].state.modals.has_extension_ui("req-ephemeral"));

    let _ = shell.apply_tab_rpc(
        1,
        RpcOutcome::Reloaded {
            session_id: "sess-a".to_string(),
            result: Ok(SessionLoadResult {
                snapshot: snapshot("sess-a", 1, 3),
            }),
        },
    );
    assert!(!shell.tabs[0].state.modals.has_extension_ui("req-ephemeral"));
}

#[tokio::test]
async fn extension_ui_update_and_close_apply_after_switch_completes() {
    let (client, _events, _peer) = connect_client().await;
    let mut t = tab(1, "conn-a", "sess-a");
    t.pending_switches = 1;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![t]);

    // Show + Update arrive for target sess-b while switching from sess-a.
    let _ = shell.handle_connection_event("conn-a", show_ui("sess-b", "req-1"));
    let _ = shell.handle_connection_event("conn-a", update_ui("req-1", "Renamed"));

    let _ = shell.apply_tab_rpc(
        1,
        RpcOutcome::Opened(Ok(OpenedSession {
            session_id: "sess-b".to_string(),
            snapshot: Box::new(snapshot("sess-b", 1, 1)),
            commands: Vec::new(),
            command_diagnostics: Vec::new(),
            models: Vec::new(),
            capabilities: Default::default(),
            read_only: false,
        })),
    );

    match shell.tabs[0].state.modals.top() {
        Some(crate::app::Modal::ExtensionUi {
            request_id,
            document,
            ..
        }) => {
            assert_eq!(request_id, "req-1");
            assert_eq!(document.title.as_deref(), Some("Renamed"));
        }
        other => panic!("expected updated ExtensionUi modal, got {other:?}"),
    }
}

#[tokio::test]
async fn unsubscribe_outcome_does_not_install_watcher_for_reopened_tab() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", client)],
        vec![tab(1, "conn-a", "sess-a")],
    );

    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "sess-a".to_string(),
            is_watcher: false,
            wait_on_busy: true,
            cancel_pending: false,
            result: Err(busy_error()),
        },
        true,
    );
    assert!(!shell.has_watchers());
}

#[tokio::test]
async fn watcher_transient_retry_does_not_restore_cleared_cancel_pending() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], Vec::new());

    // Initial non-watcher unsubscribe fails with busy and cancel still pending.
    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "sess-a".to_string(),
            is_watcher: false,
            wait_on_busy: true,
            cancel_pending: true,
            result: Err(busy_error()),
        },
        true,
    );
    assert!(shell.has_watchers());

    // Fast-forward ticks so the watcher dispatches a retry with cancel = true.
    let mut tasks = Vec::new();
    for _ in 0..10 {
        tasks.extend(shell.due_watcher_tasks());
        if !tasks.is_empty() {
            break;
        }
    }
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].cancel);

    // AgentEnd arrives while retry is in flight, clearing cancel_pending.
    let _ = shell.handle_connection_event("conn-a", agent_end_event("sess-a", 1));

    // In-flight retry returns transient failure still reporting cancel_pending = true.
    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "sess-a".to_string(),
            is_watcher: true,
            wait_on_busy: true,
            cancel_pending: true,
            result: Err(transient_error()),
        },
        true,
    );

    // Next scheduled watcher task must NOT re-arm cancel = true.
    let mut next_tasks = Vec::new();
    for _ in 0..20 {
        next_tasks.extend(shell.due_watcher_tasks());
        if !next_tasks.is_empty() {
            break;
        }
    }
    assert_eq!(next_tasks.len(), 1);
    assert!(!next_tasks[0].cancel);

    let _ = json!({});
    let _ = Duration::from_secs(0);
}

#[tokio::test]
async fn transient_resubscribe_failure_removes_dead_client_from_client_map() {
    use std::collections::HashMap;
    use tokio::sync::RwLock;

    let (client, _events, _peer) = connect_client().await;
    let clients = RwLock::new(HashMap::from([("conn-a".to_string(), client.clone())]));
    let mut rt = runtime("conn-a", client);
    rt.resubscribing = true;
    rt.pending_resubscribes = 1;
    let mut t = tab(1, "conn-a", "sess-a");
    t.resubscribing = true;
    let mut shell = Shell::new(vec![rt], vec![t]);

    let applied = super::reconnect::apply_resubscribed_outcome(
        &mut shell,
        &clients,
        ResubscribeOutcome {
            connection_id: "conn-a".to_string(),
            tab_id: 1,
            session_id: "sess-a".to_string(),
            generation: 1,
            result: Err(transient_error()),
        },
    )
    .await;

    assert!(applied.restart_reconnect);
    assert!(!clients.read().await.contains_key("conn-a"));
}

#[tokio::test]
async fn orphan_open_after_tab_close_unsubscribes_unless_read_only_or_shown_elsewhere() {
    let (client, _events, _peer) = connect_client().await;
    let shell_empty = Shell::new(vec![runtime("conn-a", client.clone())], Vec::new());

    let task = shell_empty
        .orphan_open_unsubscribe("conn-a", "sess-orphan", false)
        .expect("interactive orphan open must unsubscribe");
    assert_eq!(task.connection_id, "conn-a");
    assert_eq!(task.session_id, "sess-orphan");
    assert!(task.wait_on_busy);
    assert!(!task.cancel);

    assert!(
        shell_empty
            .orphan_open_unsubscribe("conn-a", "sess-orphan", true)
            .is_none(),
        "cold read-only open never subscribed"
    );

    let shell_with_tab = Shell::new(
        vec![runtime("conn-a", client)],
        vec![tab(2, "conn-a", "sess-orphan")],
    );
    assert!(
        shell_with_tab
            .orphan_open_unsubscribe("conn-a", "sess-orphan", false)
            .is_none(),
        "session shown in another tab must stay subscribed"
    );
}

#[tokio::test]
async fn pending_open_extension_ui_show_then_close_does_not_resurrect_modal() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], Vec::new());

    shell.register_pending_open("conn-a", "sess-new");
    let _ = shell.handle_connection_event("conn-a", show_ui("sess-new", "req-ephemeral"));
    let _ = shell.handle_connection_event("conn-a", update_ui("req-ephemeral", "Updated"));
    let _ = shell.handle_connection_event("conn-a", close_ui("req-ephemeral"));

    let buffered = shell.take_pending_open("conn-a", "sess-new");
    let mut state = AppState::from_snapshot(&snapshot("sess-new", 1, 1));
    for notification in buffered {
        match notification {
            super::pending_open::PendingOpenNotification::Session(params) => {
                let _ = state.handle_session_event(&params);
            }
            super::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiShow(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiUpdate(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiClose(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiClose(params));
            }
        }
    }
    assert!(
        !state.modals.has_extension_ui("req-ephemeral"),
        "closed extension UI must not be resurrected when pending open buffer replays"
    );
    assert!(state.pending_extension_ui.is_empty());
}

#[tokio::test]
async fn pending_open_extension_ui_show_then_update_replays_updated_document() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], Vec::new());

    shell.register_pending_open("conn-a", "sess-new");
    let _ = shell.handle_connection_event("conn-a", show_ui("sess-new", "req-live"));
    let _ = shell.handle_connection_event("conn-a", update_ui("req-live", "Live Title"));

    let buffered = shell.take_pending_open("conn-a", "sess-new");
    let mut state = AppState::from_snapshot(&snapshot("sess-new", 1, 1));
    for notification in buffered {
        match notification {
            super::pending_open::PendingOpenNotification::Session(params) => {
                let _ = state.handle_session_event(&params);
            }
            super::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiShow(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiUpdate(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiClose(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiClose(params));
            }
        }
    }
    match state.modals.top() {
        Some(crate::app::Modal::ExtensionUi {
            request_id,
            document,
            ..
        }) => {
            assert_eq!(request_id, "req-live");
            assert_eq!(document.title.as_deref(), Some("Live Title"));
        }
        other => panic!("expected updated ExtensionUi modal, got {other:?}"),
    }
}

#[tokio::test]
async fn pending_open_snapshot_seeded_extension_ui_applies_update_and_close() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], Vec::new());

    // Update arriving with no buffered Show must still be retained and merged in place.
    shell.register_pending_open("conn-a", "sess-snap");
    let _ = shell.handle_connection_event("conn-a", update_ui("req-snap", "First Update"));
    let _ = shell.handle_connection_event("conn-a", update_ui("req-snap", "Second Update"));
    let buffered = shell.take_pending_open("conn-a", "sess-snap");
    assert_eq!(buffered.len(), 1);

    let mut snap = snapshot("sess-snap", 1, 1);
    snap.pending_extension_ui
        .push(loom_app_client::ExtensionUiShowParams {
            session_id: "sess-snap".to_string(),
            request_id: "req-snap".to_string(),
            extension: "ext-a".to_string(),
            generation: 1,
            document: ui_doc("Initial"),
        });
    let mut state = AppState::from_snapshot(&snap);
    for notification in buffered {
        match notification {
            super::pending_open::PendingOpenNotification::Session(params) => {
                let _ = state.handle_session_event(&params);
            }
            super::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiShow(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiUpdate(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiClose(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiClose(params));
            }
        }
    }
    match state.modals.top() {
        Some(crate::app::Modal::ExtensionUi {
            request_id,
            document,
            ..
        }) => {
            assert_eq!(request_id, "req-snap");
            assert_eq!(document.title.as_deref(), Some("Second Update"));
        }
        other => panic!("expected updated ExtensionUi modal, got {other:?}"),
    }

    // Close arriving with no buffered Show prunes buffered Update and replays Close.
    shell.register_pending_open("conn-a", "sess-snap-close");
    let _ = shell.handle_connection_event("conn-a", update_ui("req-snap-2", "Interim"));
    let _ = shell.handle_connection_event("conn-a", close_ui("req-snap-2"));
    let buffered_close = shell.take_pending_open("conn-a", "sess-snap-close");
    assert_eq!(buffered_close.len(), 1);
    assert!(matches!(
        buffered_close[0],
        super::pending_open::PendingOpenNotification::ExtensionUiClose(_)
    ));

    let mut snap2 = snapshot("sess-snap-close", 1, 1);
    snap2
        .pending_extension_ui
        .push(loom_app_client::ExtensionUiShowParams {
            session_id: "sess-snap-close".to_string(),
            request_id: "req-snap-2".to_string(),
            extension: "ext-a".to_string(),
            generation: 1,
            document: ui_doc("Initial"),
        });
    let mut state2 = AppState::from_snapshot(&snap2);
    assert!(state2.modals.has_extension_ui("req-snap-2"));
    for notification in buffered_close {
        match notification {
            super::pending_open::PendingOpenNotification::Session(params) => {
                let _ = state2.handle_session_event(&params);
            }
            super::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                let _ = state2.handle_client_event(ClientEvent::ExtensionUiShow(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                let _ = state2.handle_client_event(ClientEvent::ExtensionUiUpdate(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiClose(params) => {
                let _ = state2.handle_client_event(ClientEvent::ExtensionUiClose(params));
            }
        }
    }
    assert!(!state2.modals.has_extension_ui("req-snap-2"));
    assert!(state2.pending_extension_ui.is_empty());
}

#[tokio::test]
async fn pending_open_show_and_close_still_closes_snapshot_seeded_modal() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], Vec::new());

    shell.register_pending_open("conn-a", "sess-both");
    let _ = shell.handle_connection_event("conn-a", show_ui("sess-both", "req-both"));
    let _ = shell.handle_connection_event("conn-a", update_ui("req-both", "Updated"));
    let _ = shell.handle_connection_event("conn-a", close_ui("req-both"));
    // Duplicate close stays deduplicated.
    let _ = shell.handle_connection_event("conn-a", close_ui("req-both"));

    let buffered = shell.take_pending_open("conn-a", "sess-both");
    assert_eq!(buffered.len(), 1);
    assert!(matches!(
        buffered[0],
        super::pending_open::PendingOpenNotification::ExtensionUiClose(_)
    ));

    let mut snap = snapshot("sess-both", 1, 1);
    snap.pending_extension_ui
        .push(loom_app_client::ExtensionUiShowParams {
            session_id: "sess-both".to_string(),
            request_id: "req-both".to_string(),
            extension: "ext-a".to_string(),
            generation: 1,
            document: ui_doc("Seeded"),
        });
    let mut state = AppState::from_snapshot(&snap);
    assert!(state.modals.has_extension_ui("req-both"));
    for notification in buffered {
        match notification {
            super::pending_open::PendingOpenNotification::Session(params) => {
                let _ = state.handle_session_event(&params);
            }
            super::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiShow(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiUpdate(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiClose(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiClose(params));
            }
        }
    }
    assert!(
        !state.modals.has_extension_ui("req-both"),
        "snapshot-seeded modal must still close even when Show was also buffered"
    );
    assert!(state.pending_extension_ui.is_empty());
}

#[tokio::test]
async fn pending_open_extension_ui_close_survives_full_session_event_burst() {
    let (client, _events, _peer) = connect_client().await;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], Vec::new());

    shell.register_pending_open("conn-a", "sess-burst");
    for seq in 1..=1024 {
        let _ = shell.handle_connection_event("conn-a", agent_end_event("sess-burst", seq));
    }
    let _ = shell.handle_connection_event("conn-a", close_ui("req-burst"));

    let buffered = shell.take_pending_open("conn-a", "sess-burst");
    assert_eq!(buffered.len(), 1024);
    assert!(buffered.iter().any(|ev| matches!(
        ev,
        super::pending_open::PendingOpenNotification::ExtensionUiClose(close)
            if close.request_id == "req-burst"
    )));

    let mut snap = snapshot("sess-burst", 1, 1);
    snap.pending_extension_ui
        .push(loom_app_client::ExtensionUiShowParams {
            session_id: "sess-burst".to_string(),
            request_id: "req-burst".to_string(),
            extension: "ext-a".to_string(),
            generation: 1,
            document: ui_doc("Seeded"),
        });
    let mut state = AppState::from_snapshot(&snap);
    assert!(state.modals.has_extension_ui("req-burst"));
    for notification in buffered {
        match notification {
            super::pending_open::PendingOpenNotification::Session(params) => {
                let _ = state.handle_session_event(&params);
            }
            super::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiShow(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiUpdate(params));
            }
            super::pending_open::PendingOpenNotification::ExtensionUiClose(params) => {
                let _ = state.handle_client_event(ClientEvent::ExtensionUiClose(params));
            }
        }
    }
    assert!(
        !state.modals.has_extension_ui("req-burst"),
        "ExtensionUiClose must evict oldest Session event rather than drop on full buffer"
    );
    assert!(state.pending_extension_ui.is_empty());
}
