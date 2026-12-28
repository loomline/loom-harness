//! Regression tests for parent-hosted subsession `session/prompt` and
//! `session/cancel` routing without `loom-coding-agent`.

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::TestClient;
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SessionOwnershipRegistry,
    SteerSink, SubsessionControl, serve,
};
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind, LoomError,
    PermissionBroker,
};
use loom_protocol::methods;
use loom_protocol::params::StreamingBehavior;
use loom_protocol::results::{CancelStatus, SessionPromptResult};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::json;

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct RecordingControl {
    owned: Arc<Mutex<HashSet<String>>>,
    running: Arc<Mutex<HashSet<String>>>,
    killed: Arc<Mutex<HashSet<String>>>,
    prompts: Arc<Mutex<Vec<(String, String, StreamingBehavior)>>>,
    cancels: Arc<Mutex<Vec<String>>>,
}

impl RecordingControl {
    fn new(owned: impl IntoIterator<Item = &'static str>) -> Self {
        Self {
            owned: Arc::new(Mutex::new(owned.into_iter().map(str::to_string).collect())),
            running: Arc::new(Mutex::new(HashSet::new())),
            killed: Arc::new(Mutex::new(HashSet::new())),
            prompts: Arc::new(Mutex::new(Vec::new())),
            cancels: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl SubsessionControl for RecordingControl {
    fn owns_subsession(&self, child_session_id: &str) -> bool {
        self.owned.lock().unwrap().contains(child_session_id)
    }

    fn is_subsession_running(&self, child_session_id: &str) -> bool {
        self.running.lock().unwrap().contains(child_session_id)
    }

    async fn prompt_subsession(
        &self,
        child_session_id: &str,
        input: AgentInput,
        behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, LoomError> {
        if !self.owns_subsession(child_session_id) {
            return Err(LoomError::new(ErrorKind::NotFound, "not owned"));
        }
        if self.killed.lock().unwrap().contains(child_session_id) {
            return Err(LoomError::new(ErrorKind::InvalidRequest, "killed")
                .with_details(json!({ "reason": "session_killed" })));
        }
        let text = input
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let is_running = self.is_subsession_running(child_session_id);
        self.prompts
            .lock()
            .unwrap()
            .push((child_session_id.to_string(), text, behavior));
        Ok(SessionPromptResult {
            turn_id: Some("hosted-turn".to_string()),
            queued: is_running,
        })
    }

    async fn cancel_subsession(&self, child_session_id: &str) -> Result<CancelStatus, LoomError> {
        if !self.owns_subsession(child_session_id) {
            return Err(LoomError::new(ErrorKind::NotFound, "not owned"));
        }
        self.cancels
            .lock()
            .unwrap()
            .push(child_session_id.to_string());
        if self.running.lock().unwrap().remove(child_session_id) {
            Ok(CancelStatus::Cancelling)
        } else {
            Ok(CancelStatus::NoActiveTurn)
        }
    }
}

struct ReplacementControl;

#[async_trait]
impl SubsessionControl for ReplacementControl {
    fn owns_subsession(&self, child_session_id: &str) -> bool {
        child_session_id == "child-custom"
    }

    async fn prompt_subsession(
        &self,
        _child_session_id: &str,
        _input: AgentInput,
        _behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, LoomError> {
        Ok(SessionPromptResult {
            turn_id: Some("replaced-turn".to_string()),
            queued: false,
        })
    }

    async fn cancel_subsession(&self, _child_session_id: &str) -> Result<CancelStatus, LoomError> {
        Ok(CancelStatus::NoActiveTurn)
    }
}

struct DummyBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    control: Option<Arc<dyn SubsessionControl>>,
    turn_runs: Arc<Mutex<usize>>,
}

#[async_trait]
impl SessionBackend for DummyBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }
    fn subsession_control(&self) -> Option<Arc<dyn SubsessionControl>> {
        self.control.clone()
    }
    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        *self.turn_runs.lock().unwrap() += 1;
        Ok(AgentEndReason::Completed)
    }
    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[tokio::test]
async fn prompt_and_cancel_with_parent_session_id_fail_closed_when_control_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let factory_calls = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let calls_ref = factory_calls.clone();
    let store_ref = store.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        calls_ref.lock().unwrap().push(request.session_id.clone());
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: None,
            turn_runs: Arc::new(Mutex::new(0)),
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store)
        .with_ownership(ownership.clone());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let prompt_err = client
        .call_err(
            methods::SESSION_PROMPT,
            json!({
                "session_id": "child-1",
                "parent_session_id": parent_id,
                "content": [{"type": "text", "text": "hello"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(prompt_err["code"], -32002);

    let cancel_err = client
        .call_err(
            methods::SESSION_CANCEL,
            json!({
                "session_id": "child-1",
                "parent_session_id": parent_id
            }),
        )
        .await;
    assert_eq!(cancel_err["code"], -32002);
    assert!(ownership.get("child-1").await.is_none());
}

#[tokio::test]
async fn subsession_control_supports_enable_replace_wrong_parent_and_killed_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let child_id = store.create().unwrap().id;
    let control = Arc::new(RecordingControl::new([]));
    control.owned.lock().unwrap().insert(child_id.clone());
    control.running.lock().unwrap().insert(child_id.clone());
    let factory_calls = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let child_turns = Arc::new(Mutex::new(0usize));

    let calls_ref = factory_calls.clone();
    let store_ref = store.clone();
    let control_ref = control.clone();
    let child_id_ref = child_id.clone();
    let child_turns_ref = child_turns.clone();
    let parent_index = Arc::new(Mutex::new(0usize));
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        calls_ref.lock().unwrap().push(request.session_id.clone());
        let id = request
            .session_id
            .clone()
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        let backend_control: Option<Arc<dyn SubsessionControl>> = if request.session_id.is_none() {
            let mut idx = parent_index.lock().unwrap();
            let current = *idx;
            *idx += 1;
            match current {
                0 => Some(control_ref.clone()),
                1 => Some(Arc::new(ReplacementControl)),
                _ => None,
            }
        } else {
            None
        };
        let turn_runs = if id == child_id_ref {
            child_turns_ref.clone()
        } else {
            Arc::new(Mutex::new(0))
        };
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: backend_control,
            turn_runs,
        }))
    });

    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store)
        .with_ownership(ownership.clone());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let replaced_parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Self-parent is rejected with invalid params.
    let self_err = client
        .call_err(
            methods::SESSION_CANCEL,
            json!({
                "session_id": parent_id,
                "parent_session_id": parent_id
            }),
        )
        .await;
    assert_eq!(self_err["code"], -32602);

    // Explicit parent routes without materializing child in owners or calling factory.
    let prompt_res = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "content": [{"type": "text", "text": "hello child"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(prompt_res["turn_id"], "hosted-turn");
    assert_eq!(prompt_res["queued"], true);
    assert!(ownership.get(&child_id).await.is_none());
    assert!(
        !factory_calls
            .lock()
            .unwrap()
            .contains(&Some(child_id.clone()))
    );

    // Wrong parent fails closed even when child is owned by another live parent.
    let wrong_parent_err = client
        .call_err(
            methods::SESSION_CANCEL,
            json!({
                "session_id": child_id,
                "parent_session_id": replaced_parent_id
            }),
        )
        .await;
    assert_eq!(wrong_parent_err["code"], -32002);

    // Replaceable secondary-host control returns its own custom result.
    let replaced_prompt = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": "child-custom",
                "parent_session_id": replaced_parent_id,
                "content": [{"type": "text", "text": "custom"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(replaced_prompt["turn_id"], "replaced-turn");
    assert_eq!(replaced_prompt["queued"], false);

    // Omitted parent_session_id resolves live owning parent while child is unopened.
    let cancel_res = client
        .call(methods::SESSION_CANCEL, json!({"session_id": child_id}))
        .await;
    assert_eq!(cancel_res["status"], "cancelling");
    assert!(!control.is_subsession_running(&child_id));

    // When child IS open with an idle wrapper while parent-hosted run is active,
    // prompt without parent_session_id routes to SubsessionControl instead of
    // starting a wrapper turn.
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    assert!(ownership.get(&child_id).await.is_some());
    control.running.lock().unwrap().insert(child_id.clone());
    let prompt_while_open = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "content": [{"type": "text", "text": "via-open-wrapper"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(prompt_while_open["turn_id"], "hosted-turn");
    assert_eq!(*child_turns.lock().unwrap(), 0);

    // Wrong parent fails closed even when child IS registered in owners.
    let wrong_open_err = client
        .call_err(
            methods::SESSION_CANCEL,
            json!({
                "session_id": child_id,
                "parent_session_id": replaced_parent_id
            }),
        )
        .await;
    assert_eq!(wrong_open_err["code"], -32002);

    // Killed child error maps to -32003 INVALID_STATE with reason = "session_killed".
    control.killed.lock().unwrap().insert(child_id.clone());
    let killed_err = client
        .call_err(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "content": [{"type": "text", "text": "after kill"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(killed_err["code"], -32003);
    assert_eq!(killed_err["data"]["details"]["reason"], "session_killed");
}

#[tokio::test]
async fn subsession_idempotency_isolates_parent_keys_and_prevents_parent_eviction() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let child_id = store.create().unwrap().id;
    let control = Arc::new(RecordingControl::new([]));
    control.owned.lock().unwrap().insert(child_id.clone());
    control.running.lock().unwrap().insert(child_id.clone());
    let parent_turns = Arc::new(Mutex::new(0usize));

    let store_ref = store.clone();
    let control_ref = control.clone();
    let parent_turns_ref = parent_turns.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: Some(control_ref.clone()),
            turn_runs: parent_turns_ref.clone(),
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store)
        .with_ownership(ownership);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Parent uses a key that collides with the old `subsession:{child}:{key}` format.
    let colliding_key = format!("subsession:{child_id}:req-1");
    let parent_first = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": parent_id,
                "client_request_id": colliding_key,
                "content": [{"type": "text", "text": "parent"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let _ = client.until_agent_end().await;
    let parent_turn_id = parent_first["turn_id"].as_str().unwrap().to_string();
    assert_ne!(parent_turn_id, "hosted-turn");

    // Subsession call with matching raw suffix must NOT return the parent's cached result.
    let sub_first = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "client_request_id": "req-1",
                "content": [{"type": "text", "text": "child-1"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(sub_first["turn_id"], "hosted-turn");
    assert_eq!(control.prompts.lock().unwrap().len(), 1);

    // Flood subsession cache past DEFAULT_IDEMPOTENCY_CACHE_CAPACITY (256); parent entry must survive.
    for i in 0..300 {
        let _ = client
            .call(
                methods::SESSION_PROMPT,
                json!({
                    "session_id": child_id,
                    "parent_session_id": parent_id,
                    "client_request_id": format!("flood-{i}"),
                    "content": [{"type": "text", "text": "flood"}],
                    "streaming_behavior": "steer"
                }),
            )
            .await;
    }

    let parent_retry = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": parent_id,
                "client_request_id": colliding_key,
                "content": [{"type": "text", "text": "parent-retry"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(
        parent_retry["turn_id"], parent_turn_id,
        "subsession traffic must not evict parent idempotency entries"
    );
    assert_eq!(*parent_turns.lock().unwrap(), 1);
}

#[tokio::test]
async fn subsession_concurrent_duplicate_client_request_id_delivers_once() {
    struct GatedControl {
        child_id: String,
        deliveries: Arc<Mutex<usize>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SubsessionControl for GatedControl {
        fn owns_subsession(&self, child_session_id: &str) -> bool {
            child_session_id == self.child_id
        }
        fn is_subsession_running(&self, child_session_id: &str) -> bool {
            child_session_id == self.child_id
        }
        async fn prompt_subsession(
            &self,
            _child_session_id: &str,
            _input: AgentInput,
            _behavior: StreamingBehavior,
        ) -> Result<SessionPromptResult, LoomError> {
            *self.deliveries.lock().unwrap() += 1;
            self.entered.notify_one();
            self.release.notified().await;
            Ok(SessionPromptResult {
                turn_id: Some("single-delivery".to_string()),
                queued: true,
            })
        }
        async fn cancel_subsession(
            &self,
            _child_session_id: &str,
        ) -> Result<CancelStatus, LoomError> {
            Ok(CancelStatus::NoActiveTurn)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let child_id = store.create().unwrap().id;
    let deliveries = Arc::new(Mutex::new(0usize));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let control = Arc::new(GatedControl {
        child_id: child_id.clone(),
        deliveries: deliveries.clone(),
        entered: entered.clone(),
        release: release.clone(),
    });

    let store_ref = store.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: Some(control.clone()),
            turn_runs: Arc::new(Mutex::new(0)),
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let params = json!({
        "session_id": child_id,
        "parent_session_id": parent_id,
        "client_request_id": "dup-key",
        "content": [{"type": "text", "text": "hello once"}],
        "streaming_behavior": "steer"
    });
    let req1 =
        json!({"jsonrpc": "2.0", "id": 100, "method": methods::SESSION_PROMPT, "params": params});
    let req2 =
        json!({"jsonrpc": "2.0", "id": 101, "method": methods::SESSION_PROMPT, "params": params});
    client.send_line(&req1.to_string()).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("first prompt entered control");
    client.send_line(&req2.to_string()).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    release.notify_waiters();

    let mut responses = std::collections::HashMap::new();
    for _ in 0..2 {
        let msg = client.read_raw().await;
        responses.insert(msg["id"].as_u64().unwrap(), msg["result"].clone());
    }
    assert_eq!(responses[&100]["turn_id"], "single-delivery");
    assert_eq!(responses[&101]["turn_id"], "single-delivery");
    assert_eq!(
        *deliveries.lock().unwrap(),
        1,
        "concurrent duplicate client_request_id must deliver only once"
    );
}

#[tokio::test]
async fn auto_routed_subsession_prompt_reuses_idempotency_after_child_stops_running() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let child_id = store.create().unwrap().id;
    let control = Arc::new(RecordingControl::new([]));
    control.owned.lock().unwrap().insert(child_id.clone());
    control.running.lock().unwrap().insert(child_id.clone());
    let child_turns = Arc::new(Mutex::new(0usize));

    let store_ref = store.clone();
    let control_ref = control.clone();
    let child_id_ref = child_id.clone();
    let child_turns_ref = child_turns.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .clone()
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        let backend_control = if request.session_id.is_none() {
            Some(control_ref.clone() as Arc<dyn SubsessionControl>)
        } else {
            None
        };
        let turn_runs = if id == child_id_ref {
            child_turns_ref.clone()
        } else {
            Arc::new(Mutex::new(0))
        };
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: backend_control,
            turn_runs,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store)
        .with_ownership(ownership.clone());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let _parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    assert!(ownership.get(&child_id).await.is_some());

    let params = json!({
        "session_id": child_id,
        "client_request_id": "k1",
        "content": [{"type": "text", "text": "deliver once"}],
        "streaming_behavior": "steer"
    });
    let first = client.call(methods::SESSION_PROMPT, params.clone()).await;
    assert_eq!(first["turn_id"], "hosted-turn");
    assert_eq!(control.prompts.lock().unwrap().len(), 1);
    assert_eq!(*child_turns.lock().unwrap(), 0);

    control.running.lock().unwrap().remove(&child_id);
    let retry = client.call(methods::SESSION_PROMPT, params).await;
    assert_eq!(
        retry, first,
        "retry after child stops running must return cached response"
    );
    assert_eq!(control.prompts.lock().unwrap().len(), 1);
    assert_eq!(
        *child_turns.lock().unwrap(),
        0,
        "retry must not start a duplicate standalone turn"
    );
}

#[tokio::test]
async fn explicit_parent_prompt_idempotency_blocks_duplicate_standalone_turn() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let child_id = store.create().unwrap().id;
    let control = Arc::new(RecordingControl::new([]));
    control.owned.lock().unwrap().insert(child_id.clone());
    control.running.lock().unwrap().insert(child_id.clone());
    let child_turns = Arc::new(Mutex::new(0usize));

    let store_ref = store.clone();
    let control_ref = control.clone();
    let child_id_ref = child_id.clone();
    let child_turns_ref = child_turns.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .clone()
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        let backend_control = if request.session_id.is_none() {
            Some(control_ref.clone() as Arc<dyn SubsessionControl>)
        } else {
            None
        };
        let turn_runs = if id == child_id_ref {
            child_turns_ref.clone()
        } else {
            Arc::new(Mutex::new(0))
        };
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: backend_control,
            turn_runs,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store)
        .with_ownership(ownership.clone());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;

    let first = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "client_request_id": "k-explicit",
                "content": [{"type": "text", "text": "deliver once"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(first["turn_id"], "hosted-turn");

    control.running.lock().unwrap().remove(&child_id);
    let retry = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "client_request_id": "k-explicit",
                "content": [{"type": "text", "text": "deliver once"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(
        retry, first,
        "auto-routed retry must reuse explicit-parent cache"
    );
    assert_eq!(control.prompts.lock().unwrap().len(), 1);
    assert_eq!(
        *child_turns.lock().unwrap(),
        0,
        "retry must not start a duplicate standalone turn"
    );
}

#[tokio::test]
async fn concurrent_auto_routed_waiter_reuses_cached_idempotency_after_child_stops_running() {
    struct FlippingControl {
        child_id: String,
        running: Arc<std::sync::atomic::AtomicBool>,
        deliveries: Arc<Mutex<usize>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SubsessionControl for FlippingControl {
        fn owns_subsession(&self, child_session_id: &str) -> bool {
            child_session_id == self.child_id
        }
        fn is_subsession_running(&self, child_session_id: &str) -> bool {
            child_session_id == self.child_id
                && self.running.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn prompt_subsession(
            &self,
            _child_session_id: &str,
            _input: AgentInput,
            _behavior: StreamingBehavior,
        ) -> Result<SessionPromptResult, LoomError> {
            *self.deliveries.lock().unwrap() += 1;
            self.entered.notify_one();
            self.release.notified().await;
            self.running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(SessionPromptResult {
                turn_id: Some("hosted-once".to_string()),
                queued: true,
            })
        }
        async fn cancel_subsession(
            &self,
            _child_session_id: &str,
        ) -> Result<CancelStatus, LoomError> {
            Ok(CancelStatus::NoActiveTurn)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let child_id = store.create().unwrap().id;
    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let deliveries = Arc::new(Mutex::new(0usize));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let child_turns = Arc::new(Mutex::new(0usize));
    let control = Arc::new(FlippingControl {
        child_id: child_id.clone(),
        running,
        deliveries: deliveries.clone(),
        entered: entered.clone(),
        release: release.clone(),
    });

    let store_ref = store.clone();
    let child_id_ref = child_id.clone();
    let child_turns_ref = child_turns.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .clone()
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        let backend_control = if request.session_id.is_none() {
            Some(control.clone() as Arc<dyn SubsessionControl>)
        } else {
            None
        };
        let turn_runs = if id == child_id_ref {
            child_turns_ref.clone()
        } else {
            Arc::new(Mutex::new(0))
        };
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: backend_control,
            turn_runs,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let _parent_id = client.call(methods::SESSION_CREATE, json!({})).await;
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;

    let params = json!({
        "session_id": child_id,
        "client_request_id": "k-race",
        "content": [{"type": "text", "text": "once"}],
        "streaming_behavior": "steer"
    });
    let req1 =
        json!({"jsonrpc": "2.0", "id": 200, "method": methods::SESSION_PROMPT, "params": params});
    let req2 =
        json!({"jsonrpc": "2.0", "id": 201, "method": methods::SESSION_PROMPT, "params": params});
    client.send_line(&req1.to_string()).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("leader entered control");
    client.send_line(&req2.to_string()).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    release.notify_waiters();

    let mut responses = std::collections::HashMap::new();
    for _ in 0..2 {
        let msg = client.read_raw().await;
        responses.insert(msg["id"].as_u64().unwrap(), msg["result"].clone());
    }
    assert_eq!(responses[&200]["turn_id"], "hosted-once");
    assert_eq!(responses[&201]["turn_id"], "hosted-once");
    assert_eq!(*deliveries.lock().unwrap(), 1);
    assert_eq!(*child_turns.lock().unwrap(), 0);
}

#[tokio::test]
async fn auto_routed_prompt_waits_for_in_flight_explicit_parent_claim_when_idle() {
    struct IdleGatedControl {
        child_id: String,
        deliveries: Arc<Mutex<usize>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SubsessionControl for IdleGatedControl {
        fn owns_subsession(&self, child_session_id: &str) -> bool {
            child_session_id == self.child_id
        }
        fn is_subsession_running(&self, _child_session_id: &str) -> bool {
            false
        }
        async fn prompt_subsession(
            &self,
            _child_session_id: &str,
            _input: AgentInput,
            _behavior: StreamingBehavior,
        ) -> Result<SessionPromptResult, LoomError> {
            *self.deliveries.lock().unwrap() += 1;
            self.entered.notify_one();
            self.release.notified().await;
            Ok(SessionPromptResult {
                turn_id: Some("explicit-resumed".to_string()),
                queued: false,
            })
        }
        async fn cancel_subsession(
            &self,
            _child_session_id: &str,
        ) -> Result<CancelStatus, LoomError> {
            Ok(CancelStatus::NoActiveTurn)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let child_id = store.create().unwrap().id;
    let deliveries = Arc::new(Mutex::new(0usize));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let child_turns = Arc::new(Mutex::new(0usize));
    let control = Arc::new(IdleGatedControl {
        child_id: child_id.clone(),
        deliveries: deliveries.clone(),
        entered: entered.clone(),
        release: release.clone(),
    });

    let store_ref = store.clone();
    let child_id_ref = child_id.clone();
    let child_turns_ref = child_turns.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .clone()
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        let backend_control = if request.session_id.is_none() {
            Some(control.clone() as Arc<dyn SubsessionControl>)
        } else {
            None
        };
        let turn_runs = if id == child_id_ref {
            child_turns_ref.clone()
        } else {
            Arc::new(Mutex::new(0))
        };
        Ok(Box::new(DummyBackend {
            session_id: id,
            store: store_ref.clone(),
            control: backend_control,
            turn_runs,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _task = tokio::spawn(serve(read, write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;

    let explicit_req = json!({
        "jsonrpc": "2.0",
        "id": 300,
        "method": methods::SESSION_PROMPT,
        "params": {
            "session_id": child_id,
            "parent_session_id": parent_id,
            "client_request_id": "k-inflight",
            "content": [{"type": "text", "text": "resume once"}],
            "streaming_behavior": "follow_up"
        }
    });
    let auto_req = json!({
        "jsonrpc": "2.0",
        "id": 301,
        "method": methods::SESSION_PROMPT,
        "params": {
            "session_id": child_id,
            "client_request_id": "k-inflight",
            "content": [{"type": "text", "text": "resume once"}],
            "streaming_behavior": "follow_up"
        }
    });
    client.send_line(&explicit_req.to_string()).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("explicit-parent prompt entered control");
    client.send_line(&auto_req.to_string()).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    release.notify_waiters();

    let mut responses = std::collections::HashMap::new();
    for _ in 0..2 {
        let msg = client.read_raw().await;
        responses.insert(msg["id"].as_u64().unwrap(), msg["result"].clone());
    }
    assert_eq!(responses[&300]["turn_id"], "explicit-resumed");
    assert_eq!(responses[&301]["turn_id"], "explicit-resumed");
    assert_eq!(*deliveries.lock().unwrap(), 1);
    assert_eq!(
        *child_turns.lock().unwrap(),
        0,
        "auto-routed prompt must wait for in-flight explicit-parent claim instead of starting a standalone turn"
    );
}
