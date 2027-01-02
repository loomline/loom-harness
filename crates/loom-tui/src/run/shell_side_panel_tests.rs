use std::collections::VecDeque;

use loom_app_client::Message;
use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, EventStream, SessionEvent, SessionEventParams,
    SessionHistoryResult, SessionInfo, SessionStatus, Snapshot, SnapshotMessage, connect_stream,
};
use tokio::io::DuplexStream;

use crate::app::AppState;
use crate::{RenderOptions, RpcOutcome, SidePanelStatus, SubagentSidePanel, Theme, Transcript};

use super::shell::{ConnectionRuntime, Shell, Tab};

async fn connect_client() -> (AppClient, EventStream, DuplexStream) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, peer_io)
}

fn snapshot(session_id: &str) -> Snapshot {
    Snapshot {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq: 0,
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
        messages: vec![SnapshotMessage {
            entry_id: Some("u1".to_string()),
            message: Message::user(format!("parent prompt {session_id}")),
        }],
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

fn runtime(id: &str, client: AppClient) -> ConnectionRuntime {
    ConnectionRuntime {
        id: id.to_string(),
        label: id.to_string(),
        workspace: Some(format!("/work/{id}")),
        client,
        connected: true,
        reconnect: None,
        reconnect_backoff: super::reconnect::ReconnectBackoff::default(),
        reconnecting: false,
        resubscribing: false,
        pending_resubscribes: 0,
        generation: 0,
    }
}

fn tab(id: u64, connection_id: &str, session_id: &str) -> Tab {
    Tab {
        id,
        connection_id: connection_id.to_string(),
        state: AppState::from_snapshot(&snapshot(session_id))
            .with_workspace(format!("/work/{connection_id}")),
        unread: false,
        errored: false,
        disconnected: false,
        resubscribing: false,
        pending_switches: 0,
        buffered_events: Default::default(),
        copy_requests: VecDeque::new(),
    }
}

fn panel_messages(marker: &str) -> Vec<SnapshotMessage> {
    vec![SnapshotMessage {
        entry_id: None,
        message: Message::assistant_text(format!("history {marker}")),
    }]
}

fn attach_panel(tab: &mut Tab, child_session_id: &str, status: SidePanelStatus, marker: &str) {
    tab.state.side_panel = Some(SubagentSidePanel {
        session_id: child_session_id.to_string(),
        status,
        transcript: Transcript::from_snapshot_messages(&panel_messages(marker)),
        applied_seq: None,
        buffered_events: Vec::new(),
        load_id: 0,
    });
}

fn params(session_id: &str, seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("evt-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        execution: None,
        frame: None,
        event,
    }
}

fn assistant_end(session_id: &str, seq: u64, text: &str) -> ClientEvent {
    ClientEvent::Session(params(
        session_id,
        seq,
        SessionEvent::MessageEnd {
            message_id: format!("m-{seq}"),
            message: Message::assistant_text(text),
            context: None,
        },
    ))
}

fn child_panel_cells(shell: &Shell, index: usize) -> usize {
    shell.tabs[index]
        .state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .cells()
        .len()
}

#[tokio::test]
async fn unmatched_child_event_routes_to_matching_panel_without_touching_parent() {
    let (client_a, _events_a, _peer_a) = connect_client().await;
    let (client_b, _events_b, _peer_b) = connect_client().await;
    let mut active = tab(1, "conn-a", "s-active");
    let mut parent = tab(2, "conn-a", "s-parent");
    attach_panel(&mut parent, "child-1", SidePanelStatus::Ready, "initial");
    let shell_tab = tab(3, "conn-b", "s-other");
    let parent_effect_cells = parent.state.transcript.cells().len();
    let active_cells = active.state.transcript.cells().len();
    active.unread = false;
    let mut shell = Shell::new(
        vec![runtime("conn-a", client_a), runtime("conn-b", client_b)],
        vec![active, parent, shell_tab],
    );
    assert_eq!(shell.active, 0);
    assert!(shell.tabs[1].state.is_background());

    let routed = shell.handle_connection_event("conn-a", assistant_end("child-1", 1, "live child"));
    assert!(routed.changed);
    assert!(routed.effects.is_empty());
    assert!(routed.unsubscribe_tasks.is_empty());
    assert!(
        !shell.tabs[1].unread,
        "child panel update must not mark unread"
    );
    assert!(!shell.tabs[0].unread);
    assert_eq!(shell.tabs[0].state.transcript.cells().len(), active_cells);
    assert_eq!(
        shell.tabs[1].state.transcript.cells().len(),
        parent_effect_cells
    );
    assert_eq!(child_panel_cells(&shell, 1), 2);
    let panel_text = {
        let panel = shell.tabs[1].state.side_panel.as_mut().expect("panel");
        let lines =
            panel
                .transcript
                .render_visible(80, 100, &Theme::dark(), RenderOptions::default());
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(panel_text.contains("live child"), "{panel_text}");
    assert!(!shell.tabs[1].state.running);

    // An idle child event routed to an open panel does not create an
    // unsubscribe watcher or an unsubscribe task.
    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "child-1",
            2,
            SessionEvent::AgentEnd {
                reason: loom_app_client::AgentEndReason::Completed,
            },
        )),
    );
    assert!(routed.unsubscribe_tasks.is_empty());
    assert!(!shell.tabs[1].unread);

    // Connection mismatch and closed panels drop the child event.
    let routed = shell.handle_connection_event("conn-b", assistant_end("child-1", 3, "wrong conn"));
    assert!(!routed.changed);
    assert_eq!(child_panel_cells(&shell, 1), 2);

    let (closed_client, _closed_events, _closed_peer) = connect_client().await;
    let mut closed = Shell::new(
        vec![runtime("conn-a", closed_client)],
        vec![tab(1, "conn-a", "s-parent")],
    );
    let routed = closed.handle_connection_event("conn-a", assistant_end("child-1", 4, "no panel"));
    assert!(!routed.changed);
    assert!(routed.unsubscribe_tasks.is_empty());
    assert!(!closed.tabs[0].unread);
}

#[tokio::test]
async fn child_event_buffers_while_loading_and_is_ignored_when_error_or_wrong_session() {
    let (client, _events, _peer) = connect_client().await;
    let mut loading = tab(1, "conn-a", "s-parent");
    attach_panel(&mut loading, "child-1", SidePanelStatus::Loading, "loading");
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![loading]);
    let parent_cells = shell.tabs[0].state.transcript.cells().len();

    // Wrong child sessions are not buffered while loading.
    let routed =
        shell.handle_connection_event("conn-a", assistant_end("child-other", 1, "wrong child"));
    assert!(!routed.changed);
    let routed = shell.handle_connection_event("conn-a", assistant_end("child-1", 2, "too early"));
    assert!(!routed.changed);
    assert_eq!(child_panel_cells(&shell, 0), 1);

    // The buffered event is applied after the history page arrives.
    shell.tabs[0]
        .state
        .apply_rpc(RpcOutcome::ChildSessionHistory {
            session_id: "child-1".to_string(),
            load_id: 0,
            result: Ok(SessionHistoryResult {
                session_id: "child-1".to_string(),
                leaf: None,
                messages: panel_messages("loaded"),
                next_cursor: None,
                child_event_cursor: None,
            }),
        });
    assert_eq!(child_panel_cells(&shell, 0), 2);
    {
        let panel = shell.tabs[0].state.side_panel.as_mut().expect("panel");
        let text = panel
            .transcript
            .render_visible(80, 100, &Theme::dark(), RenderOptions::default())
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("history loaded"), "{text}");
        assert!(text.contains("too early"), "{text}");
        assert!(!text.contains("wrong child"), "{text}");
    }
    assert_eq!(shell.tabs[0].state.transcript.cells().len(), parent_cells);

    shell.tabs[0]
        .state
        .side_panel
        .as_mut()
        .expect("panel")
        .status = SidePanelStatus::Error("failed".to_string());
    let routed =
        shell.handle_connection_event("conn-a", assistant_end("child-1", 3, "after error"));
    assert!(!routed.changed);
    assert_eq!(child_panel_cells(&shell, 0), 2);

    shell.tabs[0]
        .state
        .side_panel
        .as_mut()
        .expect("panel")
        .status = SidePanelStatus::Ready;
    let routed =
        shell.handle_connection_event("conn-a", assistant_end("child-other", 4, "wrong session"));
    assert!(!routed.changed);
    assert_eq!(child_panel_cells(&shell, 0), 2);
    assert!(!shell.tabs[0].unread);
}

#[tokio::test]
async fn switching_tabs_preserves_each_tabs_side_panel_state() {
    let (client, _events, _peer) = connect_client().await;
    let mut first = tab(1, "conn-a", "s-one");
    attach_panel(&mut first, "child-a", SidePanelStatus::Ready, "A");
    let mut second = tab(2, "conn-a", "s-two");
    attach_panel(
        &mut second,
        "child-b",
        SidePanelStatus::Error("bad".to_string()),
        "B",
    );
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![first, second]);

    assert!(shell.set_active(1));
    assert_eq!(
        shell.tabs[0]
            .state
            .side_panel
            .as_ref()
            .expect("first panel")
            .session_id,
        "child-a"
    );
    assert_eq!(
        shell.tabs[1]
            .state
            .side_panel
            .as_ref()
            .expect("second panel")
            .session_id,
        "child-b"
    );
    assert!(matches!(
        shell.tabs[1]
            .state
            .side_panel
            .as_ref()
            .expect("panel")
            .status,
        SidePanelStatus::Error(_)
    ));

    // Live event for the first tab's child still routes there while the second
    // tab is active, and switching back retains both panel transcripts.
    let routed = shell.handle_connection_event("conn-a", assistant_end("child-a", 1, "live A"));
    assert!(routed.changed);
    assert_eq!(child_panel_cells(&shell, 0), 2);
    assert_eq!(child_panel_cells(&shell, 1), 1);
    assert!(!shell.tabs[0].unread);
    assert!(!shell.tabs[1].unread);

    assert!(shell.set_active(0));
    assert_eq!(child_panel_cells(&shell, 0), 2);
    assert_eq!(child_panel_cells(&shell, 1), 1);
}

#[tokio::test]
async fn child_event_delivers_to_all_side_panels_pending_switches_and_pending_open_buffers() {
    let (client, _events, _peer) = connect_client().await;
    let mut panel_tab_a = tab(1, "conn-a", "s-parent-a");
    attach_panel(&mut panel_tab_a, "child-1", SidePanelStatus::Ready, "A");
    let mut panel_tab_b = tab(2, "conn-a", "s-parent-b");
    attach_panel(&mut panel_tab_b, "child-1", SidePanelStatus::Ready, "B");
    let mut switching = tab(3, "conn-a", "s-old");
    switching.pending_switches = 1;

    let mut shell = Shell::new(
        vec![runtime("conn-a", client)],
        vec![panel_tab_a, panel_tab_b, switching],
    );
    shell.register_pending_open("conn-a", "child-1");

    let routed = shell.handle_connection_event("conn-a", assistant_end("child-1", 1, "shared"));
    assert!(routed.changed);
    assert_eq!(child_panel_cells(&shell, 0), 2);
    assert_eq!(child_panel_cells(&shell, 1), 2);
    assert!(!shell.tabs[0].unread);
    assert!(!shell.tabs[1].unread);
    assert_eq!(shell.tabs[2].buffered_events.len(), 1);

    let pending_open = shell.take_pending_open("conn-a", "child-1");
    assert_eq!(pending_open.len(), 1);
}
