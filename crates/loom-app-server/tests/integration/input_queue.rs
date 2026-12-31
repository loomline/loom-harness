//! Authoritative protocol input queue and atomic `session/dequeue_input` tests.

use crate::common;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_params, spawn_server,
};
use loom_app_server::BackendCapabilities;
use loom_core::{AgentEndReason, AgentEvent, AgentInput};
use loom_protocol::{SessionEvent, StreamingBehavior, methods};
use serde_json::json;
use tokio::sync::Notify;

fn second_script(text: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd {
            message: assistant_with_usage(text, None),
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ]
}

async fn next_queued_event(client: &mut common::TestClient) -> Vec<loom_protocol::QueuedInputItem> {
    loop {
        let params = client.next_event().await;
        if let SessionEvent::QueuedInputsUpdated { items } = params.event {
            return items;
        }
    }
}

#[tokio::test]
async fn capabilities_advertise_input_queue_and_dequeue_method() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    let init = client.initialize().await;
    assert_eq!(init["capabilities"]["input_queue"], json!(true));
    let advertised = init["capabilities"]["methods"].as_array().unwrap();
    assert!(advertised.contains(&json!(methods::SESSION_DEQUEUE_INPUT)));
}

#[tokio::test]
async fn follow_up_inputs_appear_in_snapshot_and_dequeue_before_promotion() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![
        RunBehavior::Gated {
            started: started.clone(),
            release: release.clone(),
        },
        RunBehavior::Script(second_script("second")),
    ]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let first = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    assert_eq!(first["queued"], false);
    started.notified().await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "keep me", "follow_up"),
        )
        .await;
    let q1 = next_queued_event(&mut client).await;
    assert_eq!(q1.len(), 1);
    assert_eq!(q1[0].text, "keep me");
    assert_eq!(q1[0].behavior, StreamingBehavior::FollowUp);

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "remove me", "follow_up"),
        )
        .await;
    let q2 = next_queued_event(&mut client).await;
    assert_eq!(q2.len(), 2);
    let remove_id = q2[1].id.clone();

    let load = client
        .call("session/load", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        load["snapshot"]["queued_inputs"].as_array().unwrap().len(),
        2
    );

    let dequeued = client
        .call(
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": session_id, "input_id": remove_id }),
        )
        .await;
    assert_eq!(dequeued["removed"]["id"], json!(remove_id));
    assert_eq!(dequeued["removed"]["text"], json!("remove me"));

    let q_after = next_queued_event(&mut client).await;
    assert_eq!(q_after.len(), 1);
    assert_eq!(q_after[0].text, "keep me");

    // Re-dequeue returns null.
    let again = client
        .call(
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": session_id, "input_id": remove_id }),
        )
        .await;
    assert!(again["removed"].is_null());

    release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("first turn ends");
    let _ = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("kept follow-up runs");

    let inputs = env.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(format!("{:?}", inputs[0]).contains("first"));
    assert!(format!("{:?}", inputs[1]).contains("keep me"));
}

#[tokio::test]
async fn cancel_clears_follow_ups_and_broadcasts_empty_queue() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    started.notified().await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "queued item", "follow_up"),
        )
        .await;
    let queued = next_queued_event(&mut client).await;
    assert_eq!(queued.len(), 1);

    let _ = client
        .call("session/cancel", json!({ "session_id": session_id }))
        .await;
    let cleared = next_queued_event(&mut client).await;
    assert!(cleared.is_empty());

    release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end()).await;
}

struct AtomicSteerSink {
    next_id: Mutex<u64>,
    items: Mutex<Vec<(String, AgentInput)>>,
}

impl AtomicSteerSink {
    fn new() -> Self {
        Self {
            next_id: Mutex::new(1),
            items: Mutex::new(Vec::new()),
        }
    }
}

impl loom_app_server::SteerSink for AtomicSteerSink {
    fn steer(&self, input: AgentInput) -> bool {
        self.steer_with_id(input).0
    }

    fn steer_with_id(&self, input: AgentInput) -> (bool, Option<String>) {
        let mut next = self.next_id.lock().unwrap();
        let id = format!("s-{}", *next);
        *next += 1;
        self.items.lock().unwrap().push((id.clone(), input));
        (true, Some(id))
    }

    fn remove_steer(&self, steer_id: &str) -> bool {
        let mut items = self.items.lock().unwrap();
        let Some(pos) = items.iter().position(|(id, _)| id == steer_id) else {
            return false;
        };
        items.remove(pos);
        true
    }

    fn queued_steer_ids(&self) -> Option<Vec<String>> {
        Some(
            self.items
                .lock()
                .unwrap()
                .iter()
                .map(|(id, _)| id.clone())
                .collect(),
        )
    }

    fn drain_undelivered(&self) -> Vec<AgentInput> {
        self.items
            .lock()
            .unwrap()
            .drain(..)
            .map(|(_, input)| input)
            .collect()
    }
}

struct AtomicSteerBackend {
    session_id: String,
    store: Arc<dyn loom_session::SessionStore>,
    sink: Arc<AtomicSteerSink>,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl loom_app_server::SessionBackend for AtomicSteerBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn loom_session::SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn loom_app_server::SteerSink> {
        Box::new(SharedSink(self.sink.clone()))
    }
    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: loom_core::CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, loom_core::LoomError> {
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        self.started.notify_one();
        self.release.notified().await;
        on_event(&AgentEvent::MessageEnd {
            message: assistant_with_usage("done", None),
        });
        on_event(&AgentEvent::TurnEnd { turn: 0 });
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }
    async fn compact(
        &mut self,
        _cancel: loom_core::CancellationToken,
    ) -> Result<bool, loom_core::LoomError> {
        Ok(false)
    }
}

struct SharedSink(Arc<AtomicSteerSink>);

impl loom_app_server::SteerSink for SharedSink {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.steer(input)
    }
    fn steer_with_id(&self, input: AgentInput) -> (bool, Option<String>) {
        self.0.steer_with_id(input)
    }
    fn remove_steer(&self, steer_id: &str) -> bool {
        self.0.remove_steer(steer_id)
    }
    fn queued_steer_ids(&self) -> Option<Vec<String>> {
        self.0.queued_steer_ids()
    }
    fn drain_undelivered(&self) -> Vec<AgentInput> {
        self.0.drain_undelivered()
    }
}

#[tokio::test]
async fn steer_dequeue_atomically_removes_unconsumed_steer_from_backend() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_session::FileSessionStore::new(dir.path()));
    let env = TestEnv::new(vec![]);
    let sink = Arc::new(AtomicSteerSink::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let factory: loom_app_server::BackendFactory = {
        let store = store.clone();
        let sink = sink.clone();
        let started = started.clone();
        let release = release.clone();
        Arc::new(move |_req| {
            let id = store.create()?.id;
            Ok(Box::new(AtomicSteerBackend {
                session_id: id,
                store: store.clone(),
                sink: sink.clone(),
                started: started.clone(),
                release: release.clone(),
            }))
        })
    };
    let config = loom_app_server::ServerConfig::new(env.server_config().blob_store);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let _handle = tokio::spawn(async move {
        loom_app_server::serve(server_read, server_write, config, factory).await
    });
    let mut client = common::TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    started.notified().await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "steer draft", "steer"),
        )
        .await;
    let queued = next_queued_event(&mut client).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].behavior, StreamingBehavior::Steer);
    assert_eq!(sink.items.lock().unwrap().len(), 1);

    let removed = client
        .call(
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": session_id, "input_id": queued[0].id }),
        )
        .await;
    assert_eq!(removed["removed"]["text"], json!("steer draft"));
    assert!(sink.items.lock().unwrap().is_empty());

    let updated = next_queued_event(&mut client).await;
    assert!(updated.is_empty());

    // Simulate a steer already consumed from the backend queue.
    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "already delivered", "steer"),
        )
        .await;
    let queued2 = next_queued_event(&mut client).await;
    sink.items.lock().unwrap().clear();
    let missed = client
        .call(
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": session_id, "input_id": queued2[0].id }),
        )
        .await;
    assert!(missed["removed"].is_null());
    let updated2 = next_queued_event(&mut client).await;
    assert!(updated2.is_empty());

    release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end()).await;
}

#[tokio::test]
async fn capability_disabled_hides_and_rejects_dequeue_input() {
    let env = TestEnv::new(vec![]);
    let caps = BackendCapabilities {
        input_queue: false,
        ..BackendCapabilities::default()
    };
    let config = env.server_config().with_capabilities(caps);
    let (mut client, _handle) = common::spawn_server_with(&env, config, 64 * 1024);
    let init = client.initialize().await;
    assert!(init["capabilities"].get("input_queue").is_none());
    let advertised = init["capabilities"]["methods"].as_array().unwrap();
    assert!(!advertised.contains(&json!(methods::SESSION_DEQUEUE_INPUT)));

    let err = client
        .call_err(
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": "s1", "input_id": "q-1" }),
        )
        .await;
    assert_eq!(
        err["code"],
        json!(loom_protocol::error_codes::METHOD_NOT_FOUND)
    );
}

#[tokio::test]
async fn steer_discarded_before_completed_without_user_message_end_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_session::FileSessionStore::new(dir.path()));
    let env = TestEnv::new(vec![]);
    let sink = Arc::new(AtomicSteerSink::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let factory: loom_app_server::BackendFactory = {
        let store = store.clone();
        let sink = sink.clone();
        let started = started.clone();
        let release = release.clone();
        Arc::new(move |_req| {
            let id = store.create()?.id;
            Ok(Box::new(AtomicSteerBackend {
                session_id: id,
                store: store.clone(),
                sink: sink.clone(),
                started: started.clone(),
                release: release.clone(),
            }))
        })
    };
    let config = loom_app_server::ServerConfig::new(env.server_config().blob_store);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let _handle = tokio::spawn(async move {
        loom_app_server::serve(server_read, server_write, config, factory).await
    });
    let mut client = common::TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    started.notified().await;

    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "ephemeral steer", "steer"),
        )
        .await;
    let queued = next_queued_event(&mut client).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].behavior, StreamingBehavior::Steer);

    // Backend silently consumes/discards the steer without emitting a user MessageEnd
    // and without leaving it in drain_undelivered().
    sink.items.lock().unwrap().clear();
    release.notify_one();

    let mut saw_cleared = false;
    let mut saw_agent_end = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(saw_cleared && saw_agent_end) {
            let params = client.next_event().await;
            match params.event {
                SessionEvent::QueuedInputsUpdated { items } => {
                    assert!(
                        items.is_empty(),
                        "expected empty queued inputs, got {items:?}"
                    );
                    saw_cleared = true;
                }
                SessionEvent::AgentEnd { .. } => {
                    saw_agent_end = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected steer clear and AgentEnd");

    let load = client
        .call("session/load", json!({ "session_id": session_id }))
        .await;
    assert!(
        load["snapshot"]
            .get("queued_inputs")
            .and_then(|v| v.as_array())
            .is_none_or(Vec::is_empty)
    );
}
