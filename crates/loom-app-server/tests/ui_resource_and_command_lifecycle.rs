//! Integration tests for UI resource RPC scoping, backend-declared outbound
//! resource messages, command cancellation lifecycle, idle reclaim deferral
//! during active commands, and subscriber liveness checks.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient};
use loom_app_server::{
    BackendFactory, BackendRequest, ExtensionUiBroker, ExtensionUiRequest, ServerConfig,
    SessionBackend, SessionOwnershipRegistry, SteerSink, serve,
};
use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError};
use loom_protocol::methods;
use loom_protocol::results::CommandRunResult;
use loom_protocol::ui::{UiDocument, UiNode};
use loom_protocol::ui_descriptors::{UiResourceDeclaration, UiResourceMessage};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tokio::io::{duplex, split};
use tokio::sync::{Notify, mpsc};

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

struct LifecycleBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    resources: Vec<UiResourceDeclaration>,
    observed_rpc_session_id: Arc<Mutex<Option<String>>>,
    command_started: Arc<Notify>,
    allow_command_finish: Arc<Notify>,
    command_cancelled: Arc<AtomicBool>,
    backend_dropped: Arc<AtomicBool>,
}

impl Drop for LifecycleBackend {
    fn drop(&mut self) {
        self.backend_dropped.store(true, Ordering::SeqCst);
    }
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

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {}

    fn extension_facet(&self) -> Option<&dyn loom_app_server::ExtensionFacet> {
        Some(self)
    }

    fn extension_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ExtensionFacet> {
        Some(self)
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

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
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
impl loom_app_server::UiFacet for LifecycleBackend {
    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.ui_broker = broker;
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        self.resources.clone()
    }
}

#[async_trait]
impl loom_app_server::ExtensionFacet for LifecycleBackend {
    async fn call_extension_rpc(
        &mut self,
        _method: &str,
        params: Value,
    ) -> Result<Value, LoomError> {
        let sid = params
            .get("session_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        *self.observed_rpc_session_id.lock().unwrap() = sid.clone();
        Ok(json!({ "seen_session_id": sid }))
    }
}

#[async_trait]
impl loom_app_server::CommandFacet for LifecycleBackend {
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.run_command_cancellable(_session_id, name, _arguments, CancellationToken::new())
            .await
    }

    async fn run_command_cancellable(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
        cancel: CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        match name {
            "block" => {
                self.command_started.notify_one();
                tokio::select! {
                    _ = cancel.cancelled() => {
                        self.command_cancelled.store(true, Ordering::SeqCst);
                        Err(LoomError::cancel())
                    }
                    _ = self.allow_command_finish.notified() => {
                        Ok(CommandRunResult::display("finished"))
                    }
                }
            }
            "emit_static_resource_msg" => {
                let broker = self.ui_broker.clone().expect("ui broker");
                broker
                    .send_ui_resource_message(
                        "ext-owner",
                        "ui://ext-owner/panel",
                        UiResourceMessage::notification("ui/notifications/refresh", None),
                    )
                    .await?;
                Ok(CommandRunResult::display("sent"))
            }
            "open_modal" => {
                let broker = self.ui_broker.clone().expect("ui broker");
                let _ = broker
                    .show(ExtensionUiRequest {
                        session_id: self.session_id.clone(),
                        extension: "ext-owner".to_string(),
                        generation: 1,
                        document: UiDocument {
                            title: Some("Pending".to_string()),
                            body: vec![UiNode::Text {
                                text: "wait".to_string(),
                                link: None,
                            }],
                            actions: Vec::new(),
                        },
                    })
                    .await?;
                Ok(CommandRunResult::display("shown"))
            }
            _ => Ok(CommandRunResult::display("ok")),
        }
    }
}

fn static_resource() -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: "ui://ext-owner/panel".to_string(),
        extension: "ext-owner".to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: None,
        csp: Default::default(),
        permissions: Vec::new(),
    }
}

fn spawn_server(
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

async fn init_rich_ui_client(client: &mut TestClient) {
    let _ = client
        .call(
            methods::INITIALIZE,
            json!({
                "protocol_version": loom_protocol::PROTOCOL_VERSION,
                "client_info": { "name": "rich-ui", "version": "0.1" },
                "capabilities": {
                    "extension_ui": {
                        "slots": ["footer"],
                        "modals": true,
                        "rich_ui": true,
                        "ui_resources": true
                    }
                }
            }),
        )
        .await;
}

#[tokio::test]
async fn resource_message_overwrites_client_supplied_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let observed = Arc::new(Mutex::new(None));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store.clone());
    let factory: BackendFactory = {
        let store = store.clone();
        let observed = observed.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(LifecycleBackend {
                session_id: sid,
                store: store.clone(),
                ui_broker: None,
                resources: vec![static_resource()],
                observed_rpc_session_id: observed.clone(),
                command_started: Arc::new(Notify::new()),
                allow_command_finish: Arc::new(Notify::new()),
                command_cancelled: Arc::new(AtomicBool::new(false)),
                backend_dropped: Arc::new(AtomicBool::new(false)),
            }))
        })
    };

    let (mut client, server) = spawn_server(config, factory);
    init_rich_ui_client(&mut client).await;
    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = client
        .call(
            methods::EXTENSION_UI_RESOURCE_MESSAGE,
            json!({
                "session_id": sid,
                "uri": "ui://ext-owner/panel",
                "message": {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "ext/ext-owner/state/get",
                    "params": { "session_id": "spoofed-other-session" }
                }
            }),
        )
        .await;
    assert_eq!(res["delivered"], true);
    assert_eq!(observed.lock().unwrap().as_deref(), Some(sid.as_str()));
    assert_eq!(res["response"]["result"]["seen_session_id"], sid);

    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn outbound_resource_message_accepts_backend_declared_static_resource() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store.clone());
    let factory: BackendFactory = {
        let store = store.clone();
        Arc::new(move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(LifecycleBackend {
                session_id: sid,
                store: store.clone(),
                ui_broker: None,
                resources: vec![static_resource()],
                observed_rpc_session_id: Arc::new(Mutex::new(None)),
                command_started: Arc::new(Notify::new()),
                allow_command_finish: Arc::new(Notify::new()),
                command_cancelled: Arc::new(AtomicBool::new(false)),
                backend_dropped: Arc::new(AtomicBool::new(false)),
            }))
        })
    };

    let (mut client, server) = spawn_server(config, factory);
    init_rich_ui_client(&mut client).await;
    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let _ = client
        .call(
            methods::COMMAND_RUN,
            json!({ "session_id": sid, "name": "emit_static_resource_msg", "arguments": "" }),
        )
        .await;

    let mut received = false;
    for msg in &client.inbox {
        if msg.get("method").and_then(Value::as_str) == Some(methods::EXTENSION_UI_RESOURCE_MESSAGE)
            && msg["params"]["uri"] == "ui://ext-owner/panel"
        {
            received = true;
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !received && tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) =
            tokio::time::timeout(Duration::from_millis(100), client.read_raw_opt()).await
            && msg.get("method").and_then(Value::as_str)
                == Some(methods::EXTENSION_UI_RESOURCE_MESSAGE)
            && msg["params"]["uri"] == "ui://ext-owner/panel"
        {
            received = true;
        }
    }
    assert!(
        received,
        "client must receive outbound resource message for backend-declared resource"
    );

    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn idle_reclaim_defers_during_active_command_and_delete_cancels_command() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let sid = store.create().unwrap().id;
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let command_started = Arc::new(Notify::new());
    let allow_command_finish = Arc::new(Notify::new());
    let command_cancelled = Arc::new(AtomicBool::new(false));
    let backend_dropped = Arc::new(AtomicBool::new(false));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()))
        .with_store(store.clone())
        .with_ownership(ownership.clone())
        .with_idle_runtime_ttl(Some(Duration::from_millis(70)));
    let factory: BackendFactory = {
        let store = store.clone();
        let command_started = command_started.clone();
        let allow_command_finish = allow_command_finish.clone();
        let command_cancelled = command_cancelled.clone();
        let backend_dropped = backend_dropped.clone();
        Arc::new(move |_req: BackendRequest| {
            Ok(Box::new(LifecycleBackend {
                session_id: sid.clone(),
                store: store.clone(),
                ui_broker: None,
                resources: Vec::new(),
                observed_rpc_session_id: Arc::new(Mutex::new(None)),
                command_started: command_started.clone(),
                allow_command_finish: allow_command_finish.clone(),
                command_cancelled: command_cancelled.clone(),
                backend_dropped: backend_dropped.clone(),
            }))
        })
    };

    let (mut cmd_client, s1) = spawn_server(config.clone(), factory.clone());
    cmd_client.initialize().await;
    let target_sid = store.list().unwrap()[0].id.clone();
    let cmd_req_id = cmd_client
        .request_id(
            methods::COMMAND_RUN,
            json!({ "session_id": target_sid, "name": "block", "arguments": "" }),
        )
        .await;
    command_started.notified().await;

    // Wait longer than the 70ms idle TTL while command/run is active.
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert!(
        !command_cancelled.load(Ordering::SeqCst),
        "idle reclaim must defer while command/run is active"
    );
    assert!(!backend_dropped.load(Ordering::SeqCst));

    // Deleting the session cancels the active command cleanly.
    let (mut deleter, s2) = spawn_server(config, factory);
    deleter.initialize().await;
    let del = deleter
        .call(methods::SESSION_DELETE, json!({ "session_id": target_sid }))
        .await;
    assert_eq!(del["deleted"], true);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !command_cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session/delete must cancel active command/run");
    let _ = cmd_client.wait_response(cmd_req_id).await;

    drop(cmd_client);
    drop(deleter);
    let _ = s1.await;
    let _ = s2.await;
}

#[tokio::test]
async fn has_other_subscribers_ignores_cancelled_and_closed_entries() {
    let ownership = SessionOwnershipRegistry::new();
    let (tx_live, _rx_live) = mpsc::channel(4);
    let live_cancel = CancellationToken::new();
    let sub_a = ownership.add_subscriber("s1", tx_live, live_cancel);

    let (tx_cancelled, _rx_cancelled) = mpsc::channel(4);
    let dead_cancel = CancellationToken::new();
    dead_cancel.cancel();
    let _sub_cancelled = ownership.add_subscriber("s1", tx_cancelled, dead_cancel);

    let (tx_closed, rx_closed) = mpsc::channel(4);
    drop(rx_closed);
    let _sub_closed = ownership.add_subscriber("s1", tx_closed, CancellationToken::new());

    assert!(!ownership.has_other_subscribers("s1", Some(sub_a)));
}
