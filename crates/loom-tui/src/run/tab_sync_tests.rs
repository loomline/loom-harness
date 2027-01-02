use std::collections::VecDeque;
use std::time::Duration;

use loom_app_client::{
    AppClient, ClientError, ClientEvent, EventStream, ExtensionUiShowParams, Message, SessionEvent,
    SessionEventParams, SessionInfo, SessionLoadResult, SessionStatus, SessionSubscribeResult,
    Snapshot, UiDocument, UiNode,
};

use crate::app::{AppState, Effect, OpenedSession, RpcOutcome};

use super::reconnect::{ReconnectBackoff, ResubscribeOutcome};
use super::shell::{ConnectionRuntime, Shell, Tab};
use super::tab_sync::TAB_EVENT_BUFFER_CAPACITY;
use super::tests::{Peer, connect_pair};

fn snapshot(session_id: &str, seq: u64) -> Snapshot {
    Snapshot {
        session_id: session_id.to_string(),
        log_epoch: 1,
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

fn tab(id: u64, session_id: &str) -> Tab {
    Tab {
        id,
        connection_id: "conn-a".to_string(),
        state: AppState::from_snapshot(&snapshot(session_id, 0)).with_workspace("/work"),
        unread: false,
        errored: false,
        disconnected: false,
        resubscribing: false,
        pending_switches: 0,
        buffered_events: Default::default(),
        copy_requests: VecDeque::new(),
    }
}

fn runtime(client: AppClient) -> ConnectionRuntime {
    ConnectionRuntime {
        id: "conn-a".to_string(),
        label: "conn-a".to_string(),
        workspace: Some("/work".to_string()),
        client,
        connected: true,
        reconnect: None,
        reconnect_backoff: ReconnectBackoff {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(5),
        },
        reconnecting: false,
        resubscribing: false,
        pending_resubscribes: 0,
        generation: 0,
    }
}

/// Shell over one live test connection; the returned stream and peer keep the
/// connection open for the test's duration.
async fn shell_with(tabs: Vec<Tab>) -> (Shell, AppClient, (EventStream, Peer)) {
    let (client, events, peer) = connect_pair().await;
    let shell = Shell::new(vec![runtime(client.clone())], tabs);
    (shell, client, (events, peer))
}

fn message(session_id: &str, seq: u64, text: &str) -> ClientEvent {
    ClientEvent::Session(SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("evt-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        execution: None,
        frame: None,
        event: SessionEvent::MessageEnd {
            message_id: format!("m-{seq}"),
            message: Message::assistant_text(text),
            context: None,
        },
    })
}

fn opened(session_id: &str, seq: u64) -> RpcOutcome {
    RpcOutcome::Opened(Ok(OpenedSession {
        session_id: session_id.to_string(),
        snapshot: Box::new(snapshot(session_id, seq)),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: Default::default(),
        read_only: false,
    }))
}

fn reloaded(session_id: &str, seq: u64) -> RpcOutcome {
    RpcOutcome::Reloaded {
        session_id: session_id.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snapshot(session_id, seq),
        }),
    }
}

fn extension_ui_show(session_id: &str, request_id: &str) -> ClientEvent {
    ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: session_id.to_string(),
        request_id: request_id.to_string(),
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
    })
}

fn cell_count(shell: &Shell) -> usize {
    shell.tabs[0].state.transcript.cells().len()
}

#[tokio::test]
async fn buffered_events_replay_only_after_the_last_pending_switch() {
    let (mut shell, _client, _io) = shell_with(vec![tab(1, "s1")]).await;
    shell.tabs[0].pending_switches = 2;
    shell.handle_connection_event("conn-a", message("s1", 1, "first"));
    shell.handle_connection_event("conn-a", message("s1", 2, "second"));
    assert_eq!(shell.tabs[0].buffered_events.len(), 2);

    let applied = shell.apply_tab_rpc(1, reloaded("s1", 0)).expect("tab");
    assert!(
        applied
            .effects
            .iter()
            .all(|effect| *effect != Effect::ResyncTranscript)
    );
    assert_eq!(shell.tabs[0].pending_switches, 1);
    assert_eq!(
        shell.tabs[0].buffered_events.len(),
        2,
        "a switch is still outstanding"
    );
    assert_eq!(cell_count(&shell), 0);

    shell.apply_tab_rpc(1, reloaded("s1", 0)).expect("tab");
    assert_eq!(shell.tabs[0].pending_switches, 0);
    assert!(shell.tabs[0].buffered_events.is_empty());
    assert_eq!(cell_count(&shell), 2);
}

#[tokio::test]
async fn overflowing_buffer_is_bounded_and_forces_one_resync() {
    let (mut shell, _client, _io) = shell_with(vec![tab(1, "s1")]).await;
    shell.tabs[0].pending_switches = 1;
    for seq in 1..=(TAB_EVENT_BUFFER_CAPACITY as u64 + 50) {
        shell.handle_connection_event("conn-a", message("s1", seq, "streamed"));
    }
    assert!(shell.tabs[0].buffered_events.len() <= TAB_EVENT_BUFFER_CAPACITY);
    assert!(shell.tabs[0].buffered_events.overflowed());

    let applied = shell
        .apply_tab_rpc(1, RpcOutcome::Opened(Err(ClientError::Disconnected)))
        .expect("tab");
    let resyncs = applied
        .effects
        .iter()
        .filter(|effect| **effect == Effect::ResyncTranscript)
        .count();
    assert_eq!(resyncs, 1, "{:?}", applied.effects);
    assert!(shell.tabs[0].buffered_events.is_empty());
}

#[tokio::test]
async fn failed_switch_queued_before_disconnect_releases_buffering_after_reconnect() {
    let (mut shell, client, _io) = shell_with(vec![tab(1, "s1")]).await;
    // A switch is queued, then the connection drops before it runs.
    shell.tabs[0].pending_switches = 1;
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let requests = shell
        .attach_reconnected("conn-a", client)
        .expect("reconnected");
    assert_eq!(requests.len(), 1);
    shell.handle_connection_event("conn-a", message("s2", 1, "target event"));
    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "s1".to_string(),
        generation: requests[0].generation,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("s1", 0),
            replayed: false,
        }),
    });
    assert!(applied.changed);
    assert_eq!(
        shell.tabs[0].buffered_events.len(),
        1,
        "events stay buffered while the queued switch is outstanding"
    );

    // The queued switch fails because its client is gone; accounting ends.
    shell
        .apply_tab_rpc(1, RpcOutcome::Opened(Err(ClientError::Disconnected)))
        .expect("tab");
    assert_eq!(shell.tabs[0].pending_switches, 0);
    shell.handle_connection_event("conn-a", message("s1", 1, "live again"));
    assert!(shell.tabs[0].buffered_events.is_empty());
    assert_eq!(cell_count(&shell), 2, "error notice + live event");
}

#[tokio::test]
async fn switching_session_unsubscribes_previous_session_unless_still_shown() {
    let (mut shell, _client, _io) =
        shell_with(vec![tab(1, "s1"), tab(2, "s2"), tab(3, "s2")]).await;

    shell.tabs[0].pending_switches = 1;
    let applied = shell.apply_tab_rpc(1, opened("s3", 0)).expect("tab");
    let task = applied.unsubscribe.expect("previous session unsubscribed");
    assert_eq!(
        (task.connection_id.as_str(), task.session_id.as_str()),
        ("conn-a", "s1")
    );
    assert!(task.wait_on_busy && !task.cancel && !task.is_watcher);

    // Another tab still shows s2.
    shell.tabs[1].pending_switches = 1;
    let applied = shell.apply_tab_rpc(2, opened("s4", 0)).expect("tab");
    assert!(applied.unsubscribe.is_none());

    // Re-opening the same session and failed switches keep the subscription.
    shell.tabs[2].pending_switches = 1;
    let applied = shell.apply_tab_rpc(3, opened("s2", 0)).expect("tab");
    assert!(applied.unsubscribe.is_none());
    shell.tabs[2].pending_switches = 1;
    let applied = shell
        .apply_tab_rpc(3, RpcOutcome::Opened(Err(ClientError::Disconnected)))
        .expect("tab");
    assert!(applied.unsubscribe.is_none());
}

#[tokio::test]
async fn extension_ui_show_for_switch_target_is_shown_after_switch() {
    let (mut shell, _client, _io) = shell_with(vec![tab(1, "s1")]).await;
    shell.tabs[0].pending_switches = 1;
    shell.handle_connection_event("conn-a", extension_ui_show("s2", "req-1"));
    assert_eq!(shell.tabs[0].buffered_events.len(), 1);

    shell.apply_tab_rpc(1, opened("s2", 0)).expect("tab");
    assert!(
        shell.tabs[0]
            .state
            .pending_extension_ui
            .contains_key("req-1"),
        "extension UI request for the switch target must not be dropped"
    );

    // A request for a session the tab did not switch to is not shown.
    shell.tabs[0].pending_switches = 1;
    shell.handle_connection_event("conn-a", extension_ui_show("s-other", "req-2"));
    shell.apply_tab_rpc(1, opened("s3", 0)).expect("tab");
    assert!(
        !shell.tabs[0]
            .state
            .pending_extension_ui
            .contains_key("req-2")
    );
}
