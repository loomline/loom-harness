use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::extension_ui::ExtensionUiRequest;
use loom_app_server::facets::{ExtensionFacet, REASON_METHOD_NOT_FOUND, method_not_found_error};
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, ExtensionUiBroker, ServerConfig,
    SessionBackend, SteerSink, serve,
};
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PermissionBroker,
};
use loom_protocol::ui_descriptors::{
    REASON_UI_UNSUPPORTED, UiCspPolicy, UiDescriptor, UiRenderDescriptor, UiResourceDeclaration,
    UiSlot,
};
use loom_protocol::{
    ExtensionStateSnapshot, SessionEvent, SessionEventParams, SessionInfo, UiDocument, UiNode,
    read_frame, write_frame,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader, DuplexStream};

struct NullSteer;
impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

#[derive(Default)]
struct SharedState {
    list_extensions_calls: AtomicUsize,
    set_ui_broker_calls: AtomicUsize,
    set_wake_notifier_calls: AtomicUsize,
    notify_settled_calls: AtomicUsize,
    session_idle: AtomicBool,
    ui_broker: Mutex<Option<Arc<dyn ExtensionUiBroker>>>,
    info: Mutex<SessionInfo>,
    extension_updates: Mutex<Vec<ExtensionStateSnapshot>>,
    ui_updates: Mutex<Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)>>,
    ui_descriptors: Mutex<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)>,
    ui_resources: Mutex<Vec<UiResourceDeclaration>>,
    next_ui_command: Mutex<Option<PendingUiAction>>,
    last_rpc: Mutex<Option<(String, Value)>>,
    use_facet: AtomicBool,
}

impl SharedState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            session_idle: AtomicBool::new(true),
            ..Default::default()
        })
    }
}

enum PendingUiAction {
    Show(UiDocument),
    Declare(UiResourceDeclaration),
    Withdraw(String),
}

struct TestFacet {
    shared: Arc<SharedState>,
}

#[async_trait]
impl ExtensionFacet for TestFacet {
    async fn call_extension_rpc(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, LoomError> {
        *self.shared.last_rpc.lock().unwrap() = Some((method.to_string(), params.clone()));
        if method == "ext/facet/echo" {
            return Ok(json!({ "via": "facet", "params": params }));
        }
        Err(method_not_found_error(method))
    }
}

struct TestBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    shared: Arc<SharedState>,
    facet: TestFacet,
}

#[async_trait]
impl SessionBackend for TestBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.shared.info.lock().unwrap().model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn set_wake_notifier(&mut self, _notifier: Arc<dyn Fn() + Send + Sync>) {
        self.shared
            .set_wake_notifier_calls
            .fetch_add(1, Ordering::SeqCst);
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    fn session_info(&self) -> SessionInfo {
        self.shared.info.lock().unwrap().clone()
    }

    fn is_session_idle(&self) -> bool {
        self.shared.session_idle.load(Ordering::SeqCst)
    }

    async fn notify_settled(&mut self, _reason: Option<AgentEndReason>, _error: Option<LoomError>) {
        self.shared
            .notify_settled_calls
            .fetch_add(1, Ordering::SeqCst);
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
        if self.shared.use_facet.load(Ordering::SeqCst) {
            Some(&self.facet)
        } else {
            Some(self)
        }
    }

    fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
        if self.shared.use_facet.load(Ordering::SeqCst) {
            Some(&mut self.facet)
        } else {
            Some(self)
        }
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

    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }
}

#[async_trait]
impl ExtensionFacet for TestBackend {
    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        std::mem::take(&mut *self.shared.extension_updates.lock().unwrap())
    }

    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<loom_protocol::results::ExtensionInfo>), LoomError> {
        self.shared
            .list_extensions_calls
            .fetch_add(1, Ordering::SeqCst);
        Ok((1, Vec::new()))
    }

    fn reload_extensions(&mut self) -> bool {
        true
    }

    async fn call_extension_rpc(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, LoomError> {
        *self.shared.last_rpc.lock().unwrap() = Some((method.to_string(), params.clone()));
        if method == "ext/demo/ping" {
            return Ok(json!({ "pong": true, "params": params }));
        }
        Err(method_not_found_error(method))
    }
}

#[async_trait]
impl loom_app_server::UiFacet for TestBackend {
    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.shared
            .set_ui_broker_calls
            .fetch_add(1, Ordering::SeqCst);
        *self.shared.ui_broker.lock().unwrap() = broker;
    }

    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        self.shared.ui_descriptors.lock().unwrap().clone()
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        self.shared.ui_updates.lock().unwrap().take()
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        self.shared.ui_resources.lock().unwrap().clone()
    }
}

#[async_trait]
impl loom_app_server::CommandFacet for TestBackend {
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<loom_protocol::results::CommandRunResult, LoomError> {
        let output = match name {
            "ui" => {
                let action = self
                    .shared
                    .next_ui_command
                    .lock()
                    .unwrap()
                    .take()
                    .expect("pending ui action");
                let broker = self
                    .shared
                    .ui_broker
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("ui broker");
                match action {
                    PendingUiAction::Show(document) => {
                        let handle = broker
                            .show(ExtensionUiRequest {
                                session_id: self.session_id.clone(),
                                extension: "ext".to_string(),
                                generation: 1,
                                document,
                            })
                            .await?;
                        format!("shown {}", handle.request_id)
                    }
                    PendingUiAction::Declare(declaration) => {
                        let uri = declaration.uri.clone();
                        broker.declare_ui_resource(declaration).await?;
                        format!("declared {uri}")
                    }
                    PendingUiAction::Withdraw(uri) => {
                        broker.withdraw_ui_resource(&uri).await?;
                        format!("withdrawn {uri}")
                    }
                }
            }
            "mutate" => {
                let mut info = self.shared.info.lock().unwrap();
                info.model = Some("updated-model".to_string());
                info.permission_mode = Some("plan".to_string());
                "mutated".to_string()
            }
            _ => "ok".to_string(),
        };
        Ok(loom_protocol::results::CommandRunResult::display(output))
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for TestBackend {
    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.shared.info.lock().unwrap().model = Some(model.to_string());
        Ok(())
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        self.shared.info.lock().unwrap().permission_mode = Some(mode.to_string());
        Ok(())
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        self.shared.info.lock().unwrap().thinking_level = Some(level.to_string());
        Ok(())
    }

    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.store
            .set_leaf(&self.session_id, &entry_id.to_string())?;
        Ok(None)
    }
}

struct WireClient {
    reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    writer: tokio::io::WriteHalf<DuplexStream>,
    next_id: i64,
    notifications: Vec<Value>,
}

impl WireClient {
    fn new(stream: DuplexStream) -> Self {
        let (r, w) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
            notifications: Vec::new(),
        }
    }

    async fn send_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        write_frame(&mut self.writer, &serde_json::to_string(&payload).unwrap())
            .await
            .unwrap();
        id
    }

    async fn read_message(&mut self) -> Value {
        let frame = read_frame(&mut self.reader, 1024 * 1024)
            .await
            .unwrap()
            .expect("frame");
        serde_json::from_slice(&frame).unwrap()
    }

    async fn call_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        loop {
            let msg = self.read_message().await;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
            self.notifications.push(msg);
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let msg = self.call_raw(method, params).await;
        assert!(msg.get("error").is_none(), "unexpected error: {msg}");
        msg["result"].clone()
    }

    async fn call_err(&mut self, method: &str, params: Value) -> Value {
        let msg = self.call_raw(method, params).await;
        assert!(msg.get("error").is_some(), "expected error, got: {msg}");
        msg["error"].clone()
    }

    async fn init(&mut self, capabilities: Option<Value>) -> Value {
        let mut params = json!({
            "client_info": {"name": "phase4-test", "version": "0.1.0"},
            "protocol_version": 1
        });
        if let Some(caps) = capabilities {
            params["capabilities"] = caps;
        }
        self.call("initialize", params).await
    }

    async fn create_session(&mut self) -> String {
        self.call("session/create", json!({})).await["session_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn drain_events(&mut self, timeout: Duration) -> Vec<SessionEventParams> {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, read_frame(&mut self.reader, 1024 * 1024)).await {
                Ok(Ok(Some(frame))) => {
                    let msg: Value = serde_json::from_slice(&frame).unwrap();
                    self.notifications.push(msg);
                }
                _ => break,
            }
        }
        self.take_session_events()
    }

    fn take_session_events(&mut self) -> Vec<SessionEventParams> {
        let mut out = Vec::new();
        let mut remaining = Vec::new();
        for msg in self.notifications.drain(..) {
            if msg.get("method").and_then(Value::as_str) == Some("session/event") {
                out.push(serde_json::from_value(msg["params"].clone()).unwrap());
            } else {
                remaining.push(msg);
            }
        }
        self.notifications = remaining;
        out
    }
}

fn spawn(
    capabilities: BackendCapabilities,
    shared: Arc<SharedState>,
) -> (
    WireClient,
    Arc<dyn SessionStore>,
    tempfile::TempDir,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let blob_store = Arc::new(FileBlobStore::for_dir(dir.path().join("blobs")));
    let config = ServerConfig::new(blob_store)
        .with_store(store.clone())
        .with_capabilities(capabilities);
    let factory_store = store.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = match request.session_id {
            Some(id) => id,
            None => factory_store.create()?.id,
        };
        let facet = TestFacet {
            shared: shared.clone(),
        };
        Ok(Box::new(TestBackend {
            session_id: id,
            store: factory_store.clone(),
            shared: shared.clone(),
            facet,
        }))
    });
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (sr, sw): (
        Box<dyn AsyncRead + Unpin + Send>,
        Box<dyn AsyncWrite + Unpin + Send>,
    ) = {
        let (r, w) = tokio::io::split(server_stream);
        (Box::new(r), Box::new(w))
    };
    let handle = tokio::spawn(async move {
        let _ = serve(sr, sw, config, factory).await;
    });
    (WireClient::new(client_stream), store, dir, handle)
}

fn sample_descriptor(id: &str, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: "ext".to_string(),
        id: id.to_string(),
        slot: UiSlot::Status,
        text: text.to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

fn sample_resource(path: &str) -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: format!("ui://ext/{path}"),
        extension: "ext".to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: Some(json!({"ok": true})),
        csp: UiCspPolicy::default(),
        permissions: Vec::new(),
    }
}

fn sample_state(key: &str, rev: u64) -> ExtensionStateSnapshot {
    ExtensionStateSnapshot {
        extension: "ext".to_string(),
        key: key.to_string(),
        revision: rev,
        value: json!({ "rev": rev }),
        status: None,
    }
}

fn sample_doc() -> UiDocument {
    UiDocument {
        title: Some("Confirm".to_string()),
        body: vec![UiNode::Text {
            text: "Proceed?".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    }
}

#[tokio::test]
async fn initialize_intersects_client_ui_capabilities_with_server_flags() {
    // Server disables ui_rich_documents -> ui_resources remains available when
    // enabled independently, while interactive modals (without modals: true)
    // fail closed because rich_ui is cleared.
    let shared = SharedState::new();
    let caps = BackendCapabilities {
        ui_rich_documents: false,
        ui_resources: true,
        ..Default::default()
    };
    let (mut client, _store, _dir, _handle) = spawn(caps, shared.clone());
    client
        .init(Some(json!({
            "extension_ui": {
                "slots": ["status"],
                "rich_ui": true,
                "ui_resources": true
            }
        })))
        .await;
    let session_id = client.create_session().await;
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Declare(sample_resource("a")));
    let declared = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(declared["output"], "declared ui://ext/a");
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Show(sample_doc()));
    let err = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(err["data"]["details"]["reason"], "extension_ui_unsupported");

    // Server disables ui_resources only -> declare_resource fails closed, modal via rich_ui still works.
    let shared = SharedState::new();
    let caps = BackendCapabilities {
        ui_rich_documents: true,
        ui_resources: false,
        ..Default::default()
    };
    let (mut client, _store, _dir, _handle) = spawn(caps, shared.clone());
    client
        .init(Some(json!({
            "extension_ui": {
                "slots": ["status"],
                "rich_ui": true,
                "ui_resources": true
            }
        })))
        .await;
    let session_id = client.create_session().await;
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Declare(sample_resource("b")));
    let err = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(err["data"]["details"]["reason"], REASON_UI_UNSUPPORTED);

    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Show(sample_doc()));
    let shown = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert!(shown["output"].as_str().unwrap().starts_with("shown "));
}

#[tokio::test]
async fn passive_slot_client_rejects_modal_show_while_legacy_and_rich_allow() {
    // Passive slots only: modal show fails closed.
    let shared = SharedState::new();
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client
        .init(Some(json!({
            "extension_ui": { "slots": ["status"] }
        })))
        .await;
    let session_id = client.create_session().await;
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Show(sample_doc()));
    let err = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(
        err["data"]["details"]["reason"],
        loom_app_server::REASON_EXTENSION_UI_UNSUPPORTED
    );

    // Legacy boolean extension_ui: true allows modal show.
    let shared = SharedState::new();
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client.init(Some(json!({ "extension_ui": true }))).await;
    let session_id = client.create_session().await;
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Show(sample_doc()));
    let res = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert!(res["output"].as_str().unwrap().starts_with("shown "));

    // rich_ui: true allows modal show.
    let shared = SharedState::new();
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client
        .init(Some(json!({ "extension_ui": { "rich_ui": true } })))
        .await;
    let session_id = client.create_session().await;
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Show(sample_doc()));
    let res = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert!(res["output"].as_str().unwrap().starts_with("shown "));
}

#[tokio::test]
async fn disabled_extensions_and_ui_skip_brokers_listing_and_wake_task() {
    // extensions = false: no list_extensions, no ui broker; wake listener
    // remains active so background tasks and subagents can still wake.
    let shared = SharedState::new();
    let caps = BackendCapabilities {
        extensions: false,
        ..Default::default()
    };
    let (mut client, _store, _dir, _handle) = spawn(caps, shared.clone());
    client.init(Some(json!({ "extension_ui": true }))).await;
    let _session_id = client.create_session().await;
    assert_eq!(shared.list_extensions_calls.load(Ordering::SeqCst), 0);
    assert_eq!(shared.set_ui_broker_calls.load(Ordering::SeqCst), 0);
    assert_eq!(shared.set_wake_notifier_calls.load(Ordering::SeqCst), 1);

    // extensions = true, ui_descriptors = false: list_extensions + wake notifier run,
    // but no ui broker or UI descriptors/resources.
    let shared = SharedState::new();
    *shared.ui_descriptors.lock().unwrap() = (vec![sample_descriptor("s1", "hi")], Vec::new());
    *shared.ui_resources.lock().unwrap() = vec![sample_resource("panel")];
    let caps = BackendCapabilities {
        extensions: true,
        ui_descriptors: false,
        ..Default::default()
    };
    let (mut client, _store, _dir, _handle) = spawn(caps, shared.clone());
    client
        .init(Some(json!({
            "extension_ui": { "slots": ["status"], "rich_ui": true, "ui_resources": true }
        })))
        .await;
    let session_id = client.create_session().await;
    assert_eq!(shared.list_extensions_calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.set_ui_broker_calls.load(Ordering::SeqCst), 0);
    assert_eq!(shared.set_wake_notifier_calls.load(Ordering::SeqCst), 1);
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert!(loaded["snapshot"].get("ui_descriptors").is_none());
    assert!(loaded["snapshot"].get("ui_resources").is_none());
}

#[tokio::test]
async fn command_run_refreshes_info_extension_state_and_ui_descriptors() {
    let shared = SharedState::new();
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client
        .init(Some(json!({ "extension_ui": { "slots": ["status"] } })))
        .await;
    let session_id = client.create_session().await;
    shared
        .extension_updates
        .lock()
        .unwrap()
        .push(sample_state("k1", 1));
    *shared.ui_updates.lock().unwrap() = Some((vec![sample_descriptor("d1", "after")], Vec::new()));

    let res = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mutate"}),
        )
        .await;
    assert_eq!(res["output"], "mutated");

    let events = client.drain_events(Duration::from_millis(150)).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::ExtensionState { key, .. } if key == "k1")),
        "expected extension_state event: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::UiDescriptors { descriptors, .. } if descriptors.len() == 1)),
        "expected ui_descriptors event: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::StateChanged { info } if info.model.as_deref() == Some("updated-model"))),
        "expected state_changed event: {events:?}"
    );
}

#[tokio::test]
async fn ui_resources_emit_live_events_and_refresh_on_extension_reload() {
    let shared = SharedState::new();
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client
        .init(Some(json!({
            "extension_ui": {
                "slots": ["status"],
                "rich_ui": true,
                "ui_resources": true
            }
        })))
        .await;
    let session_id = client.create_session().await;

    let res = sample_resource("live");
    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Declare(res.clone()));
    client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    let events = client.drain_events(Duration::from_millis(150)).await;
    assert!(
        events.iter().any(|e| matches!(
            &e.event,
            SessionEvent::UiResources { ui_resources } if ui_resources == std::slice::from_ref(&res)
        )),
        "expected UiResources declare event: {events:?}"
    );

    *shared.next_ui_command.lock().unwrap() = Some(PendingUiAction::Withdraw(res.uri.clone()));
    client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    let events = client.drain_events(Duration::from_millis(150)).await;
    assert!(
        events.iter().any(|e| matches!(
            &e.event,
            SessionEvent::UiResources { ui_resources } if ui_resources.is_empty()
        )),
        "expected UiResources withdraw event: {events:?}"
    );

    let reloaded_res = sample_resource("reloaded");
    *shared.ui_resources.lock().unwrap() = vec![reloaded_res.clone()];
    shared
        .extension_updates
        .lock()
        .unwrap()
        .push(sample_state("reload_state", 2));
    *shared.ui_updates.lock().unwrap() =
        Some((vec![sample_descriptor("rd", "reloaded")], Vec::new()));
    client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    let events = client.drain_events(Duration::from_millis(150)).await;
    assert!(
        events.iter().any(|e| matches!(
            &e.event,
            SessionEvent::UiResources { ui_resources } if ui_resources == std::slice::from_ref(&reloaded_res)
        )),
        "expected UiResources event on reload: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::ExtensionState { key, .. } if key == "reload_state")),
        "expected extension_state event on reload: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::UiDescriptors { descriptors, .. } if descriptors.len() == 1)),
        "expected ui_descriptors event on reload: {events:?}"
    );
}

#[tokio::test]
async fn control_handlers_drain_extension_state_and_ui_descriptors() {
    let shared = SharedState::new();
    let (mut client, store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client
        .init(Some(json!({ "extension_ui": { "slots": ["status"] } })))
        .await;
    let session_id = client.create_session().await;
    let entry_id = store
        .append(
            &session_id,
            EntryKind::Custom {
                data: json!({"ok": true}),
                namespace: Some("test".to_string()),
            },
        )
        .unwrap()
        .id;

    let cases = vec![
        (
            "session/set_model",
            json!({"session_id": session_id, "model": "m2"}),
        ),
        (
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "accept-edits"}),
        ),
        (
            "session/set_thinking",
            json!({"session_id": session_id, "level": "high"}),
        ),
        (
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": entry_id, "summarize": false}),
        ),
        ("session/fork", json!({"session_id": session_id})),
    ];

    for (idx, (method, params)) in cases.into_iter().enumerate() {
        let key = format!("ctrl-{idx}");
        let desc_id = format!("desc-{idx}");
        shared
            .extension_updates
            .lock()
            .unwrap()
            .push(sample_state(&key, idx as u64 + 1));
        *shared.ui_updates.lock().unwrap() =
            Some((vec![sample_descriptor(&desc_id, method)], Vec::new()));
        client.call(method, params).await;
        let events = client.drain_events(Duration::from_millis(100)).await;
        assert!(
            events.iter().any(
                |e| matches!(&e.event, SessionEvent::ExtensionState { key: k, .. } if k == &key)
            ),
            "{method} must emit ExtensionState: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.event,
                SessionEvent::UiDescriptors { descriptors, .. }
                    if descriptors.iter().any(|d| d.id == desc_id)
            )),
            "{method} must emit UiDescriptors: {events:?}"
        );
    }
}

#[tokio::test]
async fn backend_is_session_idle_false_suppresses_notify_settled() {
    let shared = SharedState::new();
    shared.session_idle.store(false, Ordering::SeqCst);
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client.init(None).await;
    let session_id = client.create_session().await;

    client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "hi"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let events = client.drain_events(Duration::from_millis(200)).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, SessionEvent::AgentEnd { .. })),
        "turn should finish: {events:?}"
    );
    assert_eq!(shared.notify_settled_calls.load(Ordering::SeqCst), 0);

    shared.session_idle.store(true, Ordering::SeqCst);
    client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "hi2"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let events = client.drain_events(Duration::from_millis(200)).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, SessionEvent::AgentEnd { .. })),
        "second turn should finish: {events:?}"
    );
    assert_eq!(shared.notify_settled_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dynamic_extension_rpc_dispatches_and_fails_closed_when_disabled() {
    let shared = SharedState::new();
    let (mut client, _store, _dir, _handle) = spawn(BackendCapabilities::default(), shared.clone());
    client.init(None).await;
    let session_id = client.create_session().await;

    let res = client
        .call(
            "ext/demo/ping",
            json!({"session_id": session_id, "value": 42}),
        )
        .await;
    assert_eq!(res["pong"], true);
    assert_eq!(res["params"]["value"], 42);

    // Unknown method maps to JSON-RPC METHOD_NOT_FOUND (-32601).
    let err = client
        .call_err("ext/demo/missing", json!({"session_id": session_id}))
        .await;
    assert_eq!(err["code"], -32601);
    assert_eq!(err["data"]["details"]["reason"], REASON_METHOD_NOT_FOUND);

    // Missing session_id fails with INVALID_PARAMS (-32602).
    let err = client.call_err("ext/demo/ping", json!({})).await;
    assert_eq!(err["code"], -32602);

    // Dispatches through ExtensionFacet when provided.
    shared.use_facet.store(true, Ordering::SeqCst);
    let res = client
        .call(
            "ext/facet/echo",
            json!({"session_id": session_id, "msg": "hi"}),
        )
        .await;
    assert_eq!(res["via"], "facet");
    assert_eq!(res["params"]["msg"], "hi");

    // Disabled extensions fail closed.
    let shared = SharedState::new();
    let caps = BackendCapabilities {
        extensions: false,
        ..Default::default()
    };
    let (mut client, _store, _dir, _handle) = spawn(caps, shared);
    client.init(None).await;
    let session_id = client.create_session().await;
    let err = client
        .call_err("ext/demo/ping", json!({"session_id": session_id}))
        .await;
    assert_eq!(err["code"], -32601);
}
