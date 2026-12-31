use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::common::{MemoryBlobStore, TestClient, create_session, prompt_params};
use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, Message,
    PermissionBroker, StopReason, Usage,
};
use loom_protocol::SessionEventParams;
use loom_protocol::results::ModelSummary;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

/// Total events for one scripted prompt: 2 user message events + 5 agent
/// events.
const TOTAL_EVENTS: u64 = 7;

enum ControlBehavior {
    Script,
    WaitCancel,
}

struct ControlState {
    behaviors: Mutex<VecDeque<ControlBehavior>>,
    permission_modes: Mutex<Vec<String>>,
    models: Vec<ModelSummary>,
}

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct ControlBackend {
    session_id: String,
    store: Arc<FileSessionStore>,
    shared: Arc<ControlState>,
    model: Option<String>,
    _broker: Option<Arc<dyn PermissionBroker>>,
}

fn assistant_ok() -> Message {
    let mut message = Message::assistant_text("ok");
    message.stop_reason = Some(StopReason::EndTurn);
    message.usage = Some(Usage {
        input_tokens: 10,
        output_tokens: 5,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    message
}

#[async_trait]
impl SessionBackend for ControlBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self._broker = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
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
        let behavior = self
            .shared
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ControlBehavior::Script);
        match behavior {
            ControlBehavior::Script => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                let message = assistant_ok();
                self.store.append(
                    &self.session_id,
                    EntryKind::Message {
                        message: message.clone(),
                    },
                )?;
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::MessageEnd { message });
                    emit(AgentEvent::TurnEnd { turn: 0 });
                    emit(AgentEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    });
                }
                Ok(AgentEndReason::Completed)
            }
            ControlBehavior::WaitCancel => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                    emit(AgentEvent::MessageStart {
                        message: Message::assistant(vec![]),
                    });
                    emit(AgentEvent::MessageUpdate {
                        delta: loom_core::MessageDelta::TextDelta {
                            index: 0,
                            delta: "partial".to_string(),
                        },
                    });
                }
                cancel.cancelled().await;
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentEnd {
                        reason: AgentEndReason::Cancelled,
                    });
                }
                Ok(AgentEndReason::Cancelled)
            }
        }
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for ControlBackend {
    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.model = Some(model.to_string());
        Ok(())
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        self.shared
            .permission_modes
            .lock()
            .unwrap()
            .push(mode.to_string());
        Ok(())
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let session = self.store.load(&self.session_id)?;
        let target = match from_entry_id {
            Some(entry_id) => entry_id,
            None => session
                .leaf
                .ok_or_else(|| LoomError::new(ErrorKind::InvalidRequest, "nothing to fork"))?,
        };
        self.store.fork(&self.session_id, &target)?;
        Ok(())
    }

    fn models(&self) -> Vec<ModelSummary> {
        self.shared.models.clone()
    }
}

struct ControlEnv {
    _tmp: TempDir,
    sessions_root: PathBuf,
    journal_dir: PathBuf,
    shared: Arc<ControlState>,
    factory: BackendFactory,
    blobs: Arc<MemoryBlobStore>,
}

impl ControlEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let sessions_root = tmp.path().join("sessions");
        let journal_dir = tmp.path().join("journal");
        let shared = Arc::new(ControlState {
            behaviors: Mutex::new(VecDeque::new()),
            permission_modes: Mutex::new(Vec::new()),
            models: vec![
                ModelSummary {
                    id: "control-a".to_string(),
                    provider: "mock".to_string(),
                    api: None,
                    context_window: 1000,
                    max_output_tokens: 100,
                    capabilities: None,
                    pricing: None,
                    base_url_override: None,
                    context_window_overridden: None,
                },
                ModelSummary {
                    id: "control-b".to_string(),
                    provider: "mock".to_string(),
                    api: None,
                    context_window: 2000,
                    max_output_tokens: 200,
                    capabilities: None,
                    pricing: None,
                    base_url_override: None,
                    context_window_overridden: None,
                },
            ],
        });
        let factory_root = sessions_root.clone();
        let factory_shared = shared.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            let store = Arc::new(FileSessionStore::new(factory_root.clone()));
            let session_id = match &request.session_id {
                Some(id) => {
                    store.load(id)?;
                    id.clone()
                }
                None => store.create()?.id,
            };
            let model = request
                .model
                .clone()
                .or_else(|| Some("control-model".to_string()));
            Ok(Box::new(ControlBackend {
                session_id,
                store,
                shared: factory_shared.clone(),
                model,
                _broker: None,
            }))
        });
        Self {
            _tmp: tmp,
            sessions_root,
            journal_dir,
            shared,
            factory,
            blobs: Arc::new(MemoryBlobStore::default()),
        }
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        Arc::new(FileSessionStore::new(self.sessions_root.clone()))
    }

    fn config(&self) -> ServerConfig {
        ServerConfig::new(self.blobs.clone())
    }

    fn push_behavior(&self, behavior: ControlBehavior) {
        self.shared.behaviors.lock().unwrap().push_back(behavior);
    }

    fn spawn(&self, config: ServerConfig) -> (TestClient, JoinHandle<Result<(), LoomError>>) {
        let (server_io, client_io) = tokio::io::duplex(256 * 1024);
        let (reader, writer) = tokio::io::split(server_io);
        let factory = self.factory.clone();
        let handle = tokio::spawn(async move { serve(reader, writer, config, factory).await });
        (TestClient::new(client_io), handle)
    }
}

async fn run_prompt(client: &mut TestClient, session_id: &str, text: &str) {
    client
        .call(
            "session/prompt",
            prompt_params(session_id, text, "follow_up"),
        )
        .await;
    client.until_agent_end().await;
}

async fn stop_server(client: TestClient, handle: JoinHandle<Result<(), LoomError>>) {
    drop(client);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
}

#[tokio::test]
async fn model_permission_and_fork_control_methods() {
    let env = ControlEnv::new();
    let (mut client, _handle) = env.spawn(env.config());
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call(
            "session/set_model",
            json!({"session_id": session_id, "model": "control-b"}),
        )
        .await;
    assert_eq!(result["session_id"], session_id);
    assert_eq!(result["model"], "control-b");
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["info"]["model"], "control-b");
    let empty = client
        .call_err(
            "session/set_model",
            json!({"session_id": session_id, "model": " "}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    let unknown = client
        .call_err(
            "session/set_model",
            json!({"session_id": "missing", "model": "control-b"}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);

    let result = client
        .call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "accept-edits"}),
        )
        .await;
    assert_eq!(result["session_id"], session_id);
    assert_eq!(result["mode"], "accept-edits");
    assert_eq!(
        env.shared.permission_modes.lock().unwrap().clone(),
        vec!["accept-edits".to_string()]
    );
    let invalid = client
        .call_err(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "bogus"}),
        )
        .await;
    assert_eq!(invalid["code"], -32602);
    let unknown = client
        .call_err(
            "session/set_permission_mode",
            json!({"session_id": "missing", "mode": "default"}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);

    run_prompt(&mut client, &session_id, "hello").await;
    let session = env.store().load(&session_id).unwrap();
    assert_eq!(session.entries.len(), 2);
    let user_entry = session.entries[0].id.clone();
    let fork = client
        .call(
            "session/fork",
            json!({"session_id": session_id, "from_entry_id": user_entry}),
        )
        .await;
    assert_eq!(fork["session_id"], session_id);
    assert_eq!(fork["leaf"], user_entry);
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["messages"].as_array().unwrap().len(), 1);

    let leaf = env.store().load(&session_id).unwrap().leaf.unwrap();
    let fork_current = client
        .call("session/fork", json!({"session_id": session_id}))
        .await;
    assert_eq!(fork_current["leaf"], leaf);
    let unknown = client
        .call_err("session/fork", json!({"session_id": "missing"}))
        .await;
    assert_eq!(unknown["code"], -32002);
}

#[tokio::test]
async fn default_command_and_extension_hooks_return_empty_state() {
    let env = ControlEnv::new();
    let (mut client, _handle) = env.spawn(env.config());
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let commands = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(commands["commands"], json!([]));
    let extensions = client
        .call("extension/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(extensions["generation"], 0);
    assert_eq!(extensions["extensions"], json!([]));

    let unsupported = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "missing"}),
        )
        .await;
    assert_eq!(
        unsupported["code"],
        loom_protocol::error_codes::INVALID_PARAMS
    );
    assert_eq!(unsupported["message"], "backend does not support commands");
    assert_eq!(
        unsupported["data"]["details"]["reason"],
        loom_app_server::REASON_UNSUPPORTED_FACET
    );
    assert_eq!(unsupported["data"]["details"]["facet"], "command");
}

#[tokio::test]
async fn control_methods_refuse_while_turn_is_active() {
    let env = ControlEnv::new();
    let (mut client, _handle) = env.spawn(env.config());
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    env.push_behavior(ControlBehavior::WaitCancel);
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "wait", "follow_up"),
        )
        .await;
    let _ = client.next_event().await;

    for (method, params) in [
        (
            "session/set_model",
            json!({"session_id": session_id, "model": "control-b"}),
        ),
        ("session/fork", json!({"session_id": session_id})),
        (
            "session/set_name",
            json!({"session_id": session_id, "name": "mid-turn"}),
        ),
        ("extension/reload", json!({"session_id": session_id})),
    ] {
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.call_err(method, params),
        )
        .await
        .unwrap_or_else(|_| panic!("{method} blocked instead of refusing while turn is active"));
        assert_eq!(error["code"], -32003, "{method}");
    }

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    client.until_agent_end().await;
    let result = client
        .call(
            "session/set_model",
            json!({"session_id": session_id, "model": "control-a"}),
        )
        .await;
    assert_eq!(result["model"], "control-a");
    let renamed = client
        .call(
            "session/set_name",
            json!({"session_id": session_id, "name": "after turn"}),
        )
        .await;
    assert_eq!(renamed["name"], "after turn");
}

#[tokio::test]
async fn session_list_set_name_and_delete_with_file_store() {
    let env = ControlEnv::new();
    let config = env.config().with_store(env.store());
    let (mut client, _handle) = env.spawn(config);
    client.initialize().await;

    let first = create_session(&mut client).await;
    let second = create_session(&mut client).await;

    let empty = client
        .call_err(
            "session/set_name",
            json!({"session_id": first, "name": "  "}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    let unknown = client
        .call_err(
            "session/set_name",
            json!({"session_id": "missing", "name": "x"}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);

    let named = client
        .call(
            "session/set_name",
            json!({"session_id": first, "name": "first name"}),
        )
        .await;
    assert_eq!(named["session_id"], first);
    assert_eq!(named["name"], "first name");
    run_prompt(&mut client, &first, "hello").await;

    let listed = client.call("session/list", json!({})).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let first_entry = sessions
        .iter()
        .find(|entry| entry["session_id"] == first)
        .unwrap();
    assert_eq!(first_entry["name"], "first name");
    assert_eq!(first_entry["entry_count"], 3);
    assert_eq!(first_entry["message_count"], 2);
    assert!(first_entry.get("leaf").and_then(Value::as_str).is_some());
    let second_entry = sessions
        .iter()
        .find(|entry| entry["session_id"] == second)
        .unwrap();
    assert!(second_entry.get("name").is_none());
    assert_eq!(second_entry["entry_count"], 0);
    assert_eq!(second_entry["message_count"], 0);
    assert!(second_entry.get("leaf").is_none());

    client
        .call(
            "session/set_name",
            json!({"session_id": first, "name": "renamed"}),
        )
        .await;
    let listed = client.call("session/list", json!({})).await;
    let renamed = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == first)
        .unwrap();
    assert_eq!(renamed["name"], "renamed");

    let deleted = client
        .call("session/delete", json!({"session_id": first}))
        .await;
    assert_eq!(deleted["session_id"], first);
    assert_eq!(deleted["deleted"], true);
    let listed = client.call("session/list", json!({})).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    let load = client
        .call_err("session/load", json!({"session_id": first}))
        .await;
    assert_eq!(load["code"], -32002);
    let again = client
        .call_err("session/delete", json!({"session_id": first}))
        .await;
    assert_eq!(again["code"], -32002);
    let unknown = client
        .call_err("session/delete", json!({"session_id": "missing"}))
        .await;
    assert_eq!(unknown["code"], -32002);
}

#[tokio::test]
async fn list_requires_store_or_registered_runtime() {
    let env = ControlEnv::new();
    let (mut client, _handle) = env.spawn(env.config());
    client.initialize().await;
    let error = client.call_err("session/list", json!({})).await;
    assert_eq!(error["code"], -32003);
    let error = client
        .call_err("session/set_name", json!({"session_id": "s", "name": "n"}))
        .await;
    assert_eq!(error["code"], -32003);
    let error = client
        .call_err("session/delete", json!({"session_id": "s"}))
        .await;
    assert_eq!(error["code"], -32003);

    let session_id = create_session(&mut client).await;
    let listed = client.call("session/list", json!({})).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], session_id);
    let named = client
        .call(
            "session/set_name",
            json!({"session_id": session_id, "name": "via runtime"}),
        )
        .await;
    assert_eq!(named["name"], "via runtime");
}

#[tokio::test]
async fn model_list_closure_and_backend_sources() {
    let env = ControlEnv::new();
    let (mut client, _handle) = env.spawn(env.config());
    client.initialize().await;
    let empty = client.call("model/list", json!({})).await;
    assert_eq!(empty["models"], json!([]));

    let session_id = create_session(&mut client).await;
    let from_backend = client.call("model/list", json!({})).await;
    let models = from_backend["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["id"], "control-a");
    assert_eq!(models[0]["provider"], "mock");
    assert_eq!(models[0]["context_window"], 1000);
    assert_eq!(models[0]["max_output_tokens"], 100);
    let scoped = client
        .call("model/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(scoped["models"][0]["id"], "control-a");
    let unknown = client
        .call_err("model/list", json!({"session_id": "missing"}))
        .await;
    assert_eq!(unknown["code"], -32002);

    let catalog: Arc<dyn Fn() -> Vec<ModelSummary> + Send + Sync> = Arc::new(|| {
        vec![ModelSummary {
            id: "closure-model".to_string(),
            provider: "closure".to_string(),
            api: None,
            context_window: 4096,
            max_output_tokens: 512,
            capabilities: None,
            pricing: None,
            base_url_override: None,
            context_window_overridden: None,
        }]
    });
    let config = env.config().with_models(catalog);
    let (mut with_catalog, _handle2) = env.spawn(config);
    with_catalog.initialize().await;
    let listed = with_catalog.call("model/list", json!({})).await;
    let models = listed["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "closure-model");
    let scoped = with_catalog
        .call("model/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(scoped["models"][0]["id"], "control-a");
}

#[tokio::test]
async fn durable_journal_replays_and_continues_seq_across_restart() {
    let env = ControlEnv::new();
    let journal_dir = env.journal_dir.clone();
    let config = env.config().with_journal_dir(journal_dir.clone());

    let (mut client, handle) = env.spawn(config.clone());
    let initialized = client.initialize().await;
    assert_eq!(initialized["capabilities"]["durable_journal"], true);
    let session_id = create_session(&mut client).await;
    run_prompt(&mut client, &session_id, "hello").await;
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = load["snapshot"]["log_epoch"].as_u64().unwrap();
    assert_eq!(load["snapshot"]["seq"], TOTAL_EVENTS);
    let journal_path = journal_dir.join(format!("{session_id}.jsonl"));
    let epoch_path = journal_dir.join(format!("{session_id}.epoch"));
    assert!(journal_path.exists());
    assert!(epoch_path.exists());
    stop_server(client, handle).await;

    let (mut second, handle) = env.spawn(config.clone());
    second.initialize().await;
    // Reopening a durable journal rotates log_epoch so stale pre-restart cursors
    // receive an authoritative snapshot instead of replaying across a crash boundary.
    let stale = second
        .call(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 2, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(stale["replayed"], false);
    let epoch2 = stale["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(epoch2 > epoch);
    assert_eq!(stale["snapshot"]["seq"], TOTAL_EVENTS);

    let response = second
        .call(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 2, "log_epoch": epoch2}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert_eq!(response["snapshot"]["log_epoch"], epoch2);
    assert_eq!(response["snapshot"]["seq"], TOTAL_EVENTS);
    let mut seqs = Vec::new();
    for _ in 0..(TOTAL_EVENTS - 2) {
        seqs.push(second.next_event().await.seq);
    }
    assert_eq!(seqs, vec![3, 4, 5, 6, 7]);

    let response = second
        .call(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch2}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    let mut all = Vec::new();
    for _ in 0..TOTAL_EVENTS {
        all.push(second.next_event().await.seq);
    }
    assert_eq!(all, (1..=TOTAL_EVENTS).collect::<Vec<_>>());

    second
        .call(
            "session/prompt",
            prompt_params(&session_id, "again", "follow_up"),
        )
        .await;
    let events = second.until_agent_end().await;
    assert_eq!(events.first().unwrap().seq, TOTAL_EVENTS + 1);
    assert_eq!(events.last().unwrap().seq, TOTAL_EVENTS * 2);
    assert!(events.iter().all(|event| event.session_id == session_id));
    stop_server(second, handle).await;

    let (mut third, handle) = env.spawn(config);
    third.initialize().await;
    let stale_third = third
        .call(
            "session/resume",
            json!({
                "session_id": session_id,
                "after_seq": TOTAL_EVENTS,
                "log_epoch": epoch2
            }),
        )
        .await;
    assert_eq!(stale_third["replayed"], false);
    let epoch3 = stale_third["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(epoch3 > epoch2);
    let response = third
        .call(
            "session/resume",
            json!({
                "session_id": session_id,
                "after_seq": TOTAL_EVENTS,
                "log_epoch": epoch3
            }),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert_eq!(response["snapshot"]["seq"], TOTAL_EVENTS * 2);
    let mut seqs = Vec::new();
    for _ in 0..TOTAL_EVENTS {
        seqs.push(third.next_event().await.seq);
    }
    assert_eq!(
        seqs,
        (TOTAL_EVENTS + 1..=TOTAL_EVENTS * 2).collect::<Vec<_>>()
    );

    let deleted = third
        .call("session/delete", json!({"session_id": session_id}))
        .await;
    assert_eq!(deleted["deleted"], true);
    assert!(!journal_path.exists());
    assert!(!epoch_path.exists());
    stop_server(third, handle).await;
}

#[tokio::test]
async fn durable_journal_is_bounded_and_tolerates_truncated_tail() {
    let env = ControlEnv::new();
    let journal_dir = env.journal_dir.clone();
    let mut config = env.config().with_journal_dir(journal_dir.clone());
    config.max_journal_events = 2;

    let (mut client, handle) = env.spawn(config.clone());
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    run_prompt(&mut client, &session_id, "hello").await;
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = load["snapshot"]["log_epoch"].as_u64().unwrap();
    assert_eq!(load["snapshot"]["seq"], TOTAL_EVENTS);
    stop_server(client, handle).await;
    let journal_path = journal_dir.join(format!("{session_id}.jsonl"));
    let contents = std::fs::read_to_string(&journal_path).unwrap();
    assert!(contents.ends_with('\n'));
    let lines: Vec<&str> = contents.lines().collect();
    // With 2x compaction hysteresis, the file may retain up to 2 * max_journal_events
    // lines before compacting back down to max_journal_events.
    assert!(
        (2..=4).contains(&lines.len()),
        "expected bounded journal line count in 2..=4, got {}",
        lines.len()
    );
    let persisted: Vec<SessionEventParams> = lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        persisted
            .iter()
            .rev()
            .take(2)
            .rev()
            .map(|params| params.seq)
            .collect::<Vec<_>>(),
        vec![TOTAL_EVENTS - 1, TOTAL_EVENTS]
    );

    // Simulate a crash mid-write by appending a truncated line.
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal_path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"{\"session_id\":\"trunc\"").unwrap();
    }

    let (mut second, second_handle) = env.spawn(config);
    second.initialize().await;
    let stale = second
        .call(
            "session/resume",
            json!({
                "session_id": session_id,
                "after_seq": TOTAL_EVENTS - 2,
                "log_epoch": epoch
            }),
        )
        .await;
    assert_eq!(stale["replayed"], false);
    let epoch2 = stale["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(epoch2 > epoch);
    let response = second
        .call(
            "session/resume",
            json!({
                "session_id": session_id,
                "after_seq": TOTAL_EVENTS - 2,
                "log_epoch": epoch2
            }),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert_eq!(response["snapshot"]["seq"], TOTAL_EVENTS);
    let mut seqs = Vec::new();
    for _ in 0..2 {
        seqs.push(second.next_event().await.seq);
    }
    assert_eq!(seqs, vec![TOTAL_EVENTS - 1, TOTAL_EVENTS]);
    let rewritten = std::fs::read_to_string(&journal_path).unwrap();
    assert_eq!(rewritten.lines().count(), 2);

    second
        .call(
            "session/prompt",
            prompt_params(&session_id, "next", "follow_up"),
        )
        .await;
    let events = second.until_agent_end().await;
    assert_eq!(events.first().unwrap().seq, TOTAL_EVENTS + 1);
    assert_eq!(events.last().unwrap().seq, TOTAL_EVENTS * 2);
    stop_server(second, second_handle).await;
    let bounded = std::fs::read_to_string(&journal_path).unwrap();
    let lines: Vec<&str> = bounded.lines().collect();
    assert!(
        (2..=4).contains(&lines.len()),
        "expected bounded journal line count in 2..=4, got {}",
        lines.len()
    );
    let persisted: Vec<SessionEventParams> = lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(persisted.last().unwrap().seq, TOTAL_EVENTS * 2);
}

#[tokio::test]
async fn session_list_populates_preview_status_and_resumable() {
    let env = ControlEnv::new();
    let long_prompt = format!("first line\n  second line   {}", "word ".repeat(30));
    let store = env.store();
    let session = store.create().unwrap();
    store
        .append(
            &session.id,
            loom_session::EntryKind::Message {
                message: Message::user(long_prompt),
            },
        )
        .unwrap();
    store
        .append(
            &session.id,
            loom_session::EntryKind::InvocationStarted {
                execution: loom_core::ExecutionRef::new(&session.id, "agent", "inv-1"),
                parent_invocation_id: None,
                root_invocation_id: "inv-1".to_string(),
                trigger: loom_core::ExecutionTrigger::Custom("prompt".to_string()),
                client_request_id: None,
            },
        )
        .unwrap();
    let (mut client, handle) = env.spawn(env.config().with_store(store));
    client.initialize().await;
    let listed = client.call("session/list", json!({})).await;
    let entry = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == session.id)
        .expect("created session present");
    let preview = entry["last_user_message"].as_str().expect("preview");
    assert!(preview.starts_with("first line second line "));
    assert!(!preview.contains('\n'));
    assert!(
        preview.chars().count() <= 120,
        "preview len: {}",
        preview.chars().count()
    );
    assert!(preview.ends_with("..."));
    assert_eq!(entry["status"], "idle");
    assert_eq!(entry["resumable"], true);
    stop_server(client, handle).await;
}
