mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::TestClient;
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PendingInteraction,
    PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
};
use loom_protocol::SessionEvent;
use loom_protocol::methods;
use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
use loom_protocol::triggers::{TriggerGroup, TriggerItem, TriggerKind};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tokio::sync::Notify;

use loom_app_server::{
    ApprovalRecorder, BackendCapabilities, BackendFactory, BackendRequest, ModelSwitchHandle,
    ModelSwitchOutcome, RememberedApproval, ServerConfig, SessionBackend, SteerSink, serve,
};

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct RecordingApprovalRecorder {
    calls: AtomicUsize,
}

impl RememberedApproval for RecordingApprovalRecorder {
    fn matches(&self, _request: &PermissionRequest) -> bool {
        false
    }
}

impl ApprovalRecorder for RecordingApprovalRecorder {
    fn remember_tool_approval(
        &self,
        _interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(RecordingApprovalRecorder {
            calls: AtomicUsize::new(0),
        }))
    }
}

struct TestModelSwitch {
    paused: Arc<AtomicBool>,
    pause_reason: Arc<Mutex<Option<String>>>,
    model: Arc<Mutex<Option<String>>>,
    queued: Arc<Mutex<Vec<String>>>,
    running: Arc<AtomicBool>,
}

impl ModelSwitchHandle for TestModelSwitch {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError> {
        if self.paused.swap(false, Ordering::SeqCst) {
            *self.pause_reason.lock().unwrap() = None;
            *self.model.lock().unwrap() = Some(model.to_string());
            return Ok(ModelSwitchOutcome::Applied {
                model: model.to_string(),
                provider: None,
                woke_paused: true,
            });
        }
        if self.running.load(Ordering::SeqCst) {
            self.queued.lock().unwrap().push(model.to_string());
            return Ok(ModelSwitchOutcome::Queued {
                model: model.to_string(),
                provider: None,
            });
        }
        *self.model.lock().unwrap() = Some(model.to_string());
        Ok(ModelSwitchOutcome::Applied {
            model: model.to_string(),
            provider: None,
            woke_paused: false,
        })
    }
}

struct SubsessionTestBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    model: Arc<Mutex<Option<String>>>,
    killed: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pause_reason: Arc<Mutex<Option<String>>>,
    running: Arc<AtomicBool>,
    queued_models: Arc<Mutex<Vec<String>>>,
    narrowed_child: bool,
    descriptor: Option<SubsessionDescriptor>,
    children: Arc<Mutex<Vec<SubsessionDescriptor>>>,
    broker: Option<Arc<dyn PermissionBroker>>,
    recorder: Option<Arc<RecordingApprovalRecorder>>,
    turn_started: Option<Arc<Notify>>,
    turn_release: Option<Arc<Notify>>,
    fork_profiles: Arc<Mutex<Vec<Option<String>>>>,
    trigger_approval_once: bool,
}

#[async_trait]
impl SessionBackend for SubsessionTestBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.lock().unwrap().clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.broker = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.running.store(true, Ordering::SeqCst);
        if let Some(notify) = &self.turn_started {
            notify.notify_one();
        }
        if self.trigger_approval_once {
            self.trigger_approval_once = false;
            if let Some(broker) = &self.broker {
                let req = PermissionRequest::new(
                    "call-1",
                    "custom_tool",
                    json!({"a": 1}),
                    PermissionMode::default(),
                    false,
                );
                let decision = broker.request_approval(&req).await;
                self.running.store(false, Ordering::SeqCst);
                if matches!(decision, PermissionDecision::Allow) {
                    return Ok(AgentEndReason::Completed);
                }
                return Ok(AgentEndReason::Cancelled);
            }
        }
        if let Some(release) = &self.turn_release {
            tokio::select! {
                _ = release.notified() => {}
                _ = cancel.cancelled() => {
                    self.running.store(false, Ordering::SeqCst);
                    return Ok(AgentEndReason::Cancelled);
                }
            }
        }
        self.running.store(false, Ordering::SeqCst);
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        *self.model.lock().unwrap() = Some(model.to_string());
        Ok(())
    }

    async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
        Ok(())
    }

    async fn set_thinking_level(&mut self, _level: &str) -> Result<(), LoomError> {
        Ok(())
    }

    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        self.fork_profiles.lock().unwrap().push(None);
        Ok(())
    }

    async fn fork_with_profile(
        &mut self,
        _from_entry_id: Option<String>,
        profile: Option<String>,
    ) -> Result<(), LoomError> {
        self.fork_profiles.lock().unwrap().push(profile);
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        _entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        Ok(None)
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.recorder
            .clone()
            .map(|r| r as Arc<dyn ApprovalRecorder>)
    }

    fn subsession_descriptor(&self) -> Option<SubsessionDescriptor> {
        self.descriptor.clone()
    }

    fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
        self.children.lock().unwrap().clone()
    }

    fn is_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    fn pause_reason(&self) -> Option<String> {
        self.pause_reason.lock().unwrap().clone()
    }

    fn is_narrowed_child(&self) -> bool {
        self.narrowed_child
    }

    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        Some(Arc::new(TestModelSwitch {
            paused: self.paused.clone(),
            pause_reason: self.pause_reason.clone(),
            model: self.model.clone(),
            queued: self.queued_models.clone(),
            running: self.running.clone(),
        }))
    }
}

fn spawn_with_factory(
    dir: &std::path::Path,
    config: ServerConfig,
    factory: BackendFactory,
) -> (TestClient, tokio::task::JoinHandle<Result<(), LoomError>>) {
    let _ = dir;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let task = tokio::spawn(serve(server_read, server_write, config, factory));
    (TestClient::new(client_io), task)
}

#[tokio::test]
async fn snapshot_and_list_merge_live_subsession_descriptors_and_filter_parent() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;
    let root_other = store.create().unwrap().id;
    let child_desc = SubsessionDescriptor {
        child_session_id: child_id.clone(),
        parent_session_id: parent_id.clone(),
        label: "worker#1".to_string(),
        description: "runs checks".to_string(),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: Some(10),
        ended_at_ms: None,
        duration_ms: None,
        model: Some("live-model".to_string()),
        color: Some("info".to_string()),
        tool_use_id: Some("call-7".to_string()),
        pending_approvals: 1,
        interactive: true,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    };
    let children = Arc::new(Mutex::new(vec![child_desc.clone()]));
    let store_ref = store.clone();
    let children_ref = children.clone();
    let parent_clone = parent_id.clone();
    let child_clone = child_id.clone();
    let child_desc_clone = child_desc.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        let descriptor = if id == child_clone {
            Some(child_desc_clone.clone())
        } else {
            None
        };
        let child_list = if id == parent_clone {
            children_ref.clone()
        } else {
            Arc::new(Mutex::new(Vec::new()))
        };
        Ok(Box::new(SubsessionTestBackend {
            session_id: id,
            store: store_ref.clone(),
            model: Arc::new(Mutex::new(Some("base-model".to_string()))),
            killed: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pause_reason: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            queued_models: Arc::new(Mutex::new(Vec::new())),
            narrowed_child: false,
            descriptor,
            children: child_list,
            broker: None,
            recorder: None,
            turn_started: None,
            turn_release: None,
            fork_profiles: Arc::new(Mutex::new(Vec::new())),
            trigger_approval_once: false,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (mut client, _handle) = spawn_with_factory(dir.path(), config, factory);
    client.initialize().await;

    let sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": parent_id}))
        .await;
    assert_eq!(
        sub["snapshot"]["subsessions"][0]["child_session_id"],
        child_id
    );

    let read_child = client
        .call(methods::SESSION_READ, json!({"session_id": child_id}))
        .await;
    assert_eq!(read_child["snapshot"]["subsession"]["label"], "worker#1");
    assert_eq!(read_child["snapshot"]["status"], "running");

    let filtered = client
        .call(
            methods::SESSION_LIST,
            json!({"parent_session_id": parent_id}),
        )
        .await;
    let items = filtered["sessions"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["session_id"], child_id);
    assert_eq!(items[0]["model"], "live-model");
    assert_eq!(items[0]["subsession"]["label"], "worker#1");

    let roots_only = client
        .call(methods::SESSION_LIST, json!({"include_children": false}))
        .await;
    let root_ids: Vec<&str> = roots_only["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["session_id"].as_str().unwrap())
        .collect();
    assert!(root_ids.contains(&parent_id.as_str()));
    assert!(root_ids.contains(&root_other.as_str()));
    assert!(!root_ids.contains(&child_id.as_str()));
}

#[tokio::test]
async fn killed_session_rejects_mutations_and_allows_reads() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let killed_id = store.create().unwrap().id;
    store
        .append(
            &killed_id,
            EntryKind::Message {
                message: loom_core::Message::user("final words"),
            },
        )
        .unwrap();
    let store_ref = store.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(SubsessionTestBackend {
            session_id: id,
            store: store_ref.clone(),
            model: Arc::new(Mutex::new(Some("m1".to_string()))),
            killed: Arc::new(AtomicBool::new(true)),
            paused: Arc::new(AtomicBool::new(false)),
            pause_reason: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            queued_models: Arc::new(Mutex::new(Vec::new())),
            narrowed_child: false,
            descriptor: None,
            children: Arc::new(Mutex::new(Vec::new())),
            broker: None,
            recorder: None,
            turn_started: None,
            turn_release: None,
            fork_profiles: Arc::new(Mutex::new(Vec::new())),
            trigger_approval_once: false,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (mut client, _handle) = spawn_with_factory(dir.path(), config, factory);
    client.initialize().await;

    let sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": killed_id}))
        .await;
    assert_eq!(sub["snapshot"]["status"], "killed");

    for (method, params) in [
        (
            methods::SESSION_PROMPT,
            json!({
                "session_id": killed_id,
                "content": [{"type": "text", "text": "hello"}],
                "streaming_behavior": "follow_up"
            }),
        ),
        (methods::SESSION_CONTINUE, json!({"session_id": killed_id})),
        (
            methods::SESSION_SET_MODEL,
            json!({"session_id": killed_id, "model": "m2"}),
        ),
        (
            methods::SESSION_SET_PERMISSION_MODE,
            json!({"session_id": killed_id, "mode": "default"}),
        ),
        (
            methods::SESSION_SET_THINKING,
            json!({"session_id": killed_id, "level": "high"}),
        ),
        (methods::SESSION_COMPACT, json!({"session_id": killed_id})),
        (
            methods::SESSION_SWITCH_LEAF,
            json!({"session_id": killed_id, "entry_id": "e1"}),
        ),
        (
            methods::COMMAND_RUN,
            json!({"session_id": killed_id, "name": "help", "arguments": ""}),
        ),
        (methods::EXTENSION_RELOAD, json!({"session_id": killed_id})),
        (methods::RESOURCE_RELOAD, json!({"session_id": killed_id})),
    ] {
        let err = client.call_err(method, params).await;
        assert_eq!(err["code"], -32003, "expected INVALID_STATE for {method}");
        assert_eq!(
            err["data"]["details"]["reason"], "session_killed",
            "expected session_killed reason for {method}: {err}"
        );
    }

    let read = client
        .call(methods::SESSION_READ, json!({"session_id": killed_id}))
        .await;
    assert_eq!(read["snapshot"]["status"], "killed");
    let history = client
        .call(methods::SESSION_HISTORY, json!({"session_id": killed_id}))
        .await;
    assert_eq!(history["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn set_model_succeeds_mid_run_and_wakes_paused_session() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let paused = Arc::new(AtomicBool::new(false));
    let pause_reason = Arc::new(Mutex::new(None));
    let running = Arc::new(AtomicBool::new(false));
    let queued_models = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(Mutex::new(Some("m1".to_string())));
    let turn_started = Arc::new(Notify::new());
    let turn_release = Arc::new(Notify::new());

    let store_ref = store.clone();
    let paused_ref = paused.clone();
    let pause_reason_ref = pause_reason.clone();
    let running_ref = running.clone();
    let queued_ref = queued_models.clone();
    let model_ref = model.clone();
    let started_ref = turn_started.clone();
    let release_ref = turn_release.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(SubsessionTestBackend {
            session_id: id,
            store: store_ref.clone(),
            model: model_ref.clone(),
            killed: Arc::new(AtomicBool::new(false)),
            paused: paused_ref.clone(),
            pause_reason: pause_reason_ref.clone(),
            running: running_ref.clone(),
            queued_models: queued_ref.clone(),
            narrowed_child: false,
            descriptor: None,
            children: Arc::new(Mutex::new(Vec::new())),
            broker: None,
            recorder: None,
            turn_started: Some(started_ref.clone()),
            turn_release: Some(release_ref.clone()),
            fork_profiles: Arc::new(Mutex::new(Vec::new())),
            trigger_approval_once: false,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (mut client, _handle) = spawn_with_factory(dir.path(), config, factory);
    client.initialize().await;

    let session_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let _prompt = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "hold"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), turn_started.notified())
        .await
        .expect("turn should start");

    // Must return immediately without blocking on backend lock.
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.call(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "m2"}),
        ),
    )
    .await
    .expect("mid-run set_model must not block");
    assert_eq!(res["model"], "m2");
    assert_eq!(queued_models.lock().unwrap().as_slice(), ["m2"]);
    turn_release.notify_one();

    let _ = client.until_agent_end().await;

    paused.store(true, Ordering::SeqCst);
    *pause_reason.lock().unwrap() = Some("quota_exhausted".to_string());
    let paused_snap = client
        .call(methods::SESSION_READ, json!({"session_id": session_id}))
        .await;
    assert_eq!(paused_snap["snapshot"]["status"], "paused");
    assert_eq!(paused_snap["snapshot"]["pause_reason"], "quota_exhausted");

    let woke = client
        .call(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "m3"}),
        )
        .await;
    assert_eq!(woke["model"], "m3");
    assert!(!paused.load(Ordering::SeqCst));
    assert_eq!(*model.lock().unwrap(), Some("m3".to_string()));
}

#[tokio::test]
async fn create_and_fork_forward_profile_and_trigger_list_is_capability_gated() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let create_profiles = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let fork_profiles = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let store_ref = store.clone();
    let cp_ref = create_profiles.clone();
    let fp_ref = fork_profiles.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        if request.session_id.is_none() {
            cp_ref.lock().unwrap().push(request.profile.clone());
        }
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(SubsessionTestBackend {
            session_id: id,
            store: store_ref.clone(),
            model: Arc::new(Mutex::new(None)),
            killed: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pause_reason: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            queued_models: Arc::new(Mutex::new(Vec::new())),
            narrowed_child: false,
            descriptor: None,
            children: Arc::new(Mutex::new(Vec::new())),
            broker: None,
            recorder: None,
            turn_started: None,
            turn_release: None,
            fork_profiles: fp_ref.clone(),
            trigger_approval_once: false,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone())
        .with_trigger_provider(Arc::new(|_sid, prefix, _q| {
            vec![TriggerGroup {
                prefix: prefix.unwrap_or("@").to_string(),
                kind: TriggerKind::Profile,
                title: "Profiles".to_string(),
                items: vec![TriggerItem {
                    id: "research".to_string(),
                    label: "research".to_string(),
                    insert_text: "@research ".to_string(),
                    description: "read-only".to_string(),
                    kind: TriggerKind::Profile,
                    group: None,
                    color: None,
                    disambiguator: None,
                }],
            }]
        }));
    let (mut client, _handle) = spawn_with_factory(dir.path(), config, factory.clone());
    client.initialize().await;

    let session_id = client
        .call(methods::SESSION_CREATE, json!({"profile": "architect"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        create_profiles.lock().unwrap().as_slice(),
        [Some("architect".to_string())]
    );

    client
        .call(
            methods::SESSION_FORK,
            json!({"session_id": session_id, "profile": "reviewer"}),
        )
        .await;
    assert_eq!(
        fork_profiles.lock().unwrap().as_slice(),
        [Some("reviewer".to_string())]
    );

    let triggers = client
        .call(
            methods::TRIGGER_LIST,
            json!({"session_id": session_id, "prefix": "@"}),
        )
        .await;
    assert_eq!(triggers["groups"][0]["items"][0]["id"], "research");

    // Disabled capability rejects trigger/list.
    let caps = BackendCapabilities {
        triggers: false,
        ..Default::default()
    };
    let disabled_config =
        ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs2"))))
            .with_store(store)
            .with_capabilities(caps);
    let (mut disabled_client, _h2) = spawn_with_factory(dir.path(), disabled_config, factory);
    let init = disabled_client.initialize().await;
    assert!(
        !init["capabilities"]["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == methods::TRIGGER_LIST)
    );
    let err = disabled_client
        .call_err(methods::TRIGGER_LIST, json!({"session_id": session_id}))
        .await;
    assert_eq!(err["code"], -32601);
}

#[tokio::test]
async fn narrowed_child_clamps_approved_always_and_attributes_pending_interaction() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;
    let recorder = Arc::new(RecordingApprovalRecorder {
        calls: AtomicUsize::new(0),
    });
    let descriptor = SubsessionDescriptor {
        child_session_id: child_id.clone(),
        parent_session_id: parent_id.clone(),
        label: "worker#2".to_string(),
        description: "edits files".to_string(),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    };
    let store_ref = store.clone();
    let recorder_ref = recorder.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(SubsessionTestBackend {
            session_id: id,
            store: store_ref.clone(),
            model: Arc::new(Mutex::new(None)),
            killed: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pause_reason: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            queued_models: Arc::new(Mutex::new(Vec::new())),
            narrowed_child: true,
            descriptor: Some(descriptor.clone()),
            children: Arc::new(Mutex::new(Vec::new())),
            broker: None,
            recorder: Some(recorder_ref.clone()),
            turn_started: None,
            turn_release: None,
            fork_profiles: Arc::new(Mutex::new(Vec::new())),
            trigger_approval_once: true,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store);
    let (mut client, _handle) = spawn_with_factory(dir.path(), config, factory);
    client.initialize().await;

    client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "content": [{"type": "text", "text": "run"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;

    let pending_events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    let interaction = pending_events
        .into_iter()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending");
    let interaction_id = interaction.id.clone();
    assert_eq!(interaction.session_id.as_deref(), Some(child_id.as_str()));
    assert_eq!(
        interaction.parent_session_id.as_deref(),
        Some(parent_id.as_str())
    );
    assert_eq!(interaction.source_label.as_deref(), Some("worker#2"));

    let resolved = client
        .call(
            methods::INTERACTION_RESOLVE,
            json!({
                "session_id": child_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(
        recorder.calls.load(Ordering::SeqCst),
        0,
        "narrowed child must never persist approved_always to ApprovalRecorder"
    );

    let end_events = client.until_agent_end().await;
    let end_reason = end_events
        .into_iter()
        .find_map(|params| match params.event {
            SessionEvent::AgentEnd { reason } => Some(reason),
            _ => None,
        })
        .expect("agent_end");
    assert_eq!(end_reason, AgentEndReason::Completed);
}

#[tokio::test]
async fn emit_subsession_updated_uses_each_runtimes_epoch_without_grandparent_leak() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let grandparent_id = store.create().unwrap().id;
    let parent_id = store.create().unwrap().id;
    let child_id = store.create().unwrap().id;

    let ownership = Arc::new(loom_app_server::SessionOwnershipRegistry::new());
    let store_ref = store.clone();
    let gp_ref = grandparent_id.clone();
    let parent_ref = parent_id.clone();
    let child_ref = child_id.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request.session_id.unwrap();
        let descriptor = if id == parent_ref {
            Some(SubsessionDescriptor {
                child_session_id: parent_ref.clone(),
                parent_session_id: gp_ref.clone(),
                label: "parent".to_string(),
                description: String::new(),
                state: SubsessionState::Running,
                pause_reason: None,
                phase: SubsessionPhase::Running,
                started_at_ms: None,
                ended_at_ms: None,
                duration_ms: None,
                model: None,
                color: None,
                tool_use_id: None,
                pending_approvals: 0,
                interactive: true,
                depth: None,
                usage: None,
                last_activity_at_ms: None,
                current_activity: None,
                error: None,
            })
        } else if id == child_ref {
            Some(SubsessionDescriptor {
                child_session_id: child_ref.clone(),
                parent_session_id: parent_ref.clone(),
                label: "child".to_string(),
                description: String::new(),
                state: SubsessionState::Running,
                pause_reason: None,
                phase: SubsessionPhase::Running,
                started_at_ms: None,
                ended_at_ms: None,
                duration_ms: None,
                model: None,
                color: None,
                tool_use_id: None,
                pending_approvals: 0,
                interactive: true,
                depth: None,
                usage: None,
                last_activity_at_ms: None,
                current_activity: None,
                error: None,
            })
        } else {
            None
        };
        Ok(Box::new(SubsessionTestBackend {
            session_id: id,
            store: store_ref.clone(),
            model: Arc::new(Mutex::new(None)),
            killed: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pause_reason: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            queued_models: Arc::new(Mutex::new(Vec::new())),
            narrowed_child: false,
            descriptor,
            children: Arc::new(Mutex::new(Vec::new())),
            broker: None,
            recorder: None,
            turn_started: None,
            turn_release: None,
            fork_profiles: Arc::new(Mutex::new(Vec::new())),
            trigger_approval_once: false,
        }))
    });
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let (mut client, _handle) = spawn_with_factory(dir.path(), config, factory);
    client.initialize().await;

    let gp_sub = client
        .call(
            methods::SESSION_SUBSCRIBE,
            json!({"session_id": grandparent_id}),
        )
        .await;
    let parent_sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": parent_id}))
        .await;
    let child_sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    let gp_epoch = gp_sub["snapshot"]["log_epoch"].as_u64().unwrap();
    let parent_epoch = parent_sub["snapshot"]["log_epoch"].as_u64().unwrap();
    let child_epoch = child_sub["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(gp_epoch >= 1 && parent_epoch >= 1 && child_epoch >= 1);

    let desc = SubsessionDescriptor {
        child_session_id: child_id.clone(),
        parent_session_id: parent_id.clone(),
        label: "child".to_string(),
        description: "nested".to_string(),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    };
    ownership.emit_subsession_updated(desc.clone()).await;
    ownership.emit_subsession_updated(desc).await;

    let mut parent_seqs = Vec::new();
    let mut child_seqs = Vec::new();
    let mut grandparent_hits = 0usize;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while (parent_seqs.len() < 2 || child_seqs.len() < 2) && tokio::time::Instant::now() < deadline
    {
        let batch = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.events_until(|p| matches!(p.event, SessionEvent::SubsessionUpdated { .. })),
        )
        .await
        .expect("subsession_updated event");
        for p in batch {
            if !matches!(p.event, SessionEvent::SubsessionUpdated { .. }) {
                continue;
            }
            if p.session_id == parent_id {
                assert_eq!(p.log_epoch, parent_epoch);
                parent_seqs.push(p.seq);
            } else if p.session_id == child_id {
                assert_eq!(p.log_epoch, child_epoch);
                child_seqs.push(p.seq);
            } else if p.session_id == grandparent_id {
                grandparent_hits += 1;
            }
        }
    }
    assert_eq!(parent_seqs, vec![1, 2]);
    assert_eq!(child_seqs, vec![1, 2]);
    assert_eq!(grandparent_hits, 0);

    // Confirm no extra event was leaked to grandparent or emitted for unknown sessions.
    let unknown_desc = SubsessionDescriptor {
        child_session_id: "unknown-child".to_string(),
        parent_session_id: "unknown-parent".to_string(),
        label: "ghost".to_string(),
        description: String::new(),
        state: SubsessionState::Idle,
        pause_reason: None,
        phase: SubsessionPhase::Finished,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: false,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    };
    ownership.emit_subsession_updated(unknown_desc).await;

    // Also prove child_shared waiter lookup works even while child_runtime is open.
    let child_shared = Arc::new(
        loom_app_server::runtime::RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store,
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_narrowed_child(true);
    child_shared.set_parent_session_id(Some(parent_id.clone()));
    ownership.register_child_shared_sync(child_id.clone(), child_shared.clone());
    let broker = loom_app_server::broker::ProtocolPermissionBroker::new(child_shared.clone());
    let approval_task = tokio::spawn(async move {
        broker
            .request_approval(&PermissionRequest::new(
                "call-1",
                "demo",
                json!({}),
                PermissionMode::new("default"),
                false,
            ))
            .await
    });
    let pending_batch = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.events_until(|p| matches!(p.event, SessionEvent::InteractionPending { .. })),
    )
    .await
    .expect("bubbled approval");
    let interaction = pending_batch
        .into_iter()
        .find_map(|p| match p.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction");
    let interaction_id = interaction.id.clone();
    let resolved_child = ownership.get_child_shared(&child_id).await.unwrap();
    assert!(resolved_child.has_interaction_waiter(&interaction_id).await);
    let res = client
        .call(
            methods::INTERACTION_RESOLVE,
            json!({
                "session_id": child_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(res["status"], "resolved");
    let decision = tokio::time::timeout(std::time::Duration::from_secs(5), approval_task)
        .await
        .expect("child waiter must unblock")
        .unwrap();
    assert!(matches!(decision, PermissionDecision::Allow));
}
