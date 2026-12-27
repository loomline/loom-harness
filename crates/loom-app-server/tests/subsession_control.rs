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
    async fn compact(&mut self) -> Result<bool, LoomError> {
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
