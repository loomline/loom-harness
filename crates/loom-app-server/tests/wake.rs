mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{
    MemoryBlobStore, TestClient, assert_no_pending_events, assistant_with_usage, create_session,
    prompt_params,
};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, WakeInput, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
    PermissionBroker, Role,
};
use loom_protocol::{SessionEvent, SessionEventParams};
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind,
    subagent_notification_message,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

enum Behavior {
    Reply(String),
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
        reply: String,
    },
}

#[derive(Default)]
struct WakeHooks {
    notifier: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    wake_inputs: Mutex<VecDeque<WakeInput>>,
    behaviors: Mutex<VecDeque<Behavior>>,
    run_inputs: Mutex<Vec<AgentInput>>,
    wake_runs: Mutex<Vec<AgentInput>>,
    steers: Arc<Mutex<Vec<AgentInput>>>,
    compact_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl WakeHooks {
    fn push_behavior(&self, behavior: Behavior) {
        self.behaviors.lock().unwrap().push_back(behavior);
    }

    fn queue_wake(&self, text: &str) {
        self.wake_inputs
            .lock()
            .unwrap()
            .push_back(WakeInput::new(AgentInput::text(text)));
        self.notify();
    }

    fn queue_wake_silent(&self, text: &str) {
        self.wake_inputs
            .lock()
            .unwrap()
            .push_back(WakeInput::new(AgentInput::text(text)));
    }

    fn queue_entry_backed(&self, text: &str) {
        self.wake_inputs
            .lock()
            .unwrap()
            .push_back(WakeInput::entry_backed(AgentInput::text(text)));
        self.notify();
    }

    fn queue_unreserved(&self, text: &str) {
        self.wake_inputs
            .lock()
            .unwrap()
            .push_back(WakeInput::new(AgentInput::text(text)).with_reserved_slot(false));
        self.notify();
    }

    fn notify(&self) {
        let notifier = self.notifier.lock().unwrap().clone();
        if let Some(notifier) = notifier {
            notifier();
        }
    }
}

struct WakeSteerSink(Arc<Mutex<Vec<AgentInput>>>);

impl SteerSink for WakeSteerSink {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.lock().unwrap().push(input);
        true
    }
}

struct WakeBackend {
    session_id: String,
    store: Arc<FileSessionStore>,
    model: Option<String>,
    hooks: Arc<WakeHooks>,
}

impl WakeBackend {
    fn append_assistant(&self, text: &str) -> Result<(), LoomError> {
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: assistant_with_usage(text, None),
            },
        )?;
        Ok(())
    }

    async fn run_behavior(
        &mut self,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let behavior = self
            .hooks
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Behavior::Reply("unexpected wake turn".to_string()));
        let reply = match behavior {
            Behavior::Reply(reply) => reply,
            Behavior::Gated {
                started,
                release,
                reply,
            } => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                started.notify_one();
                tokio::select! {
                    _ = release.notified() => {}
                    _ = cancel.cancelled() => {
                        let mut emit = |event: AgentEvent| on_event(&event);
                        emit(AgentEvent::AgentEnd { reason: AgentEndReason::Cancelled });
                        return Ok(AgentEndReason::Cancelled);
                    }
                }
                reply
            }
        };
        {
            let mut emit = |event: AgentEvent| on_event(&event);
            emit(AgentEvent::AgentStart);
            emit(AgentEvent::TurnStart { turn: 0 });
        }
        self.append_assistant(&reply)?;
        {
            let mut emit = |event: AgentEvent| on_event(&event);
            emit(AgentEvent::MessageEnd {
                message: assistant_with_usage(&reply, None),
            });
            emit(AgentEvent::TurnEnd { turn: 0 });
            emit(AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            });
        }
        Ok(AgentEndReason::Completed)
    }
}

#[async_trait]
impl SessionBackend for WakeBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(WakeSteerSink(self.hooks.steers.clone()))
    }

    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        *self.hooks.notifier.lock().unwrap() = Some(notifier);
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.hooks.wake_inputs.lock().unwrap().drain(..).collect()
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.hooks.run_inputs.lock().unwrap().push(input.clone());
        let user_message = input.to_user_message();
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: user_message.clone(),
            },
        )?;
        on_event(&AgentEvent::MessageStart {
            message: user_message.clone(),
        });
        on_event(&AgentEvent::MessageEnd {
            message: user_message,
        });
        self.run_behavior(cancel, on_event).await
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.hooks.wake_runs.lock().unwrap().push(input);
        self.run_behavior(cancel, on_event).await
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        let gate = self.hooks.compact_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        Ok(true)
    }
}

struct WakeEnv {
    _tmp: TempDir,
    hooks: Arc<WakeHooks>,
    root: std::path::PathBuf,
}

impl WakeEnv {
    fn store(&self) -> FileSessionStore {
        FileSessionStore::new(self.root.clone())
    }
}

fn spawn_wake_server() -> (TestClient, JoinHandle<Result<(), LoomError>>, WakeEnv) {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().join("sessions");
    let hooks = Arc::new(WakeHooks::default());
    let blobs = Arc::new(MemoryBlobStore::default());
    let mut config = ServerConfig::new(blobs);
    config.server_name = "loom-app-server-wake-test".to_string();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let factory_hooks = hooks.clone();
    let factory_root = root.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store = Arc::new(FileSessionStore::new(factory_root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(WakeBackend {
            session_id,
            store,
            model: Some("wake-model".to_string()),
            hooks: factory_hooks.clone(),
        }))
    });
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (
        TestClient::new(client_io),
        handle,
        WakeEnv {
            _tmp: tmp,
            hooks,
            root,
        },
    )
}

fn user_texts(events: &[SessionEventParams]) -> Vec<String> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                match message.content.first() {
                    Some(loom_core::ContentBlock::Text { text }) => Some(text.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn assistant_texts(events: &[SessionEventParams]) -> Vec<String> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                match message.content.first() {
                    Some(loom_core::ContentBlock::Text { text }) => Some(text.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

async fn collect_agent_ends(client: &mut TestClient, count: usize) -> Vec<SessionEventParams> {
    let mut events = Vec::new();
    let mut ends = 0;
    while ends < count {
        let params = tokio::time::timeout(Duration::from_secs(2), client.next_event())
            .await
            .expect("events before timeout");
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            ends += 1;
        }
        events.push(params);
    }
    events
}

#[tokio::test]
async fn idle_wake_runs_wake_turn_and_follow_up_prompt_still_works() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.hooks
        .push_behavior(Behavior::Reply("wake reply".into()));
    env.hooks
        .queue_wake("[subagent notification: completed] child done");

    let events = collect_agent_ends(&mut client, 1).await;
    assert_eq!(
        user_texts(&events),
        vec!["[subagent notification: completed] child done"]
    );
    assert_eq!(assistant_texts(&events), vec!["wake reply"]);
    let wake_turn = match &events[0].event {
        SessionEvent::MessageStart {
            role: Role::User,
            turn_id,
            ..
        } => turn_id.clone(),
        other => panic!("expected first wake user message, got {other:?}"),
    };
    assert!(!wake_turn.is_empty());
    assert!(
        env.hooks.wake_runs.lock().unwrap().len() == 1,
        "idle wake must call run_wake_turn"
    );
    assert!(
        env.hooks.run_inputs.lock().unwrap().is_empty(),
        "idle wake must not call run_turn"
    );
    assert!(
        format!("{:?}", env.hooks.wake_runs.lock().unwrap()[0]).contains("child done"),
        "wake turn receives the framed notification input"
    );

    env.hooks
        .push_behavior(Behavior::Reply("prompt reply".into()));
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello again", "follow_up"),
        )
        .await;
    let events = collect_agent_ends(&mut client, 1).await;
    assert_eq!(user_texts(&events), vec!["hello again"]);
    assert_eq!(assistant_texts(&events), vec!["prompt reply"]);
    assert_eq!(env.hooks.wake_runs.lock().unwrap().len(), 1);
    let run_inputs = env.hooks.run_inputs.lock().unwrap().clone();
    assert_eq!(run_inputs.len(), 1);
    assert!(format!("{:?}", run_inputs[0]).contains("hello again"));
}

#[tokio::test]
async fn multiple_wake_inputs_process_in_order() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let _session_id = create_session(&mut client).await;

    env.hooks.push_behavior(Behavior::Reply("one".into()));
    env.hooks.push_behavior(Behavior::Reply("two".into()));
    env.hooks.push_behavior(Behavior::Reply("three".into()));
    env.hooks.queue_wake_silent("wake 0");
    env.hooks.queue_wake_silent("wake 1");
    env.hooks.queue_wake_silent("wake 2");
    env.hooks.notify();

    let events = collect_agent_ends(&mut client, 3).await;
    assert_eq!(user_texts(&events), vec!["wake 0", "wake 1", "wake 2"]);
    assert_eq!(assistant_texts(&events), vec!["one", "two", "three"]);
    let wake_runs = env.hooks.wake_runs.lock().unwrap().clone();
    assert_eq!(wake_runs.len(), 3);
    for (index, input) in wake_runs.iter().enumerate() {
        assert!(
            format!("{input:?}").contains(&format!("wake {index}")),
            "wake turn {index} must receive its input in drain order"
        );
    }
    assert!(env.hooks.run_inputs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_during_active_turn_queues_wake_follow_up() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: started.clone(),
        release: release.clone(),
        reply: "prompt done".into(),
    });
    env.hooks
        .push_behavior(Behavior::Reply("wake reply".into()));

    let first = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "long prompt", "follow_up"),
        )
        .await;
    let first_turn = first["turn_id"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("prompt turn started");

    env.hooks
        .queue_wake("[subagent notification: completed] late");
    tokio::time::sleep(Duration::from_millis(20)).await;
    release.notify_one();

    let events = collect_agent_ends(&mut client, 2).await;
    assert_eq!(
        user_texts(&events),
        vec!["long prompt", "[subagent notification: completed] late"]
    );
    assert_eq!(assistant_texts(&events), vec!["prompt done", "wake reply"]);

    let user_turns: Vec<String> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageStart {
                role: Role::User,
                turn_id,
                ..
            } => Some(turn_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(user_turns[0], first_turn);
    assert_ne!(
        user_turns[1], first_turn,
        "wake input behind a running turn allocates a follow-up turn"
    );
    assert_eq!(env.hooks.run_inputs.lock().unwrap().len(), 1);
    assert_eq!(env.hooks.wake_runs.lock().unwrap().len(), 1);
    assert!(env.hooks.steers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_during_compaction_runs_after_compaction() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *env.hooks.compact_gate.lock().unwrap() = Some((started.clone(), release.clone()));
    env.hooks
        .push_behavior(Behavior::Reply("after compact".into()));

    let compact_id = client
        .request_id("session/compact", json!({"session_id": session_id}))
        .await;
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("compaction started");

    env.hooks
        .queue_wake("[subagent notification: completed] during compact");
    tokio::time::sleep(Duration::from_millis(20)).await;
    release.notify_one();

    let compact = tokio::time::timeout(Duration::from_secs(2), client.wait_response(compact_id))
        .await
        .expect("compact response before timeout")
        .expect("compact succeeds");
    assert_eq!(compact["status"], "compacted");

    let events = collect_agent_ends(&mut client, 1).await;
    assert_eq!(
        user_texts(&events),
        vec!["[subagent notification: completed] during compact"]
    );
    assert_eq!(assistant_texts(&events), vec!["after compact"]);
    assert_eq!(env.hooks.wake_runs.lock().unwrap().len(), 1);
    assert!(env.hooks.run_inputs.lock().unwrap().is_empty());
}

fn append_notification(
    store: &FileSessionStore,
    session_id: &str,
    child_id: &str,
    text: &str,
) -> String {
    store
        .append(
            session_id,
            EntryKind::SubagentNotification {
                child_session_id: child_id.to_string(),
                kind: SubagentNotificationKind::Completed,
                text: text.to_string(),
                definition: None,
                tool_use_id: None,
                usage: None,
            },
        )
        .expect("append notification");
    subagent_notification_message(SubagentNotificationKind::Completed, child_id, None, text)
}

fn snapshot_messages(response: &serde_json::Value) -> Vec<serde_json::Value> {
    response["snapshot"]["messages"]
        .as_array()
        .expect("snapshot messages")
        .clone()
}

#[tokio::test]
async fn snapshots_and_history_agree_on_ordinary_steered_and_notification_messages() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.hooks
        .push_behavior(Behavior::Reply("first reply".into()));
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello ordinary", "follow_up"),
        )
        .await;
    collect_agent_ends(&mut client, 1).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: started.clone(),
        release: release.clone(),
        reply: "long done".into(),
    });
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "long prompt", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("prompt turn started");

    let steered = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "steer message", "steer"),
        )
        .await;
    assert_eq!(steered["queued"], true);
    env.store()
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("steer message"),
            },
        )
        .expect("persist steered message");

    release.notify_one();
    collect_agent_ends(&mut client, 1).await;

    let wake_started = Arc::new(Notify::new());
    let wake_release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: wake_started.clone(),
        release: wake_release.clone(),
        reply: "wake reply".into(),
    });
    let framed = append_notification(&env.store(), &session_id, "child-1", "child done");
    env.hooks.queue_entry_backed(&framed);
    tokio::time::timeout(Duration::from_secs(1), wake_started.notified())
        .await
        .expect("wake turn started");

    let history = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 100}),
        )
        .await;
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let subscribed = client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    let history_messages = history["messages"].as_array().unwrap().clone();
    assert_eq!(snapshot_messages(&loaded), history_messages, "{loaded:?}");
    assert_eq!(snapshot_messages(&subscribed), history_messages);
    let user_messages = user_texts(
        &history_messages
            .iter()
            .map(|item| SessionEventParams {
                session_id: session_id.clone(),
                log_epoch: 1,
                seq: 0,
                event_id: String::new(),
                timestamp: 0,
                execution: None,
                frame: None,
                event: SessionEvent::MessageEnd {
                    message_id: String::new(),
                    message: serde_json::from_value(item["message"].clone()).unwrap(),
                    context: None,
                },
            })
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        user_messages
            .iter()
            .filter(|text| text.starts_with("[subagent notification:"))
            .count(),
        1,
        "{user_messages:?}"
    );
    assert_eq!(
        user_messages,
        vec![
            "hello ordinary".to_string(),
            "long prompt".to_string(),
            "steer message".to_string(),
            framed.clone(),
        ]
    );

    wake_release.notify_one();
    collect_agent_ends(&mut client, 1).await;
}

#[tokio::test]
async fn unsubscribed_runtime_does_not_start_wake_turns() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(result["unsubscribed"], true);

    env.hooks
        .push_behavior(Behavior::Reply("should not run".into()));
    env.hooks
        .queue_wake("[subagent notification: completed] orphan");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(env.hooks.wake_runs.lock().unwrap().is_empty());
    assert!(env.hooks.run_inputs.lock().unwrap().is_empty());
    assert_no_pending_events(&mut client, &session_id).await;
}

#[tokio::test]
async fn unreserved_wake_input_is_not_promoted() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.hooks
        .queue_unreserved("[subagent notification: completed] unreserved");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(env.hooks.wake_runs.lock().unwrap().is_empty());
    assert_no_pending_events(&mut client, &session_id).await;

    env.hooks
        .push_behavior(Behavior::Reply("reserved reply".into()));
    env.hooks
        .queue_wake("[subagent notification: completed] reserved");
    let events = collect_agent_ends(&mut client, 1).await;
    assert_eq!(
        user_texts(&events),
        vec!["[subagent notification: completed] reserved"]
    );
    assert_eq!(assistant_texts(&events), vec!["reserved reply"]);
    assert_eq!(env.hooks.wake_runs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn deleted_runtime_does_not_start_wake_turns() {
    let (mut client, _handle, env) = spawn_wake_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    client
        .call("session/delete", json!({"session_id": session_id}))
        .await;

    env.hooks
        .push_behavior(Behavior::Reply("should not run".into()));
    env.hooks
        .queue_wake("[subagent notification: completed] deleted");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(env.hooks.wake_runs.lock().unwrap().is_empty());
    assert!(env.hooks.run_inputs.lock().unwrap().is_empty());
    assert_no_pending_events(&mut client, &session_id).await;
}
