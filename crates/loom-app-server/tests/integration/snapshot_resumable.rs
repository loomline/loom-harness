use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ExecutionRef, ExecutionTrigger,
    LoomError, PermissionBroker,
};
use loom_session::{EntryKind, FileSessionStore, InvocationEndStatus, SessionStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct LifecycleBackend {
    store: Arc<dyn SessionStore>,
    session_id: String,
    killed: Arc<AtomicBool>,
    pause_reason: Arc<std::sync::Mutex<Option<String>>>,
    turn_started: Arc<Notify>,
    turn_release: Arc<Notify>,
}

#[async_trait]
impl SessionBackend for LifecycleBackend {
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

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.turn_started.notify_one();
        self.turn_release.notified().await;
        Ok(AgentEndReason::Completed)
    }

    fn is_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    fn pause_reason(&self) -> Option<String> {
        self.pause_reason.lock().unwrap().clone()
    }
}

struct TestClient {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
}

impl TestClient {
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "server closed unexpectedly");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id") == Some(&json!(id)) {
                return msg["result"].clone();
            }
        }
    }

    async fn initialize(&mut self) {
        self.call(
            methods::INITIALIZE,
            json!({
                "client_info": {"name": "resumable-test", "version": "0.1.0"},
                "protocol_version": 1
            }),
        )
        .await;
    }
}

fn spawn_test_server(
    dir: &std::path::Path,
    store: Arc<dyn SessionStore>,
    killed: Arc<AtomicBool>,
    pause_reason: Arc<std::sync::Mutex<Option<String>>>,
    turn_started: Arc<Notify>,
    turn_release: Arc<Notify>,
) -> (TestClient, tokio::task::JoinHandle<()>) {
    let store_ref = store.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(LifecycleBackend {
            store: store_ref.clone(),
            session_id: id,
            killed: killed.clone(),
            pause_reason: pause_reason.clone(),
            turn_started: turn_started.clone(),
            turn_release: turn_release.clone(),
        }))
    });
    let blobs = Arc::new(loom_artifacts::FileBlobStore::for_dir(dir.join("blobs")));
    let config = ServerConfig::new(blobs).with_store(store);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(async move {
        let (sr, sw) = tokio::io::split(server_io);
        let _ = serve(sr, sw, config, factory).await;
    });
    let (read, write) = tokio::io::split(client_io);
    let client = TestClient {
        reader: BufReader::new(read),
        writer: write,
        next_id: 1,
    };
    (client, handle)
}

use loom_protocol::methods;

#[tokio::test]
async fn snapshot_resumable_reflects_idle_abandoned_paused_running_and_killed() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let killed = Arc::new(AtomicBool::new(false));
    let pause_reason = Arc::new(std::sync::Mutex::new(None));
    let turn_started = Arc::new(Notify::new());
    let turn_release = Arc::new(Notify::new());

    let (mut client, _handle) = spawn_test_server(
        dir.path(),
        store.clone(),
        killed.clone(),
        pause_reason.clone(),
        turn_started.clone(),
        turn_release.clone(),
    );
    client.initialize().await;

    let session_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Fresh idle session is not resumable.
    let idle = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(idle["snapshot"]["status"], "idle");
    assert!(
        !idle["snapshot"]
            .get("resumable")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );

    // Abandoned InvocationStarted on active branch makes both load and cold read resumable.
    let exec = ExecutionRef::new(&session_id, "runtime", "inv-abandoned");
    store
        .append(
            &session_id,
            EntryKind::InvocationStarted {
                execution: exec.clone(),
                parent_invocation_id: None,
                root_invocation_id: "inv-abandoned".to_string(),
                trigger: ExecutionTrigger::Custom("prompt".to_string()),
                client_request_id: None,
            },
        )
        .unwrap();
    let abandoned_load = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(abandoned_load["snapshot"]["resumable"], json!(true));
    let abandoned_read = client
        .call(methods::SESSION_READ, json!({ "session_id": session_id }))
        .await;
    assert_eq!(abandoned_read["snapshot"]["resumable"], json!(true));

    // Closing the invocation clears resumable back to false.
    store
        .append(
            &session_id,
            EntryKind::InvocationEnded {
                execution: exec,
                status: InvocationEndStatus::Completed,
                error: None,
            },
        )
        .unwrap();
    let closed_load = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert!(
        !closed_load["snapshot"]
            .get("resumable")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );

    // Paused session is resumable.
    *pause_reason.lock().unwrap() = Some("quota_exhausted".to_string());
    let paused_load = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(paused_load["snapshot"]["status"], "paused");
    assert_eq!(paused_load["snapshot"]["resumable"], json!(true));
    let paused_read = client
        .call(methods::SESSION_READ, json!({ "session_id": session_id }))
        .await;
    assert_eq!(paused_read["snapshot"]["status"], "paused");
    assert_eq!(paused_read["snapshot"]["resumable"], json!(true));

    // Running session is not resumable even if pause_reason was set prior.
    let _prompt = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": session_id,
                "content": [{ "type": "text", "text": "go" }],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), turn_started.notified())
        .await
        .expect("turn should start");
    let running_read = client
        .call(methods::SESSION_READ, json!({ "session_id": session_id }))
        .await;
    assert_eq!(running_read["snapshot"]["status"], "running");
    assert!(
        !running_read["snapshot"]
            .get("resumable")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    turn_release.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Killed session is never resumable even if pause_reason is set.
    killed.store(true, Ordering::SeqCst);
    let killed_load = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(killed_load["snapshot"]["status"], "killed");
    assert!(
        !killed_load["snapshot"]
            .get("resumable")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
}

#[tokio::test]
async fn snapshot_resumable_covers_all_subsession_states_for_load_and_read() {
    use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};

    struct SubsessionBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        subsession: Arc<std::sync::Mutex<Option<SubsessionDescriptor>>>,
        children: Arc<std::sync::Mutex<Vec<SubsessionDescriptor>>>,
    }

    #[async_trait]
    impl SessionBackend for SubsessionBackend {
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
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NoopSteer)
        }
        fn subsession_descriptor(&self) -> Option<SubsessionDescriptor> {
            self.subsession.lock().unwrap().clone()
        }
        fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
            self.children.lock().unwrap().clone()
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
    }

    let make_desc =
        |child_id: &str, parent_id: &str, state: SubsessionState| SubsessionDescriptor {
            child_session_id: child_id.to_string(),
            parent_session_id: parent_id.to_string(),
            root_session_id: None,
            label: "worker".to_string(),
            description: String::new(),
            state,
            pause_reason: matches!(state, SubsessionState::Paused)
                .then(|| "quota_exhausted".to_string()),
            phase: if matches!(state, SubsessionState::Running) {
                SubsessionPhase::Running
            } else {
                SubsessionPhase::Finished
            },
            started_at_ms: None,
            ended_at_ms: None,
            duration_ms: None,
            model: None,
            color: None,
            tool_use_id: None,
            pending_approvals: 0,
            interactive: !state.is_killed(),
            depth: None,
            usage: None,
            last_activity_at_ms: None,
            current_activity: None,
            error: None,
        };

    let cases = [
        (SubsessionState::Paused, "paused", "paused", true),
        (SubsessionState::Failed, "idle", "idle", true),
        (SubsessionState::TimedOut, "idle", "idle", true),
        (SubsessionState::Interrupted, "idle", "idle", true),
        (SubsessionState::Idle, "idle", "idle", false),
        (SubsessionState::Running, "idle", "running", false),
        (SubsessionState::Killed, "killed", "killed", false),
    ];

    for (state, expected_open_status, expected_cold_status, expected_resumable) in cases {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let parent_id = store.create().unwrap().id;
        let child_id = store.create().unwrap().id;
        let subsession = Arc::new(std::sync::Mutex::new(None));
        let children = Arc::new(std::sync::Mutex::new(vec![make_desc(
            &child_id, &parent_id, state,
        )]));

        let store_ref = store.clone();
        let sub_ref = subsession.clone();
        let children_ref = children.clone();
        let parent_ref = parent_id.clone();
        let child_ref = child_id.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            let id = request
                .session_id
                .unwrap_or_else(|| store_ref.create().unwrap().id);
            let is_parent = id == parent_ref;
            let is_child = id == child_ref;
            Ok(Box::new(SubsessionBackend {
                session_id: id,
                store: store_ref.clone(),
                subsession: if is_child {
                    sub_ref.clone()
                } else {
                    Arc::new(std::sync::Mutex::new(None))
                },
                children: if is_parent {
                    children_ref.clone()
                } else {
                    Arc::new(std::sync::Mutex::new(Vec::new()))
                },
            }))
        });
        let blobs = Arc::new(loom_artifacts::FileBlobStore::for_dir(
            dir.path().join("blobs"),
        ));
        let config = ServerConfig::new(blobs).with_store(store.clone());
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let _handle = tokio::spawn(async move {
            let (sr, sw) = tokio::io::split(server_io);
            let _ = serve(sr, sw, config, factory).await;
        });
        let (read, write) = tokio::io::split(client_io);
        let mut client = TestClient {
            reader: BufReader::new(read),
            writer: write,
            next_id: 1,
        };
        client.initialize().await;

        // Open parent so child descriptor is published cold (child not in owners).
        let _ = client
            .call(methods::SESSION_LOAD, json!({ "session_id": parent_id }))
            .await;
        let cold_read = client
            .call(methods::SESSION_READ, json!({ "session_id": child_id }))
            .await;
        assert_eq!(
            cold_read["snapshot"]["status"], expected_cold_status,
            "cold read status mismatch for {state:?}: {cold_read}"
        );
        assert_eq!(
            cold_read["snapshot"]
                .get("resumable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            expected_resumable,
            "cold read resumable mismatch for {state:?}: {cold_read}"
        );

        // Now open the child itself and verify both session/load and session/read.
        *subsession.lock().unwrap() = Some(make_desc(&child_id, &parent_id, state));
        let loaded = client
            .call(methods::SESSION_LOAD, json!({ "session_id": child_id }))
            .await;
        assert_eq!(
            loaded["snapshot"]["status"], expected_open_status,
            "load status mismatch for {state:?}: {loaded}"
        );
        assert_eq!(
            loaded["snapshot"]
                .get("resumable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            expected_resumable,
            "load resumable mismatch for {state:?}: {loaded}"
        );

        let open_read = client
            .call(methods::SESSION_READ, json!({ "session_id": child_id }))
            .await;
        assert_eq!(
            open_read["snapshot"]["status"], expected_open_status,
            "open read status mismatch for {state:?}: {open_read}"
        );
        assert_eq!(
            open_read["snapshot"]
                .get("resumable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            expected_resumable,
            "open read resumable mismatch for {state:?}: {open_read}"
        );
    }
}
