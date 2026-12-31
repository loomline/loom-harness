//! Harness-only secondary host proof that a minimal `SessionBackend` returning
//! `None` for all optional facets (`ExtensionFacet`, `CommandFacet`, `UiFacet`,
//! `ControlFacet`) can serve full turns over `loom-app-server` while disabled
//! facet RPCs fail closed with structured unsupported errors.

use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, REASON_METHOD_NOT_FOUND, REASON_UNSUPPORTED_FACET,
    ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message, PermissionBroker,
};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RequestId};
use loom_session::{EntryKind, SessionStore};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

/// Minimal backend implementing only the required core `SessionBackend` methods.
/// All optional facets (`extension_facet`, `command_facet`, `ui_facet`,
/// `control_facet`) inherit their default `None`.
struct MinimalBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
}

#[async_trait]
impl SessionBackend for MinimalBackend {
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

    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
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
        let reply = Message::assistant_text("minimal-ok");
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: reply.clone(),
            },
        )?;
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        on_event(&AgentEvent::MessageStart {
            message: reply.clone(),
        });
        on_event(&AgentEvent::MessageEnd { message: reply });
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

async fn send_rpc(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    notifications: &mut Vec<Value>,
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
        let value: Value = serde_json::from_str(buf.trim()).expect("valid json-rpc frame");
        if value.get("id") == Some(&json!(id)) {
            return value;
        }
        notifications.push(value);
    }
}

async fn next_notification(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    notifications: &mut Vec<Value>,
) -> Value {
    if !notifications.is_empty() {
        return notifications.remove(0);
    }
    let mut buf = String::new();
    reader.read_line(&mut buf).await.unwrap();
    serde_json::from_str(buf.trim()).expect("valid notification frame")
}

#[tokio::test]
async fn minimal_backend_runs_full_turn_and_fails_closed_on_disabled_facets() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::default());
    let factory_store = Arc::clone(&store);
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let session_id = match request.session_id {
            Some(id) => {
                factory_store.load(&id)?;
                id
            }
            None => factory_store.create()?.id,
        };
        Ok(Box::new(MinimalBackend {
            session_id,
            store: Arc::clone(&factory_store),
        }))
    });

    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server = tokio::spawn(serve(server_read, server_write, config, factory));

    let (client_read, mut writer) = tokio::io::split(client_io);
    let mut reader = BufReader::new(client_read);
    let mut notifications = Vec::new();
    let mut next_id = 1i64;

    let init = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "initialize",
        json!({
            "client_info": { "name": "minimal-host", "version": "0.1.0" },
            "protocol_version": loom_protocol::params::PROTOCOL_VERSION
        }),
    )
    .await;
    next_id += 1;
    assert!(init.get("result").is_some(), "initialize failed: {init}");

    let created = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "session/create",
        json!({}),
    )
    .await;
    next_id += 1;
    let session_id = created["result"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    // Full prompt turn succeeds with zero optional facets implemented.
    let prompt = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "session/prompt",
        json!({
            "session_id": session_id,
            "content": [{ "type": "text", "text": "hello minimal" }],
            "streaming_behavior": "follow_up"
        }),
    )
    .await;
    next_id += 1;
    assert!(prompt.get("result").is_some(), "prompt failed: {prompt}");

    let mut saw_assistant_reply = false;
    let mut saw_agent_end = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !saw_agent_end {
            let note = next_notification(&mut reader, &mut notifications).await;
            let event = &note["params"]["event"];
            if event["type"] == "message_end" && event["message"]["role"] == "assistant" {
                let text = event["message"]["content"][0]["text"].as_str();
                if text == Some("minimal-ok") {
                    saw_assistant_reply = true;
                }
            }
            if event["type"] == "agent_end" {
                saw_agent_end = true;
            }
        }
    })
    .await
    .expect("turn should complete promptly");
    assert!(saw_assistant_reply, "expected streamed assistant reply");

    // Discovery probes degrade cleanly to empty lists.
    let commands = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "command/list",
        json!({ "session_id": session_id }),
    )
    .await;
    next_id += 1;
    assert_eq!(commands["result"]["commands"], json!([]));

    let extensions = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "extension/list",
        json!({ "session_id": session_id }),
    )
    .await;
    next_id += 1;
    assert_eq!(extensions["result"]["generation"], json!(0));
    assert_eq!(extensions["result"]["extensions"], json!([]));

    let models = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "model/list",
        json!({ "session_id": session_id }),
    )
    .await;
    next_id += 1;
    assert_eq!(models["result"]["models"], json!([]));

    // Every mutating optional-facet RPC fails closed with a structured unsupported error.
    for (method, params, expected_facet) in [
        (
            "command/run",
            json!({ "session_id": session_id, "name": "demo", "arguments": "" }),
            "command",
        ),
        (
            "extension/reload",
            json!({ "session_id": session_id }),
            "extension",
        ),
        (
            "session/set_model",
            json!({ "session_id": session_id, "model": "other-model" }),
            "control",
        ),
        (
            "session/set_permission_mode",
            json!({ "session_id": session_id, "mode": "bypass" }),
            "control",
        ),
        (
            "session/set_thinking",
            json!({ "session_id": session_id, "level": "high" }),
            "control",
        ),
        (
            "session/fork",
            json!({ "session_id": session_id }),
            "control",
        ),
        (
            "session/switch_leaf",
            json!({ "session_id": session_id, "entry_id": "missing" }),
            "control",
        ),
    ] {
        let res = send_rpc(
            &mut writer,
            &mut reader,
            &mut notifications,
            next_id,
            method,
            params,
        )
        .await;
        next_id += 1;
        let err = res
            .get("error")
            .unwrap_or_else(|| panic!("{method} must fail closed: {res}"));
        assert_eq!(
            err["code"],
            json!(error_codes::INVALID_PARAMS),
            "{method}: {res}"
        );
        assert_eq!(
            err["data"]["details"]["reason"],
            json!(REASON_UNSUPPORTED_FACET),
            "{method}: {res}"
        );
        assert_eq!(
            err["data"]["details"]["facet"],
            json!(expected_facet),
            "{method}: {res}"
        );
    }

    // Namespaced extension RPC fails closed with METHOD_NOT_FOUND.
    let ext_rpc = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "ext/sample/ping",
        json!({ "session_id": session_id }),
    )
    .await;
    next_id += 1;
    let err = ext_rpc
        .get("error")
        .unwrap_or_else(|| panic!("ext RPC must fail closed: {ext_rpc}"));
    assert_eq!(err["code"], json!(error_codes::METHOD_NOT_FOUND));
    assert_eq!(
        err["data"]["details"]["reason"],
        json!(REASON_METHOD_NOT_FOUND)
    );

    // UI resource message fails closed when no UiFacet declares the resource.
    let ui_msg = send_rpc(
        &mut writer,
        &mut reader,
        &mut notifications,
        next_id,
        "extension/ui_resource_message",
        json!({
            "session_id": session_id,
            "uri": "ui://sample/panel",
            "message": { "method": "ui/ping" }
        }),
    )
    .await;
    assert!(
        ui_msg.get("error").is_some(),
        "ui resource message must fail closed without UiFacet: {ui_msg}"
    );

    drop(writer);
    drop(reader);
    server.await.expect("server join").expect("server exit ok");
}
