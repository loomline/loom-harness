use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_app_client::{
    AppClient, ClientConfig, ClientError, ClientEvent, EventStream, InteractionKind,
    InteractionResolution, PendingInteraction, PromptContent, RpcError, SessionEvent,
    SessionEventParams, SessionInfo, SessionStatus, SessionSubscribeResult, Snapshot,
    SnapshotMessage, StreamingBehavior, connect_stream, error_codes,
};
use loom_app_client::{Message, Role};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::app::{AppState, RpcOutcome, SessionTarget};
use crate::theme::Theme;

use super::effects::failure_outcome;
use super::reconnect::{
    ReconnectBackoff, Reconnector, ResubscribeOutcome, ShellOutcome, execute_resubscribe,
    spawn_reconnect_task,
};
use super::shell::{ConnectionRuntime, Shell, Tab};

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

struct MockReconnector {
    attempts: Arc<AtomicUsize>,
    results: Mutex<VecDeque<Result<(AppClient, EventStream), String>>>,
}

impl MockReconnector {
    fn new(
        results: Vec<Result<(AppClient, EventStream), String>>,
    ) -> (Arc<Self>, Arc<AtomicUsize>) {
        let attempts = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                attempts: attempts.clone(),
                results: Mutex::new(results.into()),
            }),
            attempts,
        )
    }
}

impl Reconnector for MockReconnector {
    fn reconnect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(AppClient, EventStream), String>> + Send + '_>> {
        Box::pin(async move {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.results
                .lock()
                .expect("results lock")
                .pop_front()
                .unwrap_or_else(|| Err("no scripted reconnect left".to_string()))
        })
    }
}

fn snapshot(
    session_id: &str,
    log_epoch: u64,
    seq: u64,
    pending_interactions: Vec<PendingInteraction>,
) -> Snapshot {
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
        pending_ui_prompt_count: pending_interactions.len(),
        pending_extension_ui: Vec::new(),
        pending_interactions,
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

fn snapshot_with_message(session_id: &str, log_epoch: u64, seq: u64, text: &str) -> Snapshot {
    let mut snapshot = snapshot(session_id, log_epoch, seq, Vec::new());
    snapshot.messages = vec![SnapshotMessage {
        entry_id: Some("e-1".to_string()),
        message: Message::assistant_text(text),
    }];
    snapshot
}

fn approval(id: &str) -> PendingInteraction {
    PendingInteraction::new(
        id,
        InteractionKind::ToolApproval {
            call_id: "call-1".to_string(),
            tool_name: "demo_tool".to_string(),
            arguments: json!({"action": "run"}),
            reason: None,
            annotations: Default::default(),
        },
    )
}

fn tab_with_snapshot(id: u64, connection_id: &str, snapshot: Snapshot) -> Tab {
    let state = AppState::from_snapshot(&snapshot).with_workspace(format!("/work/{connection_id}"));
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

fn tab(id: u64, connection_id: &str, session_id: &str) -> Tab {
    tab_with_snapshot(id, connection_id, snapshot(session_id, 1, 0, Vec::new()))
}

fn runtime(
    id: &str,
    client: AppClient,
    reconnector: Option<Arc<dyn Reconnector>>,
) -> ConnectionRuntime {
    ConnectionRuntime {
        id: id.to_string(),
        label: id.to_string(),
        workspace: Some(format!("/work/{id}")),
        client,
        connected: true,
        reconnect: reconnector,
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

fn event_params(session_id: &str, seq: u64, event: SessionEvent) -> SessionEventParams {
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

fn session_event(session_id: &str, seq: u64, event: SessionEvent) -> ClientEvent {
    ClientEvent::Session(event_params(session_id, seq, event))
}

fn assistant_end(session_id: &str, seq: u64, message_id: &str, text: &str) -> ClientEvent {
    session_event(
        session_id,
        seq,
        SessionEvent::MessageEnd {
            message_id: message_id.to_string(),
            message: Message::assistant_text(text),
            context: None,
        },
    )
}

fn transcript_text(state: &mut AppState) -> String {
    let width = state.viewport_width;
    let lines = state
        .transcript
        .render_visible(width, 200, &Theme::dark(), state.render_options());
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
}

#[tokio::test]
async fn reconnectable_disconnect_keeps_tabs_without_fatal_error_but_plain_disconnect_stays_fatal()
{
    let (client_a, _events_a, _peer_a) = connect_pair().await;
    let (client_b, _events_b, _peer_b) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![
            runtime("conn-a", client_a, Some(reconnector)),
            runtime("conn-b", client_b, None),
        ],
        vec![
            tab(1, "conn-a", "s-a"),
            tab(2, "conn-a", "s-a2"),
            tab(3, "conn-b", "s-b"),
        ],
    );

    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Disconnected(Some("gone".to_string())),
    );
    assert!(routed.changed);
    assert!(!shell.connection_connected("conn-a"));
    assert!(shell.connection_connected("conn-b"));
    assert!(shell.tabs[0].disconnected);
    assert!(shell.tabs[1].disconnected);
    assert!(!shell.tabs[2].disconnected);
    assert!(shell.tabs[0].state.connection_lost);
    assert!(
        shell.tabs[0].state.transcript.cells().is_empty(),
        "reconnectable loss must not push a fatal transcript error"
    );
    assert!(shell.connection_reconnectable("conn-a"));
    assert!(!shell.connection_reconnectable("conn-b"));
    assert!(shell.start_reconnect("conn-a").is_some());
    assert!(
        shell.start_reconnect("conn-a").is_none(),
        "an active reconnect loop is not duplicated"
    );
    assert!(shell.start_reconnect("conn-b").is_none());

    let routed = shell.handle_connection_event(
        "conn-b",
        ClientEvent::Disconnected(Some("gone".to_string())),
    );
    assert!(routed.changed);
    assert_eq!(
        shell.tabs[2].state.persistent_alert.as_deref(),
        Some("disconnected: gone")
    );
    assert!(!shell.tabs[2].state.transcript.cells().is_empty());
}

#[tokio::test]
async fn reconnect_task_retries_with_backoff_until_success() {
    let (client, _events, _peer) = connect_pair().await;
    let (new_client, new_events, mut new_peer) = connect_pair().await;
    let (mock, attempts) = MockReconnector::new(vec![
        Err("offline".to_string()),
        Err("still offline".to_string()),
        Ok((new_client, new_events)),
    ]);
    let reconnector: Arc<dyn Reconnector> = mock;
    let backoff = ReconnectBackoff {
        initial: Duration::from_millis(5),
        max: Duration::from_millis(10),
    };
    let mut shell = Shell::new(
        vec![runtime("conn-a", client, Some(reconnector))],
        vec![tab(1, "conn-a", "s1")],
    );
    shell.connections[0].reconnect_backoff = backoff;
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let (reconnector, backoff_used) = shell.start_reconnect("conn-a").expect("reconnect");
    assert_eq!(backoff_used, backoff);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut tasks = JoinSet::new();
    let started = Instant::now();
    spawn_reconnect_task("conn-a".to_string(), reconnector, backoff, tx, &mut tasks);

    let request = timeout(Duration::from_secs(5), new_peer.read_line())
        .await
        .expect("initialize timed out")
        .expect("initialize request");
    assert_eq!(request["method"], "initialize");
    new_peer
        .send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {
                "server_info": {"name": "test", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": {}
            }
        }))
        .await;
    let outcome = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("reconnect outcome timed out")
        .expect("reconnect outcome");
    let ShellOutcome::ReconnectFailed {
        connection_id: failed_conn,
        attempt: attempt1,
        detail: detail1,
    } = outcome
    else {
        panic!("expected first ReconnectFailed outcome");
    };
    assert_eq!(failed_conn, "conn-a");
    assert_eq!(attempt1, 1);
    assert_eq!(detail1, "offline");
    shell.apply_reconnect_failed(&failed_conn, attempt1, detail1);
    assert_eq!(shell.tabs[0].state.reconnect_attempt, 1);
    assert_eq!(
        shell.tabs[0].state.reconnect_detail.as_deref(),
        Some("offline")
    );

    let outcome = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("reconnect outcome timed out")
        .expect("reconnect outcome");
    let ShellOutcome::ReconnectFailed {
        connection_id: failed_conn,
        attempt: attempt2,
        detail: detail2,
    } = outcome
    else {
        panic!("expected second ReconnectFailed outcome");
    };
    assert_eq!(attempt2, 2);
    assert_eq!(detail2, "still offline");
    shell.apply_reconnect_failed(&failed_conn, attempt2, detail2);
    assert_eq!(shell.tabs[0].state.reconnect_attempt, 2);
    assert_eq!(
        shell.tabs[0].state.reconnect_detail.as_deref(),
        Some("still offline")
    );

    let outcome = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("reconnect outcome timed out")
        .expect("reconnect outcome");
    let ShellOutcome::Reconnected(outcome) = outcome else {
        panic!("expected reconnected outcome");
    };
    assert_eq!(outcome.connection_id, "conn-a");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(
        started.elapsed() >= Duration::from_millis(10),
        "failed attempts should sleep the configured backoff"
    );
    let requests = shell
        .attach_reconnected("conn-a", outcome.client)
        .expect("connection still exists");
    assert!(shell.connection_connected("conn-a"));
    assert!(!shell.connection("conn-a").unwrap().reconnecting);
    assert!(shell.tabs[0].resubscribing);
    assert_eq!(requests.len(), 1);
    let _ = outcome.events;
    while tasks.join_next().await.is_some() {}
}

#[tokio::test]
async fn resubscribe_sends_cursor_from_tab_state() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, mut new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![tab_with_snapshot(
            1,
            "conn-a",
            snapshot("s1", 3, 12, Vec::new()),
        )],
    );
    let mut epoch_event = event_params("s1", 13, SessionEvent::AgentStart);
    epoch_event.log_epoch = 3;
    shell.handle_connection_event("conn-a", ClientEvent::Session(epoch_event));
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let mut requests = shell
        .attach_reconnected("conn-a", new_client.clone())
        .expect("attached");
    let request = requests.remove(0);
    assert_eq!(request.session_id, "s1");
    assert_eq!(
        request
            .cursor
            .as_ref()
            .map(|cursor| (cursor.log_epoch, cursor.seq)),
        Some((3, 13))
    );
    let generation = request.generation;
    let spawned = tokio::spawn({
        let client = new_client.clone();
        async move { execute_resubscribe(&client, &request).await }
    });
    let line = timeout(Duration::from_secs(5), new_peer.read_line())
        .await
        .expect("subscribe timed out")
        .expect("subscribe request");
    assert_eq!(line["method"], "session/subscribe");
    assert_eq!(line["params"]["session_id"], "s1");
    assert_eq!(line["params"]["after_seq"], 13);
    assert_eq!(line["params"]["log_epoch"], 3);
    let result_snapshot = snapshot("s1", 3, 13, Vec::new());
    new_peer
        .send(&json!({
            "jsonrpc": "2.0",
            "id": line["id"],
            "result": {"snapshot": result_snapshot, "replayed": true}
        }))
        .await;
    let outcome = timeout(Duration::from_secs(5), spawned)
        .await
        .expect("subscribe outcome timed out")
        .expect("join");
    assert_eq!(outcome.generation, generation);
    assert!(outcome.result.is_ok());
}

#[tokio::test]
async fn replayed_resubscribe_adopts_authoritative_snapshot_and_applies_buffered_events() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let initial = snapshot("s1", 1, 5, vec![approval("approval-1")]);
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![tab_with_snapshot(1, "conn-a", initial)],
    );
    assert_eq!(shell.tabs[0].state.modals.len(), 1);
    shell.handle_connection_event(
        "conn-a",
        session_event(
            "s1",
            6,
            SessionEvent::MessageStart {
                message_id: "m-old".to_string(),
                role: Role::Assistant,
                turn_id: "t1".to_string(),
            },
        ),
    );
    shell.handle_connection_event("conn-a", assistant_end("s1", 7, "m-old", "hello"));
    let text_before = transcript_text(&mut shell.tabs[0].state);
    assert!(text_before.contains("hello"));
    let cell_count = shell.tabs[0].state.transcript.cells().len();
    assert!(cell_count > 0);

    shell.handle_connection_event(
        "conn-a",
        ClientEvent::Disconnected(Some("lost".to_string())),
    );
    assert!(shell.tabs[0].disconnected);
    assert!(shell.tabs[0].state.connection_lost);
    let request = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached")
        .remove(0);
    assert_eq!(request.cursor.as_ref().map(|cursor| cursor.seq), Some(7));
    assert!(shell.tabs[0].resubscribing);

    shell.handle_connection_event(
        "conn-a",
        session_event(
            "s1",
            8,
            SessionEvent::InteractionResolved {
                interaction_id: "approval-1".to_string(),
                resolution: InteractionResolution::approved(),
            },
        ),
    );
    assert_eq!(shell.tabs[0].buffered_events.len(), 1);
    assert_eq!(
        shell.tabs[0].state.modals.len(),
        1,
        "buffered replay events are not applied before the subscribe result"
    );

    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "s1".to_string(),
        generation: request.generation,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("s1", 1, 8, Vec::new()),
            replayed: true,
        }),
    });
    assert!(applied.changed);
    assert!(!applied.restart_reconnect);
    assert!(applied.effects.is_empty());
    assert!(!shell.tabs[0].disconnected);
    assert!(!shell.tabs[0].resubscribing);
    assert!(!shell.connection("conn-a").unwrap().resubscribing);
    assert!(!shell.tabs[0].state.connection_lost);
    assert_eq!(
        shell.tabs[0].state.status_hint.as_deref(),
        Some("reconnected")
    );
    assert!(shell.tabs[0].buffered_events.is_empty());
    assert_eq!(
        shell.tabs[0].state.modals.len(),
        0,
        "pending interaction resolved while offline closes its modal"
    );
    assert_eq!(
        shell.tabs[0].state.transcript.cells().len(),
        0,
        "replayed=true must still adopt the authoritative snapshot transcript"
    );
    let text_after = transcript_text(&mut shell.tabs[0].state);
    assert!(!text_after.contains("hello"));
    assert_eq!(
        shell.tabs[0]
            .state
            .cursor
            .as_ref()
            .map(|cursor| (cursor.log_epoch, cursor.seq)),
        Some((1, 8)),
        "snapshot cursor is authoritative regardless of replayed"
    );
}

#[tokio::test]
async fn snapshot_resubscribe_reloads_state_and_applies_buffered_live_events() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let initial = snapshot("s1", 1, 5, vec![approval("stale-1")]);
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![tab_with_snapshot(1, "conn-a", initial)],
    );
    shell.tabs[0].state.composer.set_text("draft text");
    shell.handle_connection_event(
        "conn-a",
        session_event(
            "s1",
            6,
            SessionEvent::MessageStart {
                message_id: "m-old".to_string(),
                role: Role::Assistant,
                turn_id: "t1".to_string(),
            },
        ),
    );
    shell.handle_connection_event("conn-a", assistant_end("s1", 7, "m-old", "old-text"));
    assert!(transcript_text(&mut shell.tabs[0].state).contains("old-text"));
    assert_eq!(shell.tabs[0].state.modals.len(), 1);

    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let request = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached")
        .remove(0);
    assert!(shell.tabs[0].resubscribing);

    shell.handle_connection_event(
        "conn-a",
        session_event(
            "s1",
            11,
            SessionEvent::MessageStart {
                message_id: "m-live".to_string(),
                role: Role::Assistant,
                turn_id: "t2".to_string(),
            },
        ),
    );
    shell.handle_connection_event("conn-a", assistant_end("s1", 12, "m-live", "live"));
    assert_eq!(shell.tabs[0].buffered_events.len(), 2);

    let mut fresh = snapshot_with_message("s1", 1, 10, "fresh");
    fresh.extension_states = vec![loom_app_client::ExtensionStateSnapshot {
        extension: "loom-goal".to_string(),
        key: "goal".to_string(),
        revision: 4,
        value: json!({"status": "active"}),
        status: Some(loom_app_client::ExtensionStateStatus {
            text: "reloaded".to_string(),
            level: loom_app_client::ExtensionStateLevel::Success,
        }),
    }];
    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "s1".to_string(),
        generation: request.generation,
        result: Ok(SessionSubscribeResult {
            snapshot: fresh,
            replayed: false,
        }),
    });
    assert!(applied.changed);
    assert!(!applied.restart_reconnect);
    assert!(!shell.tabs[0].disconnected);
    assert!(!shell.tabs[0].resubscribing);
    assert_eq!(
        shell.tabs[0].state.status_hint.as_deref(),
        Some("reconnected")
    );
    assert_eq!(
        shell.tabs[0].state.composer.expanded_text(),
        "draft text",
        "snapshot reload preserves the composer"
    );
    assert_eq!(
        shell.tabs[0].state.modals.len(),
        0,
        "stale pending interaction modal is removed"
    );
    assert_eq!(
        shell.tabs[0].state.cursor.as_ref().map(|cursor| cursor.seq),
        Some(12)
    );
    let states = &shell.tabs[0].state.extension_states;
    assert_eq!(states.len(), 1);
    assert_eq!(
        (states[0].extension.as_str(), states[0].key.as_str()),
        ("loom-goal", "goal")
    );
    assert_eq!(states[0].revision, 4);
    let text = transcript_text(&mut shell.tabs[0].state);
    assert!(text.contains("fresh"));
    assert!(!text.contains("old-text"));
    assert!(text.contains("live"));
}

#[tokio::test]
async fn resubscribe_session_not_found_reports_error_and_keeps_disconnected_marker() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![tab_with_snapshot(
            1,
            "conn-a",
            snapshot("s1", 1, 5, Vec::new()),
        )],
    );
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let request = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached")
        .remove(0);
    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "s1".to_string(),
        generation: request.generation,
        result: Err(ClientError::Rpc(RpcError::new(
            error_codes::SESSION_NOT_FOUND,
            "missing",
        ))),
    });
    assert!(applied.changed);
    assert!(!applied.restart_reconnect);
    assert!(shell.tabs[0].disconnected);
    assert!(!shell.tabs[0].resubscribing);
    assert!(!shell.connection("conn-a").unwrap().resubscribing);
    assert!(shell.connection_connected("conn-a"));
    assert!(
        shell.tabs[0].state.status_hint.is_none()
            || shell.tabs[0].state.status_hint.as_deref() != Some("reconnected")
    );
    assert!(!shell.tabs[0].state.transcript.cells().is_empty());
    assert!(shell.start_reconnect("conn-a").is_none());
}

#[tokio::test]
async fn resubscribe_transport_failure_requests_reconnect_again() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![tab_with_snapshot(
            1,
            "conn-a",
            snapshot("s1", 1, 5, Vec::new()),
        )],
    );
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let request = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached")
        .remove(0);
    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "s1".to_string(),
        generation: request.generation,
        result: Err(ClientError::Transport("closed".to_string())),
    });
    assert!(applied.changed);
    assert!(applied.restart_reconnect);
    assert!(shell.tabs[0].disconnected);
    assert!(!shell.connection_connected("conn-a"));
    assert!(shell.tabs[0].state.connection_lost);
    assert!(shell.start_reconnect("conn-a").is_some());
}

#[tokio::test]
async fn effects_fail_immediately_while_disconnected_or_resubscribing() {
    let (client, _events, _peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", client, Some(reconnector))],
        vec![tab(1, "conn-a", "s1")],
    );
    assert!(shell.connection_effect_error("conn-a").is_none());
    assert!(matches!(
        shell.connection_effect_error("missing"),
        Some(ClientError::Protocol(message)) if message.contains("connection unavailable")
    ));

    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let error = shell
        .connection_effect_error("conn-a")
        .expect("disconnected error");
    assert!(matches!(
        &error,
        ClientError::Protocol(message) if message.contains("connection disconnected")
    ));
    let outcome = failure_outcome(
        crate::app::RpcEffect::Prompt {
            prompt_id: 1,
            content: vec![PromptContent::Text {
                text: "never resend".to_string(),
            }],
            behavior: StreamingBehavior::FollowUp,
            record_history: true,
        },
        "s1",
        error,
    );
    assert!(matches!(
        &outcome,
        RpcOutcome::Prompt {
            session_id,
            prompt_id: 1,
            result: Err(ClientError::Protocol(message)),
        } if session_id == "s1" && message.contains("connection disconnected")
    ));
    let effects = shell.tabs[0].state.apply_rpc(outcome);
    assert!(
        effects.is_empty(),
        "a failed prompt must not emit a resubmission prompt effect"
    );

    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let _requests = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached");
    let error = shell
        .connection_effect_error("conn-a")
        .expect("resubscribing error");
    assert!(matches!(
        &error,
        ClientError::Protocol(message) if message.contains("connection reconnecting")
    ));
    let outcome = failure_outcome(
        crate::app::RpcEffect::OpenSession {
            target: SessionTarget::New { model: None },
        },
        "s1",
        error,
    );
    assert!(matches!(
        outcome,
        RpcOutcome::Opened(Err(ClientError::Protocol(message)))
            if message.contains("connection reconnecting")
    ));
}

#[tokio::test]
async fn tab_bar_and_status_hint_clear_after_resubscribe() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![
            tab_with_snapshot(1, "conn-a", snapshot("s-a", 1, 5, Vec::new())),
            tab_with_snapshot(2, "conn-a", snapshot("s-b", 1, 5, Vec::new())),
        ],
    );
    shell.handle_connection_event(
        "conn-a",
        ClientEvent::Disconnected(Some("gone".to_string())),
    );
    let bar = shell.tabs[0].state.tab_bar().expect("tab bar").clone();
    assert!(bar.tabs.iter().all(|tab| tab.disconnected));
    assert!(shell.tabs[0].state.connection_lost);

    let requests = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached");
    assert_eq!(requests.len(), 2);
    for (index, request) in requests.into_iter().enumerate() {
        let session_id = if index == 0 { "s-a" } else { "s-b" };
        shell.apply_resubscribe_outcome(ResubscribeOutcome {
            connection_id: "conn-a".to_string(),
            tab_id: request.tab_id,
            session_id: session_id.to_string(),
            generation: request.generation,
            result: Ok(SessionSubscribeResult {
                snapshot: snapshot(session_id, 1, 5, Vec::new()),
                replayed: true,
            }),
        });
    }
    let bar = shell.tabs[0].state.tab_bar().expect("tab bar").clone();
    assert!(bar.tabs.iter().all(|tab| !tab.disconnected));
    assert!(!shell.tabs[0].state.connection_lost);
    assert_eq!(
        shell.tabs[0].state.status_hint.as_deref(),
        Some("reconnected")
    );
    assert!(!shell.connection("conn-a").unwrap().resubscribing);
    assert!(!shell.connection("conn-a").unwrap().reconnecting);
}

#[tokio::test]
async fn replayed_resubscribe_applies_interaction_pending_and_agent_end_policy() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![tab_with_snapshot(
            1,
            "conn-a",
            snapshot("s1", 1, 5, Vec::new()),
        )],
    );
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let request = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached")
        .remove(0);
    shell.handle_connection_event(
        "conn-a",
        session_event(
            "s1",
            6,
            SessionEvent::InteractionPending {
                interaction: approval("approval-2"),
            },
        ),
    );
    assert_eq!(shell.tabs[0].state.modals.len(), 0);
    let applied = shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: 1,
        session_id: "s1".to_string(),
        generation: request.generation,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("s1", 1, 5, Vec::new()),
            replayed: true,
        }),
    });
    assert_eq!(
        shell.tabs[0].state.modals.len(),
        1,
        "buffered live event beyond the authoritative snapshot applies"
    );
    assert!(!applied.restart_reconnect);
}

#[tokio::test]
async fn late_live_events_for_completed_tab_drain_when_connection_resubscribe_finishes() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![
            tab_with_snapshot(1, "conn-a", snapshot("s-a", 1, 5, Vec::new())),
            tab_with_snapshot(2, "conn-a", snapshot("s-b", 1, 5, Vec::new())),
        ],
    );
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let mut requests = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached");
    let first = requests.remove(0);
    let second = requests.remove(0);

    shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: first.tab_id,
        session_id: first.session_id.clone(),
        generation: first.generation,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("s-a", 1, 5, Vec::new()),
            replayed: true,
        }),
    });
    assert!(shell.connection("conn-a").unwrap().resubscribing);

    shell.handle_connection_event(
        "conn-a",
        session_event(
            "s-a",
            6,
            SessionEvent::MessageStart {
                message_id: "m-late".to_string(),
                role: Role::Assistant,
                turn_id: "t1".to_string(),
            },
        ),
    );
    shell.handle_connection_event("conn-a", assistant_end("s-a", 7, "m-late", "late hello"));
    assert!(
        shell.tabs[0].buffered_events.is_empty(),
        "a tab that finished resubscribing applies live events directly"
    );
    assert!(transcript_text(&mut shell.tabs[0].state).contains("late hello"));

    shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: second.tab_id,
        session_id: second.session_id.clone(),
        generation: second.generation,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("s-b", 1, 5, Vec::new()),
            replayed: true,
        }),
    });
    assert!(!shell.connection("conn-a").unwrap().resubscribing);
    assert!(shell.tabs[0].buffered_events.is_empty());
    assert!(transcript_text(&mut shell.tabs[0].state).contains("late hello"));
}

#[tokio::test]
async fn finished_tab_effects_pass_while_sibling_tab_is_resubscribing() {
    let (old_client, _old_events, _old_peer) = connect_pair().await;
    let (new_client, _new_events, _new_peer) = connect_pair().await;
    let (mock, _attempts) = MockReconnector::new(Vec::new());
    let reconnector: Arc<dyn Reconnector> = mock;
    let mut shell = Shell::new(
        vec![runtime("conn-a", old_client, Some(reconnector))],
        vec![
            tab_with_snapshot(1, "conn-a", snapshot("s-a", 1, 5, Vec::new())),
            tab_with_snapshot(2, "conn-a", snapshot("s-b", 1, 5, Vec::new())),
        ],
    );
    shell.handle_connection_event("conn-a", ClientEvent::Disconnected(None));
    let mut requests = shell
        .attach_reconnected("conn-a", new_client)
        .expect("attached");
    let first = requests.remove(0);
    let second = requests.remove(0);

    shell.apply_resubscribe_outcome(ResubscribeOutcome {
        connection_id: "conn-a".to_string(),
        tab_id: first.tab_id,
        session_id: first.session_id.clone(),
        generation: first.generation,
        result: Ok(SessionSubscribeResult {
            snapshot: snapshot("s-a", 1, 5, Vec::new()),
            replayed: false,
        }),
    });

    assert!(shell.connection("conn-a").unwrap().resubscribing);
    assert!(
        shell.tab_effect_error(first.tab_id, "conn-a").is_none(),
        "effects from the finished tab must reach the fresh connection"
    );
    let error = shell
        .tab_effect_error(second.tab_id, "conn-a")
        .expect("sibling tab still resubscribing");
    assert!(matches!(
        error,
        ClientError::Protocol(message) if message.contains("connection reconnecting")
    ));
}
