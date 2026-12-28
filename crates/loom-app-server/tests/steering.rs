mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_params, spawn_server,
};
use loom_core::{AgentEndReason, AgentEvent, Role};
use loom_protocol::SessionEvent;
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

#[tokio::test]
async fn steer_after_agent_end_routes_to_follow_up_instead_of_ended_turn() {
    let emitted = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![
        RunBehavior::GatedEnd {
            emitted: emitted.clone(),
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
    let first_turn = first["turn_id"].as_str().unwrap().to_string();
    client.until_agent_end().await;

    // The first turn task still occupies the active slot (blocked until
    // release), but the backend turn already ended. A steer must queue a
    // follow-up turn instead of attaching to the ended turn.
    let steer = tokio::time::timeout(
        Duration::from_secs(1),
        client.call(
            "session/prompt",
            prompt_params(&session_id, "after end", "steer"),
        ),
    )
    .await
    .expect("steer must not block on the ended turn");
    assert_eq!(steer["queued"], true);
    let steer_turn = steer["turn_id"].as_str().unwrap();
    assert_ne!(
        steer_turn, first_turn,
        "steer after agent_end must allocate a follow-up turn"
    );

    release.notify_one();
    let events = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("follow-up turn must run after the blocked turn task finishes");
    assert!(events.iter().any(|params| match &params.event {
        SessionEvent::MessageEnd { message, .. } if message.role == Role::User => message
            .content
            .iter()
            .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text == "after end")),
        _ => false,
    }));
    let inputs = env.inputs();
    assert_eq!(inputs.len(), 2, "follow-up input must start a second turn");
    assert!(format!("{:?}", inputs[1]).contains("after end"));
    assert!(
        !format!("{:?}", env.hooks.steers.lock().unwrap()).contains("after end"),
        "ended turn must not receive the steer"
    );
}

#[tokio::test]
async fn steer_targets_active_turn_and_follow_ups_queue_in_order() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![
        RunBehavior::Gated {
            started: started.clone(),
            release: release.clone(),
        },
        RunBehavior::Script(second_script("second")),
        RunBehavior::Script(second_script("third")),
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
    let first_turn = first["turn_id"].as_str().unwrap().to_string();
    started.notified().await;

    // Steer joins the running turn and is delivered through the steer sink.
    let steer = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "steer me", "steer"),
        )
        .await;
    assert_eq!(steer["queued"], true);
    assert_eq!(steer["turn_id"].as_str().unwrap(), first_turn);
    let mut steer_delivered = false;
    for _ in 0..200 {
        let steered = env.hooks.steers.lock().unwrap().clone();
        if steered
            .iter()
            .any(|input| format!("{input:?}").contains("steer me"))
        {
            steer_delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(steer_delivered, "steer input must reach the steer sink");

    // Follow-ups allocate new turn ids and run after the active turn ends.
    let follow_one = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "follow one", "follow_up"),
        )
        .await;
    assert_eq!(follow_one["queued"], true);
    let second_turn = follow_one["turn_id"].as_str().unwrap().to_string();
    assert_ne!(second_turn, first_turn);
    let follow_two = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "follow two", "follow_up"),
        )
        .await;
    assert_eq!(follow_two["queued"], true);
    let third_turn = follow_two["turn_id"].as_str().unwrap().to_string();
    assert_ne!(third_turn, second_turn);
    assert_ne!(third_turn, first_turn);

    release.notify_one();

    // Collect through all three agent_end events.
    let mut events = Vec::new();
    let mut agent_ends = 0;
    while agent_ends < 3 {
        let params = client.next_event().await;
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            agent_ends += 1;
        }
        events.push(params);
    }
    let durable_events: Vec<_> = events
        .iter()
        .filter(|params| !params.event.is_transient())
        .collect();
    for (index, params) in durable_events.iter().enumerate() {
        assert_eq!(params.seq, index as u64 + 1);
    }

    let user_starts: Vec<(String, String)> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageStart {
                role: Role::User,
                turn_id,
                ..
            } => Some(turn_id.clone()),
            _ => None,
        })
        .map(|turn| (turn, String::new()))
        .collect();
    assert_eq!(user_starts.len(), 4);
    assert_eq!(user_starts[0].0, first_turn);
    assert_eq!(
        user_starts[1].0, first_turn,
        "accepted steer inputs synthesize a user message pair for the active turn"
    );
    assert_eq!(user_starts[2].0, second_turn);
    assert_eq!(user_starts[3].0, third_turn);

    let user_texts: Vec<String> = events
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
        .collect();
    assert_eq!(
        user_texts,
        vec!["first", "steer me", "follow one", "follow two"]
    );

    let assistant_texts: Vec<String> = events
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
        .collect();
    assert_eq!(assistant_texts, vec!["partial", "second", "third"]);

    // Backend saw three turns in queue order; the steer was not a turn.
    let inputs = env.inputs();
    assert_eq!(inputs.len(), 3);
    assert!(format!("{:?}", inputs[0]).contains("first"));
    assert!(format!("{:?}", inputs[1]).contains("follow one"));
    assert!(format!("{:?}", inputs[2]).contains("follow two"));

    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["status"], "idle");
    // The synthesized steer message_end is covered by the snapshot seq, so the
    // snapshot keeps it even though this scripted backend never stored it.
    assert_eq!(load["snapshot"]["messages"].as_array().unwrap().len(), 7);
}

struct ClosingSteerSink {
    queue: Arc<std::sync::Mutex<Vec<loom_core::AgentInput>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    reject_steer: bool,
}

impl loom_app_server::SteerSink for ClosingSteerSink {
    fn steer(&self, input: loom_core::AgentInput) -> bool {
        if self.reject_steer || self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        self.queue.lock().unwrap().push(input);
        true
    }

    fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn drain_undelivered(&self) -> Vec<loom_core::AgentInput> {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        std::mem::take(&mut *self.queue.lock().unwrap())
    }
}

struct RaceBackend {
    session_id: String,
    store: Arc<loom_session::FileSessionStore>,
    queue: Arc<std::sync::Mutex<Vec<loom_core::AgentInput>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    reject_steer: bool,
    behaviors: std::collections::VecDeque<RaceBehavior>,
    inputs: Arc<std::sync::Mutex<Vec<loom_core::AgentInput>>>,
}

enum RaceBehavior {
    GatedComplete {
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
    GatedCancel {
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
    GatedError {
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
    PersistAndComplete(&'static str),
}

#[async_trait::async_trait]
impl loom_app_server::SessionBackend for RaceBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("race-model".to_string())
    }

    fn store(&self) -> Arc<dyn loom_session::SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn loom_app_server::SteerSink> {
        Box::new(ClosingSteerSink {
            queue: self.queue.clone(),
            closed: self.closed.clone(),
            reject_steer: self.reject_steer,
        })
    }

    async fn run_turn(
        &mut self,
        input: loom_core::AgentInput,
        _cancel: loom_core::CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, loom_core::LoomError> {
        self.inputs.lock().unwrap().push(input.clone());
        match self.behaviors.pop_front().expect("behavior") {
            RaceBehavior::GatedComplete { started, release } => {
                on_event(&AgentEvent::AgentStart);
                on_event(&AgentEvent::TurnStart { turn: 1 });
                started.notify_one();
                release.notified().await;
                on_event(&AgentEvent::MessageEnd {
                    message: assistant_with_usage("first", None),
                });
                on_event(&AgentEvent::TurnEnd { turn: 1 });
                on_event(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
            RaceBehavior::GatedCancel { started, release } => {
                on_event(&AgentEvent::AgentStart);
                on_event(&AgentEvent::TurnStart { turn: 1 });
                started.notify_one();
                release.notified().await;
                on_event(&AgentEvent::TurnEnd { turn: 1 });
                on_event(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Cancelled,
                });
                Ok(AgentEndReason::Cancelled)
            }
            RaceBehavior::GatedError { started, release } => {
                on_event(&AgentEvent::AgentStart);
                on_event(&AgentEvent::TurnStart { turn: 1 });
                started.notify_one();
                release.notified().await;
                Err(loom_core::LoomError::provider("boom"))
            }
            RaceBehavior::PersistAndComplete(reply) => {
                use loom_session::SessionStore;
                self.store
                    .append(
                        &self.session_id,
                        loom_session::EntryKind::Message {
                            message: input.to_user_message(),
                        },
                    )
                    .unwrap();
                let assistant = assistant_with_usage(reply, None);
                self.store
                    .append(
                        &self.session_id,
                        loom_session::EntryKind::Message {
                            message: assistant.clone(),
                        },
                    )
                    .unwrap();
                on_event(&AgentEvent::AgentStart);
                on_event(&AgentEvent::TurnStart { turn: 1 });
                on_event(&AgentEvent::MessageEnd { message: assistant });
                on_event(&AgentEvent::TurnEnd { turn: 1 });
                on_event(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
        }
    }

    async fn compact(
        &mut self,
        _cancel: loom_core::CancellationToken,
    ) -> Result<bool, loom_core::LoomError> {
        Ok(false)
    }
}

struct RaceServer {
    client: common::TestClient,
    _handle: tokio::task::JoinHandle<()>,
    inputs: Arc<std::sync::Mutex<Vec<loom_core::AgentInput>>>,
    store: Arc<loom_session::FileSessionStore>,
    _dir: tempfile::TempDir,
}

fn spawn_race_server(behaviors: Vec<RaceBehavior>, reject_steer: bool) -> RaceServer {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(loom_session::FileSessionStore::new(dir.path()));
    let inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let behaviors = Arc::new(std::sync::Mutex::new(Some(behaviors)));
    let store_for_factory = store.clone();
    let inputs_for_factory = inputs.clone();
    let factory: loom_app_server::BackendFactory = Arc::new(move |_req| {
        use loom_session::SessionStore;
        let session = store_for_factory.create()?;
        Ok(Box::new(RaceBackend {
            session_id: session.id,
            store: store_for_factory.clone(),
            queue: Arc::new(std::sync::Mutex::new(Vec::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reject_steer,
            behaviors: behaviors
                .lock()
                .unwrap()
                .take()
                .expect("factory called once")
                .into(),
            inputs: inputs_for_factory.clone(),
        }))
    });
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let mut config =
        loom_app_server::ServerConfig::new(Arc::new(common::MemoryBlobStore::default()));
    config.server_name = "loom-app-server-race-test".to_string();
    let handle = tokio::spawn(async move {
        let _ = loom_app_server::serve(server_read, server_write, config, factory).await;
    });
    let client = common::TestClient::new(client_io);
    RaceServer {
        client,
        _handle: handle,
        inputs,
        store,
        _dir: dir,
    }
}

#[tokio::test]
async fn undelivered_steer_at_end_of_turn_is_promoted_to_follow_up_on_completed() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let RaceServer {
        mut client,
        inputs,
        store,
        ..
    } = spawn_race_server(
        vec![
            RaceBehavior::GatedComplete {
                started: started.clone(),
                release: release.clone(),
            },
            RaceBehavior::PersistAndComplete("follow-up reply"),
        ],
        false,
    );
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

    let steer = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "race steer", "steer"),
        )
        .await;
    assert_eq!(steer["queued"], true);
    assert_eq!(steer["turn_id"], first["turn_id"]);

    release.notify_one();
    client.until_agent_end().await;
    tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("promoted follow-up turn must run");

    let seen_inputs = inputs.lock().unwrap().clone();
    assert_eq!(seen_inputs.len(), 2);
    assert!(format!("{:?}", seen_inputs[1]).contains("race steer"));

    use loom_session::SessionStore;
    let projected = store.load(&session_id).unwrap().project().unwrap();
    assert_eq!(
        projected
            .iter()
            .filter(|m| m.role == Role::User && format!("{m:?}").contains("race steer"))
            .count(),
        1,
        "promoted steer must be persisted once"
    );

    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = load["snapshot"]["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|m| m.to_string().contains("race steer"))
            .count(),
        1,
        "snapshot must not keep a phantom duplicate of promoted steer"
    );
}

#[tokio::test]
async fn steer_rejected_by_closing_sink_routes_directly_to_follow_up() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let RaceServer {
        mut client, inputs, ..
    } = spawn_race_server(
        vec![
            RaceBehavior::GatedComplete {
                started: started.clone(),
                release: release.clone(),
            },
            RaceBehavior::PersistAndComplete("second"),
        ],
        true,
    );
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let first = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    started.notified().await;

    let steer = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "closing steer", "steer"),
        )
        .await;
    assert_eq!(steer["queued"], true);
    assert_ne!(
        steer["turn_id"], first["turn_id"],
        "rejected steer must allocate a follow-up turn id"
    );

    release.notify_one();
    client.until_agent_end().await;
    tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("follow-up turn must run");
    let seen_inputs = inputs.lock().unwrap().clone();
    assert_eq!(seen_inputs.len(), 2);
    assert!(format!("{:?}", seen_inputs[1]).contains("closing steer"));
}

#[tokio::test]
async fn undelivered_steer_is_discarded_and_cleaned_on_cancelled_and_error() {
    for is_error in [false, true] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let behavior = if is_error {
            RaceBehavior::GatedError {
                started: started.clone(),
                release: release.clone(),
            }
        } else {
            RaceBehavior::GatedCancel {
                started: started.clone(),
                release: release.clone(),
            }
        };
        let RaceServer {
            mut client, inputs, ..
        } = spawn_race_server(vec![behavior], false);
        client.initialize().await;
        let session_id = create_session(&mut client).await;

        let _first = client
            .call(
                "session/prompt",
                prompt_params(&session_id, "first", "follow_up"),
            )
            .await;
        started.notified().await;

        let steer = client
            .call(
                "session/prompt",
                prompt_params(&session_id, "orphan steer", "steer"),
            )
            .await;
        assert_eq!(steer["queued"], true);

        release.notify_one();
        client.until_agent_end().await;

        // Wait briefly to ensure no follow-up turn starts.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            inputs.lock().unwrap().len(),
            1,
            "undelivered steer must not start a follow-up (is_error={is_error})"
        );
        let load = client
            .call("session/load", json!({"session_id": session_id}))
            .await;
        assert_eq!(load["snapshot"]["status"], "idle");
        let messages = load["snapshot"]["messages"].as_array().unwrap();
        assert!(
            messages
                .iter()
                .all(|m| !m.to_string().contains("orphan steer")),
            "pending_user_messages must drop discarded steer (is_error={is_error}): {messages:?}"
        );
    }
}
