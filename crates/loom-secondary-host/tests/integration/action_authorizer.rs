//! Harness-only secondary host proof that non-tool privileged commands and
//! custom extension RPCs can be gated (via `PolicyPrivilegedActionAuthorizer`),
//! replaced (custom `ActionAuthorizer`), or disabled without
//! `loom-coding-agent`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ActionAuthorizer, BackendCapabilities, BackendFactory, BackendRequest, PrivilegedAction,
    PrivilegedActionKind, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker, PermissionDecision, PermissionMode, UserInputBroker,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_protocol::jsonrpc::{Incoming, Request, RequestId};
use loom_protocol::results::{CommandInfo, CommandRunResult};
use loom_protocol::ui_descriptors::UiResourceDeclaration;
use loom_protocol::{SessionInfo, SessionUsageSummary};
use loom_runtime::PolicyPrivilegedActionAuthorizer;
use loom_session::SessionStore;
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

struct StubBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    executed: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SessionBackend for StubBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        Some("stub-model".to_string())
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
    fn set_user_input_broker(&mut self, _broker: Option<Arc<dyn UserInputBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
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
    fn session_info(&self) -> SessionInfo {
        SessionInfo::default()
    }
    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        None
    }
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
}

#[async_trait]
impl loom_app_server::CommandFacet for StubBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(vec![])
    }
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.executed.lock().unwrap().push(format!("cmd:{name}"));
        Ok(CommandRunResult::display(format!("ok:{name}")))
    }
}

#[async_trait]
impl loom_app_server::ExtensionFacet for StubBackend {
    async fn call_extension_rpc(
        &mut self,
        method: &str,
        _params: Value,
    ) -> Result<Value, LoomError> {
        self.executed.lock().unwrap().push(format!("rpc:{method}"));
        Ok(json!({ "ok": true, "method": method }))
    }
}

#[async_trait]
impl loom_app_server::UiFacet for StubBackend {
    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        vec![UiResourceDeclaration {
            uri: "ui://demo/panel".to_string(),
            extension: "demo".to_string(),
            title: Some("Demo".to_string()),
            fallback_text: "fallback".to_string(),
            structured_content: None,
            csp: Default::default(),
            permissions: Vec::new(),
        }]
    }
}

async fn call_rpc(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    let req = Request::new(RequestId::Number(id), method).with_params(params);
    let line = format!("{}\n", serde_json::to_string(&req).unwrap());
    writer.write_all(line.as_bytes()).await.unwrap();
    loop {
        let mut buf = String::new();
        reader.read_line(&mut buf).await.unwrap();
        let parsed = loom_protocol::parse_incoming(buf.trim());
        if let Incoming::Response(resp) = parsed
            && resp.id() == &RequestId::Number(id)
        {
            return serde_json::to_value(resp).unwrap();
        }
    }
}

fn spawn_with_config(
    config: ServerConfig,
    store: Arc<dyn SessionStore>,
    executed: Arc<Mutex<Vec<String>>>,
) -> (
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::task::JoinHandle<()>,
) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (client_read, client_write) = tokio::io::split(client_io);
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = match req.session_id {
            Some(id) => id,
            None => store.create()?.id,
        };
        Ok(Box::new(StubBackend {
            session_id,
            store: store.clone(),
            executed: executed.clone(),
        }))
    });
    let task = tokio::spawn(async move {
        let _ = serve(server_read, server_write, config, factory).await;
    });
    (client_write, BufReader::new(client_read), task)
}

#[tokio::test]
async fn secondary_host_can_enable_replace_and_disable_action_authorizer() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let executed = Arc::new(Mutex::new(Vec::new()));

    // 1. Enable via PolicyPrivilegedActionAuthorizer.
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DONT_ASK),
        vec![
            PermissionRule::new("command:safe_cmd", PermissionDecision::allow()),
            PermissionRule::new("rpc:ext/demo/allowed", PermissionDecision::allow()),
            PermissionRule::new("rpc:ext/demo/secret", PermissionDecision::deny("blocked")),
        ],
    );
    let authorizer = Arc::new(PolicyPrivilegedActionAuthorizer::new(
        Arc::new(engine),
        PermissionMode::new(PermissionMode::DONT_ASK),
    ));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::new()))
        .with_store(store.clone())
        .with_capabilities(BackendCapabilities::default())
        .with_action_authorizer(authorizer.clone());
    let (mut w, mut r, _task) = spawn_with_config(config, store.clone(), executed.clone());
    call_rpc(
        &mut w,
        &mut r,
        1,
        "initialize",
        json!({ "protocol_version": 1, "client_info": { "name": "sec", "version": "0.1" } }),
    )
    .await;
    let created = call_rpc(&mut w, &mut r, 2, "session/create", json!({})).await;
    let sid = created["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let ok_cmd = call_rpc(
        &mut w,
        &mut r,
        3,
        "command/run",
        json!({ "session_id": sid, "name": "safe_cmd", "arguments": "" }),
    )
    .await;
    assert_eq!(ok_cmd["result"]["output"], json!("ok:safe_cmd"));

    let denied_cmd = call_rpc(
        &mut w,
        &mut r,
        4,
        "command/run",
        json!({ "session_id": sid, "name": "danger_cmd", "arguments": "--force" }),
    )
    .await;
    assert_eq!(denied_cmd["error"]["data"]["kind"], json!("permission"));

    let ok_rpc = call_rpc(
        &mut w,
        &mut r,
        5,
        "ext/demo/allowed",
        json!({ "session_id": sid }),
    )
    .await;
    assert_eq!(ok_rpc["result"]["ok"], json!(true));

    let denied_rpc = call_rpc(
        &mut w,
        &mut r,
        6,
        "ext/demo/secret",
        json!({ "session_id": sid }),
    )
    .await;
    assert_eq!(denied_rpc["error"]["data"]["kind"], json!("permission"));

    // ui:// resource message routing must also pass through the authorizer.
    let denied_ui_rpc = call_rpc(
        &mut w,
        &mut r,
        7,
        "extension/ui/resource_message",
        json!({
            "session_id": sid,
            "uri": "ui://demo/panel",
            "message": { "jsonrpc": "2.0", "id": 1, "method": "ext/demo/secret", "params": {} }
        }),
    )
    .await;
    assert_eq!(
        denied_ui_rpc["error"]["data"]["kind"],
        json!("permission"),
        "unexpected ui rpc response: {denied_ui_rpc}"
    );
    assert_eq!(
        *executed.lock().unwrap(),
        vec!["cmd:safe_cmd", "rpc:ext/demo/allowed"]
    );

    // 2. Replace with a custom ActionAuthorizer.
    struct DenyAllCustom {
        seen: Arc<Mutex<Vec<PrivilegedActionKind>>>,
    }
    impl ActionAuthorizer for DenyAllCustom {
        fn authorize(&self, action: &PrivilegedAction) -> Result<(), LoomError> {
            self.seen.lock().unwrap().push(action.kind);
            Err(LoomError::new(ErrorKind::Permission, "custom deny"))
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let custom_cfg = ServerConfig::new(Arc::new(MemoryBlobStore::new()))
        .with_store(store.clone())
        .with_action_authorizer(Arc::new(DenyAllCustom { seen: seen.clone() }));
    let (mut w2, mut r2, _task2) = spawn_with_config(custom_cfg, store.clone(), executed.clone());
    call_rpc(
        &mut w2,
        &mut r2,
        1,
        "initialize",
        json!({ "protocol_version": 1, "client_info": { "name": "sec", "version": "0.1" } }),
    )
    .await;
    let res = call_rpc(
        &mut w2,
        &mut r2,
        2,
        "command/run",
        json!({ "session_id": sid, "name": "safe_cmd", "arguments": "" }),
    )
    .await;
    assert_eq!(res["error"]["data"]["kind"], json!("permission"));
    assert!(
        res["error"]["message"]
            .as_str()
            .unwrap()
            .contains("custom deny")
    );
    assert_eq!(*seen.lock().unwrap(), vec![PrivilegedActionKind::Command]);

    // 3. Disable authorizer completely (pass-through).
    let open_cfg = ServerConfig::new(Arc::new(MemoryBlobStore::new()))
        .with_store(store.clone())
        .with_action_authorizer(authorizer)
        .without_action_authorizer();
    let (mut w3, mut r3, _task3) = spawn_with_config(open_cfg, store, executed.clone());
    call_rpc(
        &mut w3,
        &mut r3,
        1,
        "initialize",
        json!({ "protocol_version": 1, "client_info": { "name": "sec", "version": "0.1" } }),
    )
    .await;
    let allowed = call_rpc(
        &mut w3,
        &mut r3,
        2,
        "command/run",
        json!({ "session_id": sid, "name": "danger_cmd", "arguments": "" }),
    )
    .await;
    assert_eq!(allowed["result"]["output"], json!("ok:danger_cmd"));
}
