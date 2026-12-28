use std::collections::VecDeque;
use std::time::Duration;

use loom_app_client::{AgentEndReason, Message, Role};
use loom_app_client::{
    AppClient, ClientConfig, ClientError, ClientEvent, EventStream, InteractionKind,
    PendingInteraction, RpcError, SessionEvent, SessionEventParams, SessionInfo, SessionStatus,
    SessionUnsubscribeResult, Snapshot, connect_stream, error_codes,
};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::timeout;

use crate::app::AppState;

use super::shell::{
    ConnectionRuntime, Shell, Tab, UnsubscribeOutcome, UnsubscribeTask, execute_unsubscribe,
    is_invalid_state,
};

struct Peer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    fn new(stream: DuplexStream) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    async fn read_line(&mut self) -> Option<Value> {
        let frame = read_frame(&mut self.reader, 4 * 1024 * 1024)
            .await
            .expect("frame read")?;
        let line = parse_frame_bytes(&frame).expect("utf8 frame");
        Some(serde_json::from_str(line).expect("json frame"))
    }

    async fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).expect("serialize frame");
        write_frame(&mut self.writer, &line)
            .await
            .expect("write frame");
    }
}

async fn connect_pair() -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, Peer::new(peer_io))
}

fn snapshot(session_id: &str, name: Option<&str>) -> Snapshot {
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
        info: {
            let mut info = SessionInfo::default();
            info.name = name.map(str::to_string);
            info
        },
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

fn tab(id: u64, connection_id: &str, session_id: &str, name: Option<&str>) -> Tab {
    let state = AppState::from_snapshot(&snapshot(session_id, name))
        .with_workspace(format!("/work/{connection_id}"));
    Tab {
        id,
        connection_id: connection_id.to_string(),
        state,
        unread: false,
        errored: false,
        disconnected: false,
        resubscribing: false,
        pending_switches: 0,
        buffered_events: Default::default(),
        copy_requests: VecDeque::new(),
    }
}

fn runtime(id: &str, label: &str, client: AppClient) -> ConnectionRuntime {
    ConnectionRuntime {
        id: id.to_string(),
        label: label.to_string(),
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

fn session_client_event(session_id: &str, seq: u64, event: SessionEvent) -> ClientEvent {
    ClientEvent::Session(params(session_id, seq, event))
}

fn approval_pending(session_id: &str, seq: u64, interaction_id: &str) -> ClientEvent {
    let interaction = PendingInteraction::new(
        interaction_id,
        InteractionKind::ToolApproval {
            call_id: "call-1".to_string(),
            tool_name: "demo_tool".to_string(),
            arguments: json!({"action": "run"}),
            reason: None,
            annotations: Default::default(),
        },
    );
    session_client_event(
        session_id,
        seq,
        SessionEvent::InteractionPending { interaction },
    )
}

fn busy_error() -> ClientError {
    ClientError::Rpc(RpcError::new(error_codes::INVALID_STATE, "session busy"))
}

fn busy_outcome(
    connection_id: &str,
    session_id: &str,
    is_watcher: bool,
    wait_on_busy: bool,
) -> UnsubscribeOutcome {
    UnsubscribeOutcome {
        connection_id: connection_id.to_string(),
        session_id: session_id.to_string(),
        is_watcher,
        wait_on_busy,
        cancel_pending: false,
        result: Err(busy_error()),
    }
}

fn success_outcome(
    connection_id: &str,
    session_id: &str,
    is_watcher: bool,
    wait_on_busy: bool,
) -> UnsubscribeOutcome {
    UnsubscribeOutcome {
        connection_id: connection_id.to_string(),
        session_id: session_id.to_string(),
        is_watcher,
        wait_on_busy,
        cancel_pending: false,
        result: Ok(SessionUnsubscribeResult {
            session_id: session_id.to_string(),
            unsubscribed: true,
        }),
    }
}

#[tokio::test]
async fn shell_single_tab_has_no_tab_bar() {
    let (client, _events, _peer) = connect_pair().await;
    let shell = Shell::new(
        vec![runtime("conn-a", "local", client)],
        vec![tab(1, "conn-a", "s1", Some("main"))],
    );
    assert_eq!(shell.tabs.len(), 1);
    assert!(shell.active_tab().unwrap().state.tab_bar().is_none());
    assert!(!shell.active_tab().unwrap().state.is_background());
}

#[tokio::test]
async fn shell_routes_events_per_connection_and_tracks_background_unread() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let (client_b, _events_b, _peer_b) = connect_pair().await;
    let mut shell = Shell::new(
        vec![
            runtime("conn-a", "local", client_a),
            runtime("conn-b", "remote", client_b),
        ],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-b", "s-b", Some("beta")),
        ],
    );
    assert_eq!(shell.active, 0);
    assert!(!shell.tabs[0].state.is_background());
    assert!(shell.tabs[1].state.is_background());

    // A background event updates only its own tab and marks it unread.
    let routed = shell.handle_connection_event("conn-b", approval_pending("s-b", 1, "approval-bg"));
    assert!(routed.changed);
    assert!(routed.unsubscribe_tasks.is_empty());
    assert!(shell.tabs[1].unread);
    assert_eq!(shell.tabs[1].state.modals.len(), 1);
    assert!(shell.tabs[0].state.modals.is_empty());
    assert!(!shell.tabs[0].unread);

    // A message event on the active connection updates its transcript only.
    let routed = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            1,
            SessionEvent::MessageStart {
                message_id: "m1".to_string(),
                role: Role::Assistant,
                turn_id: "t1".to_string(),
            },
        ),
    );
    assert!(routed.changed);
    shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            2,
            SessionEvent::MessageEnd {
                message_id: "m1".to_string(),
                message: Message::assistant_text("hello"),
                context: None,
            },
        ),
    );
    assert!(!shell.tabs[0].state.transcript.cells().is_empty());
    assert_eq!(shell.tabs[1].state.transcript.cells().len(), 0);
    assert!(!shell.tabs[0].unread);
    assert!(shell.tabs[1].unread);

    // Every tab shares the tab bar snapshot with the unread marker.
    let bar = shell.tabs[0].state.tab_bar().expect("tab bar").clone();
    assert_eq!(bar.tabs.len(), 2);
    assert_eq!(bar.tabs[0].label, "alpha");
    assert_eq!(bar.tabs[0].connection_label, "local");
    assert!(bar.tabs[0].active);
    assert!(!bar.tabs[0].unread);
    assert_eq!(bar.tabs[1].label, "beta");
    assert_eq!(bar.tabs[1].connection_label, "remote");
    assert!(!bar.tabs[1].active);
    assert!(bar.tabs[1].unread);
    assert_eq!(shell.tabs[1].state.tab_bar(), Some(&bar));

    // Independent composer state per tab.
    shell.tabs[0].state.composer.set_text("alpha draft");
    assert_eq!(shell.tabs[1].state.composer.expanded_text(), "");

    // Switching tabs clears unread and swaps background flags without any
    // unsubscribe work.
    assert!(shell.set_active(1));
    assert!(!shell.tabs[1].unread);
    assert_eq!(shell.active, 1);
    assert!(shell.tabs[0].state.is_background());
    assert!(!shell.tabs[1].state.is_background());
    assert!(!shell.has_watchers());
    let bar = shell.tabs[1].state.tab_bar().expect("tab bar");
    assert!(bar.tabs[1].active);
    assert!(!bar.tabs[1].unread);
}

#[tokio::test]
async fn shell_pending_switch_buffers_events_without_dropping_target_events() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", "local", client_a)],
        vec![tab(1, "conn-a", "s-old", None)],
    );
    shell.tabs[0].pending_switches = 1;

    // An event for the target session buffers while the open is in flight.
    shell.handle_connection_event(
        "conn-a",
        session_client_event("s-new", 1, SessionEvent::AgentStart),
    );
    assert_eq!(shell.tabs[0].buffered_events.len(), 1);

    // A late event for the outgoing session also buffers and must not drop the
    // already buffered target event.
    shell.handle_connection_event(
        "conn-a",
        session_client_event("s-old", 2, SessionEvent::AgentStart),
    );
    assert_eq!(shell.tabs[0].buffered_events.len(), 2);
}

#[tokio::test]
async fn shell_next_and_previous_tab_wrap() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let (client_b, _events_b, _peer_b) = connect_pair().await;
    let mut shell = Shell::new(
        vec![
            runtime("conn-a", "local", client_a),
            runtime("conn-b", "remote", client_b),
        ],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-b", "s-b", Some("beta")),
        ],
    );
    assert!(shell.next_tab());
    assert_eq!(shell.active, 1);
    assert!(shell.next_tab());
    assert_eq!(shell.active, 0);
    assert!(shell.previous_tab());
    assert_eq!(shell.active, 1);
}

#[tokio::test]
async fn shell_focus_session_focuses_existing_tab_without_duplicates() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let (client_b, _events_b, _peer_b) = connect_pair().await;
    let mut shell = Shell::new(
        vec![
            runtime("conn-a", "local", client_a),
            runtime("conn-b", "remote", client_b),
        ],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-b", "s-b", Some("beta")),
        ],
    );
    assert!(shell.focus_session("conn-b", "s-b"));
    assert_eq!(shell.active, 1);
    assert_eq!(shell.tabs.len(), 2);
    assert!(!shell.focus_session("conn-a", "s-b"));
    assert!(!shell.focus_session("conn-a", "missing"));
}

#[tokio::test]
async fn shell_leave_running_watcher_unsubscribes_when_session_becomes_idle() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let (client_b, _events_b, _peer_b) = connect_pair().await;
    let mut shell = Shell::new(
        vec![
            runtime("conn-a", "local", client_a),
            runtime("conn-b", "remote", client_b),
        ],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-a", "s-b", Some("beta")),
            tab(3, "conn-b", "s-c", Some("gamma")),
        ],
    );
    let removed = shell.remove_tab(1).expect("removed tab");
    assert_eq!(removed.state.session_id, "s-a");
    assert_eq!(shell.tabs.len(), 2);

    // Leave-running close attempt hits invalid_state, then watches while
    // another tab keeps the shell alive.
    shell.apply_unsubscribe_outcome(busy_outcome("conn-a", "s-a", false, false), true);
    assert!(shell.has_watchers());

    // Non-idle events do not trigger the watcher; idle does.
    let routed = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            1,
            SessionEvent::TurnStart {
                turn_id: "t1".to_string(),
                index: 0,
            },
        ),
    );
    assert!(routed.unsubscribe_tasks.is_empty());
    let routed = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            2,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        ),
    );
    assert_eq!(routed.unsubscribe_tasks.len(), 1);
    let task = &routed.unsubscribe_tasks[0];
    assert!(task.is_watcher);
    assert_eq!(task.connection_id, "conn-a");
    assert_eq!(task.session_id, "s-a");

    // In-flight watcher does not spawn another task for an idle event, but
    // remembers it so a busy outcome retries immediately.
    let routed = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            3,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        ),
    );
    assert!(routed.unsubscribe_tasks.is_empty());
    shell.apply_unsubscribe_outcome(busy_outcome("conn-a", "s-a", true, true), true);
    assert!(shell.has_watchers());
    let due = shell.due_watcher_tasks();
    assert_eq!(due.len(), 1);
    assert!(due[0].is_watcher);

    // A busy outcome without a missed idle event waits for the next idle
    // event instead of polling every tick.
    shell.apply_unsubscribe_outcome(busy_outcome("conn-a", "s-a", true, true), true);
    assert!(shell.due_watcher_tasks().is_empty());
    let routed = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            4,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        ),
    );
    assert_eq!(routed.unsubscribe_tasks.len(), 1);

    // Success removes the watcher.
    shell.apply_unsubscribe_outcome(success_outcome("conn-a", "s-a", true, true), true);
    assert!(!shell.has_watchers());
    assert!(shell.due_watcher_tasks().is_empty());
}

#[tokio::test]
async fn shell_reopening_watched_session_drops_watcher() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", "local", client_a)],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-b", "s-b", Some("beta")),
        ],
    );
    shell.remove_tab(1);
    shell.apply_unsubscribe_outcome(busy_outcome("conn-a", "s-a", false, false), true);
    assert!(shell.has_watchers());

    // Reopening the same session installs a tab that receives events; the
    // watcher is dropped before it could unsubscribe the new subscription.
    assert!(shell.drop_watcher("conn-a", "s-a"));
    assert!(!shell.has_watchers());
    let reopened = tab(3, "conn-a", "s-a", Some("alpha"));
    shell.tabs.push(reopened);
    let routed = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-a",
            1,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        ),
    );
    assert!(routed.unsubscribe_tasks.is_empty());
    assert!(!shell.has_watchers());
}

#[tokio::test]
async fn shell_last_tab_leave_running_without_watcher_can_exit() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", "local", client_a)],
        vec![tab(1, "conn-a", "s-a", Some("alpha"))],
    );
    shell.remove_tab(1);
    assert!(shell.tabs.is_empty());
    shell.apply_unsubscribe_outcome(busy_outcome("conn-a", "s-a", false, false), false);
    assert!(!shell.has_watchers());
}

#[tokio::test]
async fn shell_disconnect_marks_tabs_and_drops_watchers() {
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let (client_b, _events_b, _peer_b) = connect_pair().await;
    let mut shell = Shell::new(
        vec![
            runtime("conn-a", "local", client_a),
            runtime("conn-b", "remote", client_b),
        ],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-b", "s-b", Some("beta")),
        ],
    );
    shell.apply_unsubscribe_outcome(busy_outcome("conn-a", "closed", false, false), true);
    assert!(shell.has_watchers());

    let routed =
        shell.handle_connection_event("conn-a", ClientEvent::Disconnected(Some("gone".into())));
    assert!(routed.changed);
    assert!(!shell.connection_connected("conn-a"));
    assert!(shell.connection_connected("conn-b"));
    assert!(shell.tabs[0].disconnected);
    assert!(!shell.tabs[1].disconnected);
    assert!(!shell.has_watchers());
    assert!(!shell.all_connections_disconnected());
    let bar = shell.tabs[0].state.tab_bar().expect("tab bar").clone();
    assert!(bar.tabs[0].disconnected);
    assert!(!bar.tabs[1].disconnected);

    shell.handle_connection_event("conn-b", ClientEvent::Disconnected(None));
    assert!(shell.all_connections_disconnected());
}

#[tokio::test]
async fn execute_unsubscribe_sends_unsubscribe_for_idle_close() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = UnsubscribeTask {
        connection_id: "conn-a".to_string(),
        session_id: "s1".to_string(),
        is_watcher: false,
        wait_on_busy: true,
        cancel: false,
    };
    let handle = tokio::spawn({
        let client = client.clone();
        async move { execute_unsubscribe(Some(&client), task).await }
    });
    let request = peer.read_line().await.expect("session/unsubscribe request");
    assert_eq!(request["method"], "session/unsubscribe");
    assert_eq!(request["params"], json!({"session_id": "s1"}));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"session_id": "s1", "unsubscribed": true}
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout")
        .expect("join");
    assert!(!is_invalid_state(&outcome.result));
    assert!(matches!(
        outcome.result,
        Ok(SessionUnsubscribeResult {
            unsubscribed: true,
            ..
        })
    ));
}

#[tokio::test]
async fn execute_unsubscribe_cancel_sends_cancel_before_unsubscribe() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = UnsubscribeTask {
        connection_id: "conn-a".to_string(),
        session_id: "s1".to_string(),
        is_watcher: false,
        wait_on_busy: true,
        cancel: true,
    };
    let handle = tokio::spawn({
        let client = client.clone();
        async move { execute_unsubscribe(Some(&client), task).await }
    });
    let cancel = peer.read_line().await.expect("session/cancel request");
    assert_eq!(cancel["method"], "session/cancel");
    assert_eq!(cancel["params"], json!({"session_id": "s1"}));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": cancel["id"],
        "result": {"status": "cancelling"}
    }))
    .await;
    let unsubscribe = peer.read_line().await.expect("session/unsubscribe request");
    assert_eq!(unsubscribe["method"], "session/unsubscribe");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": unsubscribe["id"],
        "result": {"session_id": "s1", "unsubscribed": true}
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout")
        .expect("join");
    assert!(outcome.result.is_ok());
}

#[tokio::test]
async fn execute_unsubscribe_reports_busy_invalid_state() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = UnsubscribeTask {
        connection_id: "conn-a".to_string(),
        session_id: "s1".to_string(),
        is_watcher: false,
        wait_on_busy: false,
        cancel: false,
    };
    let handle = tokio::spawn({
        let client = client.clone();
        async move { execute_unsubscribe(Some(&client), task).await }
    });
    let request = peer.read_line().await.expect("session/unsubscribe request");
    assert_eq!(request["method"], "session/unsubscribe");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": {"code": error_codes::INVALID_STATE, "message": "session busy"}
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout")
        .expect("join");
    assert!(is_invalid_state(&outcome.result));

    let missing = execute_unsubscribe(
        None,
        UnsubscribeTask {
            connection_id: "gone".to_string(),
            session_id: "s1".to_string(),
            is_watcher: false,
            wait_on_busy: true,
            cancel: false,
        },
    )
    .await;
    assert!(matches!(
        missing.result,
        Err(ClientError::Protocol(message)) if message.contains("connection unavailable")
    ));
}

#[tokio::test]
async fn run_tui_shell_rejects_empty_and_duplicate_connections() {
    use super::{Connection, RunOptions, run_tui_shell};
    use crate::app::SessionTarget;

    let options = RunOptions::new(SessionTarget::New { model: None }).with_workspace("/work");
    let error = run_tui_shell(Vec::new(), options.clone())
        .await
        .expect_err("empty connections must fail");
    assert!(error.to_string().contains("no connections configured"));

    let (client_a, events_a, _peer_a) = connect_pair().await;
    let (client_b, events_b, _peer_b) = connect_pair().await;
    let connections = vec![
        Connection::new(
            "dup",
            "local",
            client_a,
            events_a,
            SessionTarget::New { model: None },
            None,
        )
        .with_workspace("/work"),
        Connection::new(
            "dup",
            "remote",
            client_b,
            events_b,
            SessionTarget::New { model: None },
            None,
        )
        .with_workspace("/other"),
    ];
    let error = run_tui_shell(connections, options)
        .await
        .expect_err("duplicate ids must fail");
    assert!(error.to_string().contains("duplicate connection id"));
    assert!(error.to_string().contains("dup"));
}

#[tokio::test]
async fn shutdown_cleanup_targets_include_open_tabs_and_detached_watchers() {
    let (client, _events, _peer) = connect_pair().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", "conn-a", client)],
        vec![tab(1, "conn-a", "s-open", Some("open"))],
    );
    shell.install_watcher("conn-a".to_string(), "s-watcher".to_string());
    let mut targets = shell.session_cleanup_targets();
    targets.sort();
    assert_eq!(
        targets,
        vec![
            ("conn-a".to_string(), "s-open".to_string()),
            ("conn-a".to_string(), "s-watcher".to_string()),
        ]
    );
}

#[tokio::test]
async fn shutdown_resolves_pending_extension_ui_and_unsubscribes_sessions() {
    let (client, _events, mut peer) = connect_pair().await;
    let clients = std::collections::HashMap::from([("conn-a".to_string(), client)]);
    let task = tokio::spawn(async move {
        super::shell_loop::resolve_shutdown_requests(
            clients,
            vec![("conn-a".to_string(), "s-a".to_string(), "req-1".to_string())],
            vec![("conn-a".to_string(), "s-a".to_string())],
        )
        .await;
    });

    let mut methods = Vec::new();
    for _ in 0..2 {
        let request = timeout(Duration::from_secs(2), peer.read_line())
            .await
            .expect("request timeout")
            .expect("request frame");
        let method = request["method"].as_str().unwrap().to_string();
        if method == "extension/ui/resolve" {
            assert_eq!(request["params"]["action"], "cancelled");
            assert_eq!(request["params"]["request_id"], "req-1");
            assert_eq!(request["params"]["session_id"], "s-a");
        } else {
            assert_eq!(method, "session/unsubscribe");
            assert_eq!(request["params"]["session_id"], "s-a");
        }
        methods.push(method);
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"request_id": "req-1", "resolved": true}
        }))
        .await;
    }
    task.await.expect("shutdown task");
    methods.sort();
    assert_eq!(methods, vec!["extension/ui/resolve", "session/unsubscribe"]);
}

#[tokio::test]
async fn transient_unsubscribe_error_retains_watcher_and_terminal_error_removes_it() {
    let (client, _events, _peer) = connect_pair().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", "local", client)],
        vec![tab(1, "conn-a", "s-open", Some("open"))],
    );
    shell.remove_tab(1);
    assert!(shell.tabs.is_empty());

    // Transient error on initial close with keep_watching_if_busy=true installs
    // a watcher that retries after backoff.
    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "s-open".to_string(),
            is_watcher: false,
            wait_on_busy: true,
            cancel_pending: false,
            result: Err(ClientError::Transport("temporary glitch".to_string())),
        },
        true,
    );
    assert!(
        shell.has_watchers(),
        "transient transport error must retain a detach watcher"
    );
    assert!(
        shell.due_watcher_tasks().is_empty(),
        "transient retry should wait for backoff ticks"
    );
    let mut spawned = Vec::new();
    for _ in 0..5 {
        spawned = shell.due_watcher_tasks();
        if !spawned.is_empty() {
            break;
        }
    }
    assert_eq!(spawned.len(), 1);
    assert!(spawned[0].is_watcher);

    // Exhaust remaining transient retries (failures 2, 3, then 4 removes it).
    for _ in 0..2 {
        shell.apply_unsubscribe_outcome(
            UnsubscribeOutcome {
                connection_id: "conn-a".to_string(),
                session_id: "s-open".to_string(),
                is_watcher: true,
                wait_on_busy: true,
                cancel_pending: false,
                result: Err(ClientError::Transport("still flaky".to_string())),
            },
            true,
        );
        assert!(shell.has_watchers());
    }
    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "s-open".to_string(),
            is_watcher: true,
            wait_on_busy: true,
            cancel_pending: false,
            result: Err(ClientError::Transport("still flaky".to_string())),
        },
        true,
    );
    assert!(
        !shell.has_watchers(),
        "watcher must stop after bounded transient retries"
    );

    // Terminal RPC error removes an active watcher immediately.
    shell.install_watcher("conn-a".to_string(), "s-gone".to_string());
    assert!(shell.has_watchers());
    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "s-gone".to_string(),
            is_watcher: true,
            wait_on_busy: true,
            cancel_pending: false,
            result: Err(ClientError::Rpc(RpcError::new(
                error_codes::SESSION_NOT_FOUND,
                "gone",
            ))),
        },
        true,
    );
    assert!(!shell.has_watchers());
}

#[tokio::test]
async fn unsubscribe_client_stays_available_while_sibling_tab_resubscribes_and_is_none_when_disconnected()
 {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, mut new_peer) = connect_pair().await;
    let mut shell = Shell::new(
        vec![runtime("conn-a", "local", old_client)],
        vec![
            tab(1, "conn-a", "s-a", Some("alpha")),
            tab(2, "conn-a", "s-b", Some("beta")),
        ],
    );
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    assert!(
        shell.unsubscribe_client("conn-a").is_none(),
        "disconnected connection must not expose a client"
    );
    assert!(shell.unsubscribe_client("missing").is_none());

    let _requests = shell
        .attach_reconnected("conn-a", new_client)
        .expect("reconnected");
    assert!(
        shell.connection_effect_error("conn-a").is_some(),
        "connection is still resubscribing"
    );
    let client = shell
        .unsubscribe_client("conn-a")
        .expect("live client must stay available while sibling tab resubscribes");

    let handle = tokio::spawn(async move {
        execute_unsubscribe(
            Some(&client),
            UnsubscribeTask {
                connection_id: "conn-a".to_string(),
                session_id: "s-a".to_string(),
                is_watcher: false,
                wait_on_busy: true,
                cancel: true,
            },
        )
        .await
    });
    let cancel = timeout(Duration::from_secs(5), new_peer.read_line())
        .await
        .expect("cancel timeout")
        .expect("cancel request");
    assert_eq!(cancel["method"], "session/cancel");
    new_peer
        .send(&json!({"jsonrpc": "2.0", "id": cancel["id"], "result": {"status": "cancelling"}}))
        .await;
    let unsubscribe = timeout(Duration::from_secs(5), new_peer.read_line())
        .await
        .expect("unsubscribe timeout")
        .expect("unsubscribe request");
    assert_eq!(unsubscribe["method"], "session/unsubscribe");
    new_peer
        .send(&json!({
            "jsonrpc": "2.0",
            "id": unsubscribe["id"],
            "result": {"session_id": "s-a", "unsubscribed": true}
        }))
        .await;
    let outcome = handle.await.expect("join");
    assert!(outcome.result.is_ok());
    assert!(!outcome.cancel_pending);
}

#[tokio::test]
async fn unsubscribe_watcher_retries_cancel_after_transient_cancel_failure() {
    let (client, _events, mut peer) = connect_pair().await;
    let handle = tokio::spawn({
        let client = client.clone();
        async move {
            execute_unsubscribe(
                Some(&client),
                UnsubscribeTask {
                    connection_id: "conn-a".to_string(),
                    session_id: "s-busy".to_string(),
                    is_watcher: false,
                    wait_on_busy: true,
                    cancel: true,
                },
            )
            .await
        }
    });
    let cancel = timeout(Duration::from_secs(5), peer.read_line())
        .await
        .expect("cancel timeout")
        .expect("cancel request");
    assert_eq!(cancel["method"], "session/cancel");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": cancel["id"],
        "error": {"code": error_codes::TIMED_OUT, "message": "cancel timed out"}
    }))
    .await;
    let unsubscribe = timeout(Duration::from_secs(5), peer.read_line())
        .await
        .expect("unsubscribe timeout")
        .expect("unsubscribe request");
    assert_eq!(unsubscribe["method"], "session/unsubscribe");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": unsubscribe["id"],
        "error": {"code": error_codes::INVALID_STATE, "message": "session busy"}
    }))
    .await;
    let outcome = handle.await.expect("join");
    assert!(outcome.cancel_pending);

    let mut shell = Shell::new(vec![runtime("conn-a", "local", client)], Vec::new());
    shell.apply_unsubscribe_outcome(outcome, true);
    assert!(shell.has_watchers());

    // TurnEnd does not clear cancel_pending; backoff retry re-sends cancel.
    let turn_end = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-busy",
            1,
            SessionEvent::TurnEnd {
                turn_id: "t1".to_string(),
                index: 0,
                usage: None,
                stop_reason: None,
                reason: None,
                context: None,
            },
        ),
    );
    assert!(turn_end.unsubscribe_tasks.is_empty());

    let mut due = Vec::new();
    for _ in 0..5 {
        due = shell.due_watcher_tasks();
        if !due.is_empty() {
            break;
        }
    }
    assert_eq!(due.len(), 1);
    assert!(
        due[0].cancel,
        "retry must re-send transiently failed cancel"
    );

    // Returning busy with cancel_pending=true keeps retrying on backoff; AgentEnd
    // clears cancel_pending once the run actually finishes.
    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "s-busy".to_string(),
            is_watcher: true,
            wait_on_busy: true,
            cancel_pending: true,
            result: Err(busy_error()),
        },
        true,
    );
    let _ = shell.handle_connection_event(
        "conn-a",
        session_client_event(
            "s-busy",
            2,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Cancelled,
            },
        ),
    );
    let mut after_end = Vec::new();
    for _ in 0..10 {
        after_end = shell.due_watcher_tasks();
        if !after_end.is_empty() {
            break;
        }
    }
    assert_eq!(after_end.len(), 1);
    assert!(!after_end[0].cancel, "AgentEnd must clear cancel_pending");
}

#[tokio::test]
async fn disconnected_unsubscribe_never_installs_or_retains_watcher() {
    let (client, _events, _peer) = connect_pair().await;
    let mut shell = Shell::new(vec![runtime("conn-a", "local", client)], Vec::new());
    shell.install_watcher("conn-a".to_string(), "s-1".to_string());
    assert!(shell.has_watchers());
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    assert!(!shell.has_watchers());

    shell.apply_unsubscribe_outcome(
        UnsubscribeOutcome {
            connection_id: "conn-a".to_string(),
            session_id: "s-1".to_string(),
            is_watcher: false,
            wait_on_busy: true,
            cancel_pending: true,
            result: Err(ClientError::Protocol(
                "connection unavailable: conn-a".to_string(),
            )),
        },
        true,
    );
    assert!(!shell.has_watchers());
}

#[tokio::test]
async fn zero_tab_draining_state_allows_ctrl_c_and_ctrl_d_force_exit() {
    use crossterm::event::{KeyCode, KeyModifiers};

    use crate::input::KeyStroke;

    use super::shell_loop::{should_exit_after_close_state, zero_tab_draining_key_requests_exit};

    let (client, _events, _peer) = connect_pair().await;
    let mut shell = Shell::new(vec![runtime("conn-a", "local", client)], Vec::new());
    assert!(should_exit_after_close_state(&shell, 0, 0));
    assert!(!should_exit_after_close_state(&shell, 0, 1));
    assert!(!should_exit_after_close_state(&shell, 1, 0));

    shell.install_watcher("conn-a".to_string(), "s-busy".to_string());
    assert!(!should_exit_after_close_state(&shell, 0, 0));

    assert!(zero_tab_draining_key_requests_exit(KeyStroke::ctrl('c')));
    assert!(zero_tab_draining_key_requests_exit(KeyStroke::ctrl('d')));
    assert!(!zero_tab_draining_key_requests_exit(KeyStroke::ctrl('w')));
    assert!(!zero_tab_draining_key_requests_exit(KeyStroke::new(
        KeyCode::Char('C'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    )));
    assert!(!zero_tab_draining_key_requests_exit(KeyStroke::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
}
