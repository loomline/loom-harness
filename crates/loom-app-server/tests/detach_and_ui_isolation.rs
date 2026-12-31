//! Acceptance tests for `SessionDetachPolicy::GracePeriod`, unsubscribed
//! cold-load runtime TTL reclamation, per-connection UI capability isolation,
//! and single `TaskUpdated` emission on `task/stop`.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, prompt_params};
use loom_app_server::{
    BackendFactory, BackendRequest, ExtensionUiBroker, ExtensionUiRequest, ServerConfig,
    SessionBackend, SessionDetachPolicy, SessionOwnershipRegistry, SteerSink, TaskControl,
    TaskEventSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
    PermissionBroker, PermissionMode, PermissionRequest,
};
use loom_protocol::methods;
use loom_protocol::tasks::{TaskDescriptor, TaskReadOutputResult};
use loom_protocol::ui::{UiDocument, UiNode};
use loom_protocol::ui_descriptors::{
    UiDescriptor, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiSlot,
};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tokio::io::{duplex, split};
use tokio::sync::Notify;

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

struct DetachBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    broker: Option<Arc<dyn PermissionBroker>>,
    ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    turn_started: Arc<Notify>,
    turn_cancelled: Arc<AtomicBool>,
    turn_completed: Arc<AtomicBool>,
    lease_released: Arc<AtomicBool>,
    ui_descriptors: Vec<UiDescriptor>,
    ui_render_descriptors: Vec<UiRenderDescriptor>,
    ui_resources: Vec<UiResourceDeclaration>,
    task_sink: Arc<Mutex<Option<TaskEventSink>>>,
    task_emits: Arc<AtomicUsize>,
    tasks: Arc<Mutex<Vec<TaskDescriptor>>>,
}

impl Drop for DetachBackend {
    fn drop(&mut self) {
        self.lease_released.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct EmittingTaskControl {
    tasks: Arc<Mutex<Vec<TaskDescriptor>>>,
    sink: Arc<Mutex<Option<TaskEventSink>>>,
}

#[async_trait]
impl TaskControl for EmittingTaskControl {
    fn list_tasks(&self) -> Vec<TaskDescriptor> {
        self.tasks.lock().unwrap().clone()
    }

    async fn read_task_output(
        &self,
        task_id: &str,
        _offset: Option<u64>,
        _max_bytes: Option<usize>,
    ) -> Result<TaskReadOutputResult, LoomError> {
        Ok(TaskReadOutputResult {
            task_id: task_id.to_string(),
            chunk: String::new(),
            next_offset: 0,
            eof: true,
            truncated: false,
        })
    }

    async fn stop_task(
        &self,
        task_id: &str,
        _reason: Option<String>,
    ) -> Result<Option<TaskDescriptor>, LoomError> {
        let mut guard = self.tasks.lock().unwrap();
        let Some(task) = guard.iter_mut().find(|t| t.id == task_id) else {
            return Ok(None);
        };
        task.state = "cancelled".to_string();
        let snapshot = task.clone();
        drop(guard);
        if let Some(sink) = self.sink.lock().unwrap().clone() {
            sink(snapshot.clone());
        }
        Ok(Some(snapshot))
    }

    fn send_task_input(&self, _task_id: &str, _input: &str) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[async_trait]
impl SessionBackend for DetachBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("test-model".to_string())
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

    fn command_facet(&self) -> Option<&dyn loom_app_server::CommandFacet> {
        Some(self)
    }

    fn command_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::CommandFacet> {
        Some(self)
    }

    fn ui_facet(&self) -> Option<&dyn loom_app_server::UiFacet> {
        Some(self)
    }

    fn ui_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::UiFacet> {
        Some(self)
    }

    fn task_control(&self) -> Option<Arc<dyn TaskControl>> {
        Some(Arc::new(EmittingTaskControl {
            tasks: self.tasks.clone(),
            sink: self.task_sink.clone(),
        }))
    }

    fn set_task_event_sink(&mut self, sink: TaskEventSink) {
        let emits = self.task_emits.clone();
        *self.task_sink.lock().unwrap() = Some(Arc::new(move |task| {
            emits.fetch_add(1, Ordering::SeqCst);
            sink(task);
        }));
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        self.turn_started.notify_one();
        let broker = self.broker.clone().expect("permission broker");
        let req = PermissionRequest::new(
            "call-1",
            "write",
            json!({"path": "a.txt"}),
            PermissionMode::default(),
            false,
        );
        let outcome = broker.request_approval(&req).await;
        if cancel.is_cancelled() {
            self.turn_cancelled.store(true, Ordering::SeqCst);
            on_event(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Cancelled,
            });
            return Ok(AgentEndReason::Cancelled);
        }
        assert_eq!(outcome, loom_core::PermissionDecision::Allow);
        self.turn_completed.store(true, Ordering::SeqCst);
        on_event(&AgentEvent::MessageEnd {
            message: Message::assistant_text("approved and finished"),
        });
        on_event(&AgentEvent::TurnEnd { turn: 0 });
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[async_trait]
impl loom_app_server::UiFacet for DetachBackend {
    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.ui_broker = broker;
    }

    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        (
            self.ui_descriptors.clone(),
            self.ui_render_descriptors.clone(),
        )
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        self.ui_resources.clone()
    }
}

#[async_trait]
impl loom_app_server::CommandFacet for DetachBackend {
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<loom_protocol::results::CommandRunResult, LoomError> {
        if name == "show_ui" {
            let ui = self.ui_broker.clone().expect("ui broker");
            let doc = UiDocument {
                title: Some("Secret Modal".to_string()),
                body: vec![UiNode::Text {
                    text: "UI-only payload".to_string(),
                    link: None,
                }],
                actions: Vec::new(),
            };
            let handle = ui
                .show(ExtensionUiRequest {
                    session_id: self.session_id.clone(),
                    extension: "ext-ui".to_string(),
                    generation: 1,
                    document: doc.clone(),
                })
                .await?;
            let mut updated = doc;
            updated.title = Some("Updated Modal".to_string());
            ui.update(&handle, updated).await?;
            ui.close(&handle, Some("done".to_string())).await?;
        } else if name == "open_modal" {
            let ui = self.ui_broker.clone().expect("ui broker");
            let _ = ui
                .show(ExtensionUiRequest {
                    session_id: self.session_id.clone(),
                    extension: "ext-ui".to_string(),
                    generation: 1,
                    document: UiDocument {
                        title: Some("Pending Modal".to_string()),
                        body: vec![UiNode::Text {
                            text: "stays pending".to_string(),
                            link: None,
                        }],
                        actions: Vec::new(),
                    },
                })
                .await?;
        }
        Ok(loom_protocol::results::CommandRunResult::display("ok"))
    }
}

fn spawn_with_config(
    config: ServerConfig,
    factory: BackendFactory,
) -> (TestClient, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = duplex(64 * 1024);
    let (sr, sw) = split(server_io);
    let task = tokio::spawn(async move {
        let _ = serve(sr, sw, config, factory).await;
    });
    (TestClient::new(client_io), task)
}

#[tokio::test]
async fn grace_period_keeps_turn_and_approval_alive_on_reconnect_and_cleans_up_on_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let turn_started = Arc::new(Notify::new());
    let turn_cancelled = Arc::new(AtomicBool::new(false));
    let turn_completed = Arc::new(AtomicBool::new(false));
    let lease_released = Arc::new(AtomicBool::new(false));

    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_journal_dir(dir.path().join("journals"))
        .with_detach_policy(SessionDetachPolicy::GracePeriod(Duration::from_millis(250)));

    let factory: BackendFactory = {
        let store = store.clone();
        let turn_started = turn_started.clone();
        let turn_cancelled = turn_cancelled.clone();
        let turn_completed = turn_completed.clone();
        let lease_released = lease_released.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(DetachBackend {
                session_id: sid,
                store: store.clone(),
                broker: None,
                ui_broker: None,
                turn_started: turn_started.clone(),
                turn_cancelled: turn_cancelled.clone(),
                turn_completed: turn_completed.clone(),
                lease_released: lease_released.clone(),
                ui_descriptors: Vec::new(),
                ui_render_descriptors: Vec::new(),
                ui_resources: Vec::new(),
                task_sink: Arc::new(Mutex::new(None)),
                task_emits: Arc::new(AtomicUsize::new(0)),
                tasks: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    };

    // Client 1 creates session and triggers a turn that blocks on approval.
    let (mut c1, s1) = spawn_with_config(config.clone(), factory.clone());
    c1.initialize().await;
    let session_id = c1.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = c1
        .call(
            methods::SESSION_PROMPT,
            prompt_params(&session_id, "need approval", "follow_up"),
        )
        .await;
    turn_started.notified().await;
    let pending_ev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = c1.next_event().await;
            if let loom_protocol::SessionEvent::InteractionPending { interaction } = ev.event {
                break interaction;
            }
        }
    })
    .await
    .expect("pending approval event");

    // Disconnect client 1; grace period keeps runtime & pending approval alive.
    drop(c1);
    let _ = s1.await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!turn_cancelled.load(Ordering::SeqCst));
    assert!(!lease_released.load(Ordering::SeqCst));

    // Client 2 reconnects within the grace window, sees pending approval, and approves it.
    let (mut c2, s2) = spawn_with_config(config.clone(), factory.clone());
    c2.initialize().await;
    let sub = c2
        .call(
            methods::SESSION_SUBSCRIBE,
            json!({ "session_id": session_id }),
        )
        .await;
    assert_eq!(sub["snapshot"]["status"], "running");
    assert_eq!(
        sub["snapshot"]["pending_interactions"][0]["id"],
        pending_ev.id
    );
    let resolved = c2
        .call(
            methods::INTERACTION_RESOLVE,
            json!({
                "session_id": session_id,
                "interaction_id": pending_ev.id,
                "invocation_id": pending_ev.invocation_id,
                "operation_id": pending_ev.operation_id,
                "attempt": pending_ev.attempt,
                "argument_digest": pending_ev.argument_digest,
                "resolution": { "type": "approved" }
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let _ = tokio::time::timeout(Duration::from_secs(2), c2.until_agent_end())
        .await
        .expect("turn finishes after reconnect");
    assert!(turn_completed.load(Ordering::SeqCst));

    // Now disconnect client 2 and let the grace period expire -> runtime torn down.
    drop(c2);
    let _ = s2.await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !lease_released.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("grace timeout must tear down runtime and release backend/journal");
    assert!(ownership.get(&session_id).await.is_none());
}

#[tokio::test]
async fn unsubscribed_cold_load_releases_journal_and_writer_lease_within_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let journal_dir = dir.path().join("journals");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let session_id = store.create().unwrap().id;
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let lease_released = Arc::new(AtomicBool::new(false));

    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_journal_dir(&journal_dir)
        .with_idle_runtime_ttl(Some(Duration::from_millis(80)));

    let factory: BackendFactory = {
        let store = store.clone();
        let lease_released = lease_released.clone();
        Arc::new(move |_req: BackendRequest| {
            Ok(Box::new(DetachBackend {
                session_id: session_id.clone(),
                store: store.clone(),
                broker: None,
                ui_broker: None,
                turn_started: Arc::new(Notify::new()),
                turn_cancelled: Arc::new(AtomicBool::new(false)),
                turn_completed: Arc::new(AtomicBool::new(false)),
                lease_released: lease_released.clone(),
                ui_descriptors: Vec::new(),
                ui_render_descriptors: Vec::new(),
                ui_resources: Vec::new(),
                task_sink: Arc::new(Mutex::new(None)),
                task_emits: Arc::new(AtomicUsize::new(0)),
                tasks: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    };

    let (mut client, server) = spawn_with_config(config, factory);
    client.initialize().await;
    let sid = store.list().unwrap()[0].id.clone();
    let _ = client
        .call(methods::MODEL_LIST, json!({ "session_id": sid }))
        .await;
    // Wait for idle TTL reclamation even while the client connection stays open.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !lease_released.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cold-loaded unsubscribed runtime must be reclaimed within TTL");
    assert!(ownership.get(&sid).await.is_none());
    // Reopening the journal file succeeds cleanly (worker thread joined & released).
    let (reopened, _) =
        loom_app_server::journal::JournalFile::open(&journal_dir, &sid, 16).unwrap();
    reopened.close();
    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn non_ui_client_receives_zero_extension_ui_notifications_and_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_ownership(ownership.clone());

    let ui_desc = UiDescriptor {
        extension: "ext-ui".to_string(),
        id: "status-1".to_string(),
        slot: UiSlot::Footer,
        text: "visible-to-ui".to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    };
    let render_desc = UiRenderDescriptor {
        extension: "ext-ui".to_string(),
        kind: UiRenderKind::Tool,
        custom_type: "my_tool".to_string(),
        fallback_text: "tool fallback".to_string(),
        title: Some("My Tool".to_string()),
        label: None,
        accent: None,
        structured_content: None,
        slots: None,
        group_key: None,
        group_label: None,
    };
    let resource_decl = UiResourceDeclaration {
        uri: "ui://ext-ui/panel".to_string(),
        extension: "ext-ui".to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: None,
        csp: Default::default(),
        permissions: Vec::new(),
    };

    let factory: BackendFactory = {
        let store = store.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(DetachBackend {
                session_id: sid,
                store: store.clone(),
                broker: None,
                ui_broker: None,
                turn_started: Arc::new(Notify::new()),
                turn_cancelled: Arc::new(AtomicBool::new(false)),
                turn_completed: Arc::new(AtomicBool::new(false)),
                lease_released: Arc::new(AtomicBool::new(false)),
                ui_descriptors: vec![ui_desc.clone()],
                ui_render_descriptors: vec![render_desc.clone()],
                ui_resources: vec![resource_decl.clone()],
                task_sink: Arc::new(Mutex::new(None)),
                task_emits: Arc::new(AtomicUsize::new(0)),
                tasks: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    };

    let (mut ui_client, s1) = spawn_with_config(config.clone(), factory.clone());
    let _ = ui_client
        .call(
            methods::INITIALIZE,
            json!({
                "protocol_version": loom_protocol::PROTOCOL_VERSION,
                "client_info": { "name": "ui", "version": "0.1" },
                "capabilities": { "extension_ui": { "slots": ["footer"], "modals": true, "rich_ui": true, "resources": true } }
            }),
        )
        .await;
    let session_id = ui_client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (mut non_ui, s2) = spawn_with_config(config, factory);
    let _ = non_ui
        .call(
            methods::INITIALIZE,
            json!({
                "protocol_version": loom_protocol::PROTOCOL_VERSION,
                "client_info": { "name": "headless", "version": "0.1" },
                "capabilities": { "extension_ui": false }
            }),
        )
        .await;

    // UI client opens a pending modal first.
    let _ = ui_client
        .call(
            methods::COMMAND_RUN,
            json!({ "session_id": session_id, "name": "open_modal", "arguments": "" }),
        )
        .await;

    // Non-UI client subscribes: snapshot must omit pending_extension_ui,
    // ui_descriptors, ui_render_descriptors, and ui_resources.
    let non_ui_sub = non_ui
        .call(
            methods::SESSION_SUBSCRIBE,
            json!({ "session_id": session_id }),
        )
        .await;
    assert!(
        non_ui_sub["snapshot"]["pending_extension_ui"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        non_ui_sub["snapshot"]["ui_descriptors"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        non_ui_sub["snapshot"]["ui_render_descriptors"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        non_ui_sub["snapshot"]["ui_resources"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );

    // UI client sees them in its snapshot.
    let ui_load = ui_client
        .call(methods::SESSION_LOAD, json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        ui_load["snapshot"]["pending_extension_ui"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ui_load["snapshot"]["ui_descriptors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Emit show/update/close sequence: UI client receives all three; non-UI receives zero.
    let _ = ui_client
        .call(
            methods::COMMAND_RUN,
            json!({ "session_id": session_id, "name": "show_ui", "arguments": "" }),
        )
        .await;
    let mut ui_methods: Vec<String> = ui_client
        .inbox
        .iter()
        .filter_map(|m| {
            let method = m.get("method").and_then(Value::as_str)?;
            method
                .starts_with("extension/ui/")
                .then(|| method.to_string())
        })
        .collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && ui_methods.len() < 4 {
        let maybe_msg =
            tokio::time::timeout(Duration::from_millis(200), ui_client.read_raw()).await;
        if let Ok(msg) = maybe_msg {
            if let Some(method) = msg.get("method").and_then(Value::as_str)
                && method.starts_with("extension/ui/")
            {
                ui_methods.push(method.to_string());
            }
        } else {
            break;
        }
    }
    assert!(ui_methods.contains(&methods::EXTENSION_UI_SHOW.to_string()));
    assert!(ui_methods.contains(&methods::EXTENSION_UI_UPDATE.to_string()));
    assert!(ui_methods.contains(&methods::EXTENSION_UI_CLOSE.to_string()));

    // Confirm non-UI client received zero extension/ui/* messages.
    let mut leaked_after: Vec<Value> = non_ui
        .inbox
        .iter()
        .filter(|m| {
            m.get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| method.starts_with("extension/ui/"))
        })
        .cloned()
        .collect();
    while let Ok(Some(msg)) =
        tokio::time::timeout(Duration::from_millis(80), non_ui.read_raw_opt()).await
    {
        if msg
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| method.starts_with("extension/ui/"))
        {
            leaked_after.push(msg);
        }
    }
    assert!(
        leaked_after.is_empty(),
        "non-UI client received extension UI notifications: {leaked_after:?}"
    );

    drop(ui_client);
    drop(non_ui);
    let _ = s1.await;
    let _ = s2.await;
}

#[tokio::test]
async fn task_stop_does_not_duplicate_task_updated_when_sink_already_emitted() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let task_emits = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(Mutex::new(vec![TaskDescriptor {
        id: "t-1".to_string(),
        kind: "job".to_string(),
        label: "bg".to_string(),
        state: "running".to_string(),
        exit_code: None,
        error: None,
        timeout_kind: None,
        started_at_ms: Some(1),
        ended_at_ms: None,
        duration_ms: None,
        interactive: false,
        artifact_ref: None,
    }]));

    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_capabilities(loom_app_server::BackendCapabilities {
            tasks: true,
            ..loom_app_server::BackendCapabilities::default()
        });
    let factory: BackendFactory = {
        let store = store.clone();
        let task_emits = task_emits.clone();
        let tasks = tasks.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(DetachBackend {
                session_id: sid,
                store: store.clone(),
                broker: None,
                ui_broker: None,
                turn_started: Arc::new(Notify::new()),
                turn_cancelled: Arc::new(AtomicBool::new(false)),
                turn_completed: Arc::new(AtomicBool::new(false)),
                lease_released: Arc::new(AtomicBool::new(false)),
                ui_descriptors: Vec::new(),
                ui_render_descriptors: Vec::new(),
                ui_resources: Vec::new(),
                task_sink: Arc::new(Mutex::new(None)),
                task_emits: task_emits.clone(),
                tasks: tasks.clone(),
            }))
        })
    };

    let (mut client, server) = spawn_with_config(config, factory);
    client.initialize().await;
    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call(
            methods::TASK_STOP,
            json!({ "session_id": sid, "task_id": "t-1" }),
        )
        .await;
    let mut task_updated_count = client
        .inbox
        .iter()
        .filter(|m| {
            m.get("method").and_then(Value::as_str) == Some(methods::SESSION_EVENT)
                && m["params"]["event"]["type"] == "task_updated"
        })
        .count();
    while let Ok(Some(msg)) =
        tokio::time::timeout(Duration::from_millis(80), client.read_raw_opt()).await
    {
        if msg.get("method").and_then(Value::as_str) == Some(methods::SESSION_EVENT)
            && msg["params"]["event"]["type"] == "task_updated"
        {
            task_updated_count += 1;
        }
    }
    assert_eq!(task_emits.load(Ordering::SeqCst), 1);
    assert_eq!(
        task_updated_count, 1,
        "task/stop must not emit duplicate task_updated when sink already emitted"
    );

    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn unsubscribed_model_list_does_not_overwrite_short_grace_teardown_timer() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let turn_started = Arc::new(Notify::new());
    let lease_released = Arc::new(AtomicBool::new(false));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_detach_policy(SessionDetachPolicy::GracePeriod(Duration::from_millis(120)))
        .with_idle_runtime_ttl(Some(Duration::from_secs(30)));
    let factory: BackendFactory = {
        let store = store.clone();
        let turn_started = turn_started.clone();
        let lease_released = lease_released.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(DetachBackend {
                session_id: sid,
                store: store.clone(),
                broker: None,
                ui_broker: None,
                turn_started: turn_started.clone(),
                turn_cancelled: Arc::new(AtomicBool::new(false)),
                turn_completed: Arc::new(AtomicBool::new(false)),
                lease_released: lease_released.clone(),
                ui_descriptors: Vec::new(),
                ui_render_descriptors: Vec::new(),
                ui_resources: Vec::new(),
                task_sink: Arc::new(Mutex::new(None)),
                task_emits: Arc::new(AtomicUsize::new(0)),
                tasks: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    };

    let (mut c1, s1) = spawn_with_config(config.clone(), factory.clone());
    c1.initialize().await;
    let sid = c1.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = c1
        .call(
            methods::SESSION_PROMPT,
            prompt_params(&sid, "block on approval", "follow_up"),
        )
        .await;
    turn_started.notified().await;
    drop(c1);
    let _ = s1.await;

    // An unsubscribed observer calling `model/list` must NOT replace the 120ms
    // grace teardown timer with a 30s idle reclaim timer.
    let (mut observer, s2) = spawn_with_config(config, factory);
    observer.initialize().await;
    let _ = observer
        .call(methods::MODEL_LIST, json!({ "session_id": sid }))
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !lease_released.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("short grace timer must still tear down runtime despite unsubscribed model/list");
    drop(observer);
    let _ = s2.await;
}

#[tokio::test]
async fn unsubscribed_model_list_preserves_long_grace_period_on_idle_session() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let lease_released = Arc::new(AtomicBool::new(false));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_detach_policy(SessionDetachPolicy::GracePeriod(Duration::from_secs(30)))
        .with_idle_runtime_ttl(Some(Duration::from_millis(60)));
    let factory: BackendFactory = {
        let store = store.clone();
        let lease_released = lease_released.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(DetachBackend {
                session_id: sid,
                store: store.clone(),
                broker: None,
                ui_broker: None,
                turn_started: Arc::new(Notify::new()),
                turn_cancelled: Arc::new(AtomicBool::new(false)),
                turn_completed: Arc::new(AtomicBool::new(false)),
                lease_released: lease_released.clone(),
                ui_descriptors: Vec::new(),
                ui_render_descriptors: Vec::new(),
                ui_resources: Vec::new(),
                task_sink: Arc::new(Mutex::new(None)),
                task_emits: Arc::new(AtomicUsize::new(0)),
                tasks: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    };

    let (mut c1, s1) = spawn_with_config(config.clone(), factory.clone());
    c1.initialize().await;
    let sid = c1.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    drop(c1);
    let _ = s1.await;

    // An unsubscribed observer calling `model/list` must NOT shorten the 30s
    // grace window to the 60ms idle TTL.
    let (mut observer, s2) = spawn_with_config(config, factory);
    observer.initialize().await;
    let _ = observer
        .call(methods::MODEL_LIST, json!({ "session_id": sid }))
        .await;
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert!(
        !lease_released.load(Ordering::SeqCst),
        "long grace period must not be overwritten by short idle reclaim TTL"
    );
    assert!(ownership.get(&sid).await.is_some());
    drop(observer);
    let _ = s2.await;
}
