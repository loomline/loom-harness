mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, assistant_with_usage, prompt_params};
use loom_app_server::{
    BackendFactory, BackendRequest, ChildEventSerializer, ServerConfig, SessionBackend, SteerSink,
    serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, Message,
    MessageDelta, PermissionBroker, Role, ToolResult,
};
use loom_protocol::{SessionEvent, SessionEventParams};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

type ChildEventSink = Arc<dyn Fn(String, AgentEvent) + Send + Sync>;

#[derive(Default)]
struct ChildHooks {
    sink: Mutex<Option<ChildEventSink>>,
    serializer: Mutex<Option<Arc<dyn ChildEventSerializer>>>,
}

impl ChildHooks {
    fn emit(&self, child_id: &str, event: AgentEvent) {
        let sink = self
            .sink
            .lock()
            .unwrap()
            .clone()
            .expect("child event sink installed by the server");
        sink(child_id.to_string(), event);
    }
}

struct ChildBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    hooks: Arc<ChildHooks>,
}

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

#[async_trait]
impl SessionBackend for ChildBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("test-model".to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn set_child_event_sink(&mut self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        *self.hooks.sink.lock().unwrap() = Some(sink);
    }

    fn set_child_event_serializer(&mut self, serializer: Arc<dyn ChildEventSerializer>) {
        *self.hooks.serializer.lock().unwrap() = Some(serializer);
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;
        let message = assistant_with_usage("parent reply", None);
        let events = [
            AgentEvent::AgentStart,
            AgentEvent::TurnStart { turn: 0 },
            AgentEvent::MessageStart {
                message: Message::assistant(vec![]),
            },
            AgentEvent::MessageEnd {
                message: message.clone(),
            },
            AgentEvent::TurnEnd { turn: 0 },
            AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        ];
        for event in &events {
            on_event(event);
        }
        self.store
            .append(&self.session_id, EntryKind::Message { message })?;
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

fn spawn_child_server(
    root: std::path::PathBuf,
    hooks: Arc<ChildHooks>,
    requests: Arc<Mutex<Vec<BackendRequest>>>,
) -> (TestClient, JoinHandle<Result<(), LoomError>>) {
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    serve_connection(config, child_factory(root, hooks, requests))
}

fn serve_connection(
    config: ServerConfig,
    factory: BackendFactory,
) -> (TestClient, JoinHandle<Result<(), LoomError>>) {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(read, write, config, factory).await });
    (TestClient::new(client_io), handle)
}

fn child_factory(
    root: std::path::PathBuf,
    hooks: Arc<ChildHooks>,
    requests: Arc<Mutex<Vec<BackendRequest>>>,
) -> BackendFactory {
    Arc::new(move |request: BackendRequest| {
        requests.lock().unwrap().push(request.clone());
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(ChildBackend {
            session_id,
            store,
            hooks: hooks.clone(),
        }))
    })
}

fn child_event_stream(view: &[SessionEventParams], child_id: &str) -> Vec<SessionEventParams> {
    view.iter()
        .filter(|params| params.session_id == child_id)
        .cloned()
        .collect()
}

fn event_messages(params: &SessionEventParams) -> Option<String> {
    match &params.event {
        SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => Some(
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

fn assert_no_child_notifications(client: &TestClient, child_id: &str) {
    let stray: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| {
            message.get("method").and_then(Value::as_str) == Some("session/event")
                && message
                    .get("params")
                    .and_then(|params| params.get("session_id"))
                    .and_then(Value::as_str)
                    == Some(child_id)
        })
        .collect();
    assert!(stray.is_empty(), "unexpected child events: {stray:?}");
}

#[tokio::test]
async fn child_events_are_forwarded_with_child_id_without_touching_parent_journal() {
    let dir = TempDir::new().unwrap();
    let sessions_root = dir.path().join("sessions");
    let hooks = Arc::new(ChildHooks::default());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (mut client, _handle) = spawn_child_server(sessions_root, hooks.clone(), requests.clone());
    client.initialize().await;

    let parent_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    client
        .call(
            "session/prompt",
            prompt_params(&parent_id, "hello", "follow_up"),
        )
        .await;
    let parent_events = client
        .events_until(|params| {
            params.session_id == parent_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        })
        .await;
    assert!(
        parent_events
            .iter()
            .all(|params| params.session_id == parent_id)
    );
    let loaded = client
        .call("session/load", json!({"session_id": parent_id}))
        .await;
    let parent_seq = loaded["snapshot"]["seq"].as_u64().unwrap();
    let log_epoch = loaded["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(parent_seq > 0);

    let child_id = "child-session-1";
    hooks.emit(child_id, AgentEvent::AgentStart);
    hooks.emit(child_id, AgentEvent::TurnStart { turn: 0 });
    hooks.emit(
        child_id,
        AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        },
    );
    hooks.emit(
        child_id,
        AgentEvent::MessageUpdate {
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "child".to_string(),
            },
        },
    );
    hooks.emit(
        child_id,
        AgentEvent::ToolExecutionStart {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            arguments: json!({"path": "a.txt"}),
        },
    );
    hooks.emit(
        child_id,
        AgentEvent::ToolExecutionEnd {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            result: ToolResult::text("contents"),
            is_error: false,
        },
    );
    hooks.emit(
        child_id,
        AgentEvent::MessageEnd {
            message: Message::assistant_text("child reply"),
        },
    );
    hooks.emit(child_id, AgentEvent::TurnEnd { turn: 0 });
    hooks.emit(
        child_id,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    );

    let seen = client
        .events_until(|params| {
            params.session_id == child_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        })
        .await;
    let child_events = child_event_stream(&seen, child_id);
    assert_eq!(child_events.len(), 9, "{child_events:?}");
    assert!(seen.iter().all(|params| params.session_id == child_id));
    for (index, params) in child_events.iter().enumerate() {
        assert_eq!(params.seq, index as u64 + 1);
        assert!(!params.event_id.is_empty());
        assert!(params.timestamp > 0);
    }
    assert!(matches!(child_events[0].event, SessionEvent::AgentStart));
    assert!(matches!(
        child_events[1].event,
        SessionEvent::TurnStart { index: 0, .. }
    ));
    assert!(matches!(
        child_events[2].event,
        SessionEvent::MessageStart {
            role: Role::Assistant,
            ..
        }
    ));
    assert!(matches!(
        child_events[3].event,
        SessionEvent::MessageDelta { .. }
    ));
    assert!(matches!(
        child_events[4].event,
        SessionEvent::ToolStart { ref tool_name, .. } if tool_name == "read"
    ));
    assert!(matches!(
        child_events[5].event,
        SessionEvent::ToolEnd { ref tool_name, is_error: false, .. } if tool_name == "read"
    ));
    assert_eq!(
        event_messages(&child_events[6]).as_deref(),
        Some("child reply")
    );
    assert!(matches!(
        child_events[7].event,
        SessionEvent::TurnEnd { reason: None, .. }
    ));
    assert!(matches!(
        child_events[8].event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    ));

    // Child events never register a runtime: the factory is only asked for the
    // parent session, and cancel/prompt for the child report it as unknown.
    let request_ids: Vec<Option<String>> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.session_id.clone())
        .collect();
    assert!(
        request_ids.iter().all(|id| id.as_deref() != Some(child_id)),
        "{request_ids:?}"
    );
    let cancel = client
        .call_err("session/cancel", json!({"session_id": child_id}))
        .await;
    assert_eq!(cancel["code"], -32002);
    let prompt = client
        .request(
            "session/prompt",
            prompt_params(child_id, "nope", "follow_up"),
        )
        .await
        .expect_err("child session must not be promptable");
    assert_eq!(prompt["code"], -32002);

    // Parent snapshot seq is unchanged, and replay after the parent cursor
    // contains no child events.
    let loaded = client
        .call("session/load", json!({"session_id": parent_id}))
        .await;
    assert_eq!(loaded["snapshot"]["seq"].as_u64(), Some(parent_seq));
    let resumed = client
        .call(
            "session/resume",
            json!({
                "session_id": parent_id,
                "after_seq": parent_seq,
                "log_epoch": log_epoch
            }),
        )
        .await;
    assert_eq!(resumed["replayed"], true);
    assert_no_child_notifications(&client, child_id);
}

#[tokio::test]
async fn child_events_forward_user_prompts_and_steered_inputs() {
    let dir = TempDir::new().unwrap();
    let sessions_root = dir.path().join("sessions");
    let hooks = Arc::new(ChildHooks::default());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (mut client, _handle) = spawn_child_server(sessions_root, hooks.clone(), requests);
    client.initialize().await;
    let _parent_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let child_id = "child-user-session";
    hooks.emit(child_id, AgentEvent::AgentStart);
    hooks.emit(child_id, AgentEvent::TurnStart { turn: 0 });
    let initial = Message::user("initial prompt");
    hooks.emit(
        child_id,
        AgentEvent::MessageStart {
            message: initial.clone(),
        },
    );
    hooks.emit(child_id, AgentEvent::MessageEnd { message: initial });
    hooks.emit(child_id, AgentEvent::TurnEnd { turn: 0 });
    hooks.emit(child_id, AgentEvent::TurnStart { turn: 1 });
    let steered = Message::user("steered prompt");
    hooks.emit(
        child_id,
        AgentEvent::MessageStart {
            message: steered.clone(),
        },
    );
    hooks.emit(child_id, AgentEvent::MessageEnd { message: steered });
    hooks.emit(child_id, AgentEvent::TurnEnd { turn: 1 });
    hooks.emit(
        child_id,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    );

    let seen = client
        .events_until(|params| {
            params.session_id == child_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        })
        .await;
    let child_events = child_event_stream(&seen, child_id);
    assert_eq!(child_events.len(), 10, "{child_events:?}");
    for (index, params) in child_events.iter().enumerate() {
        assert_eq!(params.seq, index as u64 + 1);
    }
    let assert_user_pair = |start: &SessionEventParams, end: &SessionEventParams, text: &str| {
        let start_id = match &start.event {
            SessionEvent::MessageStart {
                message_id,
                role: Role::User,
                ..
            } => message_id.clone(),
            other => panic!("expected user message_start, got {other:?}"),
        };
        match &end.event {
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } => {
                assert_eq!(message_id, &start_id);
                assert_eq!(message.role, Role::User);
                let actual = message
                    .content
                    .iter()
                    .find_map(|block| match block {
                        loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .expect("text block");
                assert_eq!(actual, text);
            }
            other => panic!("expected user message_end, got {other:?}"),
        }
    };
    assert_user_pair(&child_events[2], &child_events[3], "initial prompt");
    assert_user_pair(&child_events[6], &child_events[7], "steered prompt");
}

#[tokio::test]
async fn session_history_reports_forwarded_child_event_cursor() {
    let dir = TempDir::new().unwrap();
    let sessions_root = dir.path().join("sessions");
    let hooks = Arc::new(ChildHooks::default());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (mut client, _handle) = spawn_child_server(sessions_root.clone(), hooks.clone(), requests);
    client.initialize().await;
    let parent_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let store = FileSessionStore::new(sessions_root);
    let child_a = store.create().unwrap().id;
    let child_b = store.create().unwrap().id;

    let before = client
        .call("session/history", json!({"session_id": child_a}))
        .await;
    assert!(
        before.get("child_event_cursor").is_none(),
        "no forwarded events yet: {before}"
    );

    hooks.emit(&child_a, AgentEvent::AgentStart);
    hooks.emit(&child_a, AgentEvent::TurnStart { turn: 0 });
    hooks.emit(&child_b, AgentEvent::AgentStart);

    let seen = client
        .events_until(|params| {
            params.session_id == child_b && matches!(params.event, SessionEvent::AgentStart)
        })
        .await;
    let child_a_events = child_event_stream(&seen, &child_a);
    assert_eq!(child_a_events.len(), 2, "{child_a_events:?}");
    assert_eq!(
        child_a_events
            .iter()
            .map(|params| params.seq)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let child_b_events = child_event_stream(&seen, &child_b);
    assert_eq!(child_b_events.len(), 1, "{child_b_events:?}");
    assert_eq!(child_b_events[0].seq, 1, "per-child event sequence");

    let page_a = client
        .call("session/history", json!({"session_id": child_a}))
        .await;
    assert_eq!(page_a["child_event_cursor"].as_u64(), Some(2));
    let page_b = client
        .call("session/history", json!({"session_id": child_b}))
        .await;
    assert_eq!(page_b["child_event_cursor"].as_u64(), Some(1));
    let parent_page = client
        .call("session/history", json!({"session_id": parent_id}))
        .await;
    assert!(
        parent_page.get("child_event_cursor").is_none(),
        "parent history has no child event cursor: {parent_page}"
    );
}

#[tokio::test]
async fn session_history_cursor_matches_forwarded_child_seq_on_another_connection() {
    let dir = TempDir::new().unwrap();
    let sessions_root = dir.path().join("sessions");
    let hooks = Arc::new(ChildHooks::default());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let factory = child_factory(sessions_root.clone(), hooks.clone(), requests);
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (mut first, _first_handle) = serve_connection(config.clone(), factory.clone());
    let (mut second, _second_handle) = serve_connection(config, factory);
    first.initialize().await;
    second.initialize().await;
    let parent_id = first.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    first
        .call("session/subscribe", json!({"session_id": parent_id}))
        .await;
    // The second connection attaches to the runtime the first one created,
    // as a reconnecting or additional client does.
    second
        .call("session/subscribe", json!({"session_id": parent_id}))
        .await;
    let child_id = FileSessionStore::new(sessions_root).create().unwrap().id;

    hooks.emit(&child_id, AgentEvent::AgentStart);
    hooks.emit(&child_id, AgentEvent::TurnStart { turn: 0 });
    let seen = second
        .events_until(|params| {
            params.session_id == child_id && matches!(params.event, SessionEvent::TurnStart { .. })
        })
        .await;
    let forwarded: Vec<u64> = child_event_stream(&seen, &child_id)
        .iter()
        .map(|params| params.seq)
        .collect();
    assert_eq!(forwarded, vec![1, 2]);

    let page = second
        .call("session/history", json!({"session_id": child_id}))
        .await;
    assert_eq!(
        page["child_event_cursor"].as_u64(),
        Some(2),
        "history cursor must use the forwarded events' sequence namespace: {page}"
    );
}

#[tokio::test]
async fn session_history_reads_store_only_session_without_creating_runtime() {
    let dir = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let user = Message::user("stored prompt");
    let assistant = Message::assistant_text("stored reply");
    let user_id = store
        .append(
            &session_id,
            EntryKind::Message {
                message: user.clone(),
            },
        )
        .unwrap()
        .id;
    let assistant_id = store
        .append(
            &session_id,
            EntryKind::Message {
                message: assistant.clone(),
            },
        )
        .unwrap()
        .id;

    let factory_calls = Arc::new(AtomicUsize::new(0));
    let calls = factory_calls.clone();
    let factory: BackendFactory = Arc::new(move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(LoomError::new(
            ErrorKind::Internal,
            "session/history must not create a runtime",
        ))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store.clone());
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _handle = tokio::spawn(async move { serve(read, write, config, factory).await });
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 1}),
        )
        .await;
    assert_eq!(page["session_id"], session_id);
    assert_eq!(page["leaf"], assistant_id);
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(page["messages"][0]["entry_id"], assistant_id);
    assert_eq!(
        page["messages"][0]["message"]["content"][0]["text"],
        "stored reply"
    );
    assert_eq!(page["next_cursor"], assistant_id);

    let older = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": page["next_cursor"],
                "limit": 1
            }),
        )
        .await;
    assert_eq!(older["messages"].as_array().unwrap().len(), 1);
    assert_eq!(older["messages"][0]["entry_id"], user_id);
    assert!(older.get("next_cursor").is_none());

    let missing = client
        .call_err("session/history", json!({"session_id": "missing-session"}))
        .await;
    assert_eq!(missing["code"], -32002);
    assert_eq!(
        factory_calls.load(Ordering::SeqCst),
        0,
        "history must read the store directly"
    );
    let notifications: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .collect();
    assert!(notifications.is_empty(), "{notifications:?}");
}

#[tokio::test]
async fn session_history_waits_for_child_event_serializer_and_reports_atomic_cursor() {
    let dir = TempDir::new().unwrap();
    let sessions_root = dir.path().join("sessions");
    let hooks = Arc::new(ChildHooks::default());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (mut client, _handle) = spawn_child_server(sessions_root.clone(), hooks.clone(), requests);
    client.initialize().await;
    let _parent_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let child_id = FileSessionStore::new(sessions_root.clone())
        .create()
        .unwrap()
        .id;
    let serializer = hooks
        .serializer
        .lock()
        .unwrap()
        .clone()
        .expect("server installs child event serializer");
    let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
    let hooks_thread = hooks.clone();
    let root_thread = sessions_root.clone();
    let child_thread = child_id.clone();
    let emitter = std::thread::spawn(move || {
        let mut run = || {
            let store = FileSessionStore::new(root_thread.clone());
            store
                .append(
                    &child_thread,
                    EntryKind::Message {
                        message: Message::assistant_text("pending child reply"),
                    },
                )
                .unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
            hooks_thread.emit(
                &child_thread,
                AgentEvent::MessageEnd {
                    message: Message::assistant_text("pending child reply"),
                },
            );
        };
        serializer.serialize(&mut run);
    });
    locked_rx.recv().unwrap();
    let started = std::time::Instant::now();
    let page = client
        .call("session/history", json!({"session_id": child_id}))
        .await;
    let elapsed = started.elapsed();
    emitter.join().unwrap();
    assert!(
        elapsed >= std::time::Duration::from_millis(80),
        "history must wait for the child-event serializer critical section: {elapsed:?}"
    );
    assert_eq!(
        page["child_event_cursor"].as_u64(),
        Some(1),
        "history must report the forwarded cursor after waiting: {page}"
    );
    assert!(
        page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["message"]["content"][0]["text"] == "pending child reply"),
        "history must include the persisted child message: {page}"
    );
}
