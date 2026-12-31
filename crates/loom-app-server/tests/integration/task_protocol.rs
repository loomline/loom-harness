use crate::common;
use std::sync::{Arc, Mutex};

use crate::common::{TestEnv, create_session};
use async_trait::async_trait;
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink,
    TaskControl, TaskEventSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker,
};
use loom_protocol::methods;
use loom_protocol::tasks::{TaskDescriptor, TaskReadOutputResult};
use loom_session::SessionStore;
use serde_json::{Value, json};
use tokio::io::{duplex, split};

struct FakeSteerSink;
impl SteerSink for FakeSteerSink {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

#[derive(Clone, Default)]
struct FakeTaskControl {
    tasks: Arc<Mutex<Vec<TaskDescriptor>>>,
    sink: Arc<Mutex<Option<TaskEventSink>>>,
}

impl FakeTaskControl {
    fn set_tasks(&self, tasks: Vec<TaskDescriptor>) {
        *self.tasks.lock().unwrap() = tasks;
    }

    fn emit(&self, task: TaskDescriptor) {
        if let Some(sink) = self.sink.lock().unwrap().clone() {
            sink(task);
        }
    }
}

#[async_trait]
impl TaskControl for FakeTaskControl {
    fn list_tasks(&self) -> Vec<TaskDescriptor> {
        self.tasks.lock().unwrap().clone()
    }

    async fn read_task_output(
        &self,
        task_id: &str,
        offset: Option<u64>,
        _max_bytes: Option<usize>,
    ) -> Result<TaskReadOutputResult, LoomError> {
        let data = "hello world";
        let start = offset.unwrap_or(0) as usize;
        let chunk = data.get(start..).unwrap_or("").to_string();
        let next = data.len() as u64;
        Ok(TaskReadOutputResult {
            task_id: task_id.to_string(),
            chunk,
            next_offset: next,
            eof: true,
            truncated: false,
        })
    }

    async fn stop_task(
        &self,
        task_id: &str,
        reason: Option<String>,
    ) -> Result<Option<TaskDescriptor>, LoomError> {
        let mut guard = self.tasks.lock().unwrap();
        let Some(task) = guard.iter_mut().find(|item| item.id == task_id) else {
            return Ok(None);
        };
        task.state = "cancelled".to_string();
        task.error = Some(reason.unwrap_or_else(|| "stopped".to_string()));
        task.ended_at_ms = Some(250);
        task.duration_ms = Some(150);
        Ok(Some(task.clone()))
    }

    fn send_task_input(&self, task_id: &str, input: &str) -> Result<bool, LoomError> {
        let guard = self.tasks.lock().unwrap();
        let Some(task) = guard.iter().find(|item| item.id == task_id) else {
            return Err(LoomError::new(ErrorKind::NotFound, "unknown task"));
        };
        Ok(task.interactive && !input.is_empty())
    }
}

struct TaskBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    control: FakeTaskControl,
}

#[async_trait]
impl SessionBackend for TaskBackend {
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
        Box::new(FakeSteerSink)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn active_work(&self) -> (usize, usize) {
        let active = self
            .control
            .list_tasks()
            .into_iter()
            .filter(|t| matches!(t.state.as_str(), "queued" | "running"))
            .count();
        (active, 0)
    }

    fn task_control(&self) -> Option<Arc<dyn TaskControl>> {
        Some(Arc::new(self.control.clone()))
    }

    fn set_task_event_sink(&mut self, sink: TaskEventSink) {
        *self.control.sink.lock().unwrap() = Some(sink);
    }
}

fn running_task(id: &str) -> TaskDescriptor {
    TaskDescriptor {
        id: id.to_string(),
        kind: "shell".to_string(),
        label: "cargo test".to_string(),
        state: "running".to_string(),
        exit_code: None,
        error: None,
        timeout_kind: None,
        started_at_ms: Some(100),
        ended_at_ms: None,
        duration_ms: None,
        interactive: true,
        artifact_ref: None,
    }
}

fn spawn_task_server(
    config: ServerConfig,
    factory: BackendFactory,
) -> (common::TestClient, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = duplex(64 * 1024);
    let (server_read, server_write) = split(server_io);
    let handle = tokio::spawn(async move {
        let _ = serve(server_read, server_write, config, factory).await;
    });
    let client = common::TestClient::new(client_io);
    (client, handle)
}

#[tokio::test]
async fn task_rpcs_snapshot_and_transient_events_work_when_capability_enabled() {
    let env = TestEnv::new(vec![]);
    let store: Arc<dyn SessionStore> = Arc::new(env.store());
    let session = store.create().unwrap();
    let control = FakeTaskControl::default();
    control.set_tasks(vec![running_task("t-1")]);

    let config = env.server_config().with_capabilities(BackendCapabilities {
        tasks: true,
        ..BackendCapabilities::default()
    });
    let factory_control = control.clone();
    let session_id_for_factory = session.id.clone();
    let factory: BackendFactory = Arc::new(move |_req: BackendRequest| {
        Ok(Box::new(TaskBackend {
            session_id: session_id_for_factory.clone(),
            store: store.clone(),
            control: factory_control.clone(),
        }))
    });

    let (mut client, _server) = spawn_task_server(config, factory);
    let init = client.initialize().await;
    assert_eq!(init["capabilities"]["tasks"], json!(true));
    let advertised: Vec<&str> = init["capabilities"]["methods"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for method in [
        methods::TASK_LIST,
        methods::TASK_READ_OUTPUT,
        methods::TASK_STOP,
        methods::TASK_SEND_INPUT,
    ] {
        assert!(advertised.contains(&method), "missing {method}");
    }

    let session_id = create_session(&mut client).await;
    let loaded = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(loaded["snapshot"]["tasks"][0]["id"], json!("t-1"));
    assert_eq!(
        loaded["snapshot"]["active_work"]["background_tasks"],
        json!(1)
    );

    let listed = client
        .call(methods::TASK_LIST, json!({ "session_id": session_id }))
        .await;
    assert_eq!(listed["tasks"].as_array().unwrap().len(), 1);

    let output = client
        .call(
            methods::TASK_READ_OUTPUT,
            json!({ "session_id": session_id, "task_id": "t-1", "offset": 6 }),
        )
        .await;
    assert_eq!(output["chunk"], json!("world"));
    assert_eq!(output["eof"], json!(true));

    let sent = client
        .call(
            methods::TASK_SEND_INPUT,
            json!({ "session_id": session_id, "task_id": "t-1", "input": "ok\n" }),
        )
        .await;
    assert_eq!(sent["accepted"], json!(true));

    let mut updated = running_task("t-1");
    updated.label = "cargo test --all".to_string();
    control.emit(updated);

    let stopped = client
        .call(
            methods::TASK_STOP,
            json!({ "session_id": session_id, "task_id": "t-1", "reason": "requested" }),
        )
        .await;
    assert_eq!(stopped["task"]["state"], json!("cancelled"));
    assert_eq!(stopped["task"]["duration_ms"], json!(150));

    let mut saw_task_updated = false;
    let mut saw_zero_work = false;
    for event in client.inbox.drain(..) {
        if event["method"] != methods::SESSION_EVENT {
            continue;
        }
        let kind = event["params"]["event"]["type"].as_str();
        if kind == Some("task_updated") && event["params"]["event"]["task"]["id"] == "t-1" {
            saw_task_updated = true;
        }
        if kind == Some("active_work_updated")
            && event["params"]["event"]["active_work"]["background_tasks"] == 0
        {
            saw_zero_work = true;
        }
    }
    assert!(saw_task_updated, "expected live task_updated event");
    assert!(saw_zero_work, "expected active_work_updated with 0 tasks");
}

#[tokio::test]
async fn task_rpcs_are_rejected_and_omitted_when_capability_disabled() {
    let env = TestEnv::new(vec![]);
    let store: Arc<dyn SessionStore> = Arc::new(env.store());
    let session = store.create().unwrap();
    let config = env
        .server_config()
        .with_capabilities(BackendCapabilities::default());
    let session_id_for_factory = session.id.clone();
    let factory: BackendFactory = Arc::new(move |_req: BackendRequest| {
        Ok(Box::new(TaskBackend {
            session_id: session_id_for_factory.clone(),
            store: store.clone(),
            control: FakeTaskControl::default(),
        }))
    });

    let (mut client, _server) = spawn_task_server(config, factory);
    let init = client.initialize().await;
    assert!(init["capabilities"].get("tasks").is_none());
    let advertised: Vec<&str> = init["capabilities"]["methods"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!advertised.contains(&methods::TASK_LIST));

    let req_id = client
        .request_id(methods::TASK_LIST, json!({ "session_id": session.id }))
        .await;
    let err = client
        .wait_response(req_id)
        .await
        .expect_err("expected method not found");
    assert_eq!(err["code"], json!(-32601));
}

struct BlockingTaskBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    control: FakeTaskControl,
    subagents: Arc<std::sync::atomic::AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl SessionBackend for BlockingTaskBackend {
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
        Box::new(FakeSteerSink)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        self.started.notify_one();
        self.release.notified().await;
        on_event(&AgentEvent::TurnEnd { turn: 0 });
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn active_work(&self) -> (usize, usize) {
        let active = self
            .control
            .list_tasks()
            .into_iter()
            .filter(|t| matches!(t.state.as_str(), "queued" | "running"))
            .count();
        (
            active,
            self.subagents.load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    fn task_control(&self) -> Option<Arc<dyn TaskControl>> {
        Some(Arc::new(self.control.clone()))
    }

    fn set_task_event_sink(&mut self, sink: TaskEventSink) {
        *self.control.sink.lock().unwrap() = Some(sink);
    }
}

#[tokio::test]
async fn snapshot_while_backend_lock_is_held_preserves_live_active_work() {
    let env = TestEnv::new(vec![]);
    let store: Arc<dyn SessionStore> = Arc::new(env.store());
    let session = store.create().unwrap();
    let control = FakeTaskControl::default();
    let subagents = Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let config = env.server_config().with_capabilities(BackendCapabilities {
        tasks: true,
        ..BackendCapabilities::default()
    });
    let factory: BackendFactory = {
        let store = store.clone();
        let control = control.clone();
        let subagents = subagents.clone();
        let started = started.clone();
        let release = release.clone();
        let sid = session.id.clone();
        Arc::new(move |_req: BackendRequest| {
            Ok(Box::new(BlockingTaskBackend {
                session_id: sid.clone(),
                store: store.clone(),
                control: control.clone(),
                subagents: subagents.clone(),
                started: started.clone(),
                release: release.clone(),
            }))
        })
    };

    let (mut client, _server) = spawn_task_server(config, factory);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    // Prompt holds the backend lock inside run_turn while state.active_work is still (0, 0).
    let _ = client
        .call(
            methods::SESSION_PROMPT,
            common::prompt_params(&session_id, "hold lock", "follow_up"),
        )
        .await;
    started.notified().await;

    // While the backend lock is held, start two live background tasks.
    control.set_tasks(vec![running_task("t-live-1"), running_task("t-live-2")]);
    control.emit(running_task("t-live-1"));

    let loaded = client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        loaded["snapshot"]["active_work"]["background_tasks"],
        json!(2)
    );
    assert_eq!(loaded["snapshot"]["active_work"]["subagents"], json!(2));

    release.notify_one();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("turn ends");
}
