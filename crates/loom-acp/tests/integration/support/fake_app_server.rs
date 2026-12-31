use std::sync::{Arc, Mutex};

use loom_acp::{
    AppClientBackend, DEFAULT_MAX_FRAME_BYTES, parse_frame_bytes, read_frame, write_frame,
};
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::task::JoinHandle;

pub struct FakeAppServer {
    pub requests: Arc<Mutex<Vec<Value>>>,
    pub handle: JoinHandle<()>,
}

impl FakeAppServer {
    pub fn requests_with_method(&self, method: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"].as_str() == Some(method))
            .cloned()
            .collect()
    }
}

pub async fn connect_fake_backend<F>(handler: F) -> (AppClientBackend, FakeAppServer)
where
    F: Fn(Value) -> Vec<Value> + Send + Sync + 'static,
{
    let (client_io, server_io) = tokio::io::duplex(512 * 1024);
    let (reader, mut writer) = tokio::io::split(server_io);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let handle = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        while let Ok(Some(frame)) = read_frame(&mut reader, DEFAULT_MAX_FRAME_BYTES).await {
            let Ok(line) = parse_frame_bytes(&frame) else {
                break;
            };
            let Ok(request) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            recorded.lock().unwrap().push(request.clone());
            for reply in handler(request) {
                let Ok(line) = serde_json::to_string(&reply) else {
                    continue;
                };
                if write_frame(&mut writer, &line).await.is_err() {
                    return;
                }
            }
        }
    });
    let backend = AppClientBackend::connect_stream(client_io)
        .await
        .expect("connect fake app server");
    (backend, FakeAppServer { requests, handle })
}

pub fn result_reply(request: &Value, result: Value) -> Vec<Value> {
    vec![json!({
        "jsonrpc": "2.0",
        "id": request.get("id").cloned().unwrap_or(Value::Null),
        "result": result,
    })]
}

pub fn result_reply_with_notifications(
    request: &Value,
    result: Value,
    notifications: Vec<Value>,
) -> Vec<Value> {
    let mut replies = result_reply(request, result);
    replies.extend(notifications);
    replies
}

pub fn initialize_result(workspace: Option<&str>) -> Value {
    let mut result = json!({
        "server_info": {"name": "fake-app-server", "version": "0.1.0"},
        "protocol_version": 1,
        "api_version": 1,
        "capabilities": {},
    });
    if let Some(workspace) = workspace {
        result["workspace"] = json!({"root": workspace});
    }
    result
}

pub fn snapshot(session_id: &str, log_epoch: u64, seq: u64, active_turn: Option<&str>) -> Value {
    let mut snapshot = json!({
        "session_id": session_id,
        "log_epoch": log_epoch,
        "seq": seq,
        "status": if active_turn.is_some() { "running" } else { "idle" },
        "info": {},
        "messages": [],
        "pending_interactions": [],
    });
    if let Some(turn_id) = active_turn {
        snapshot["active_turn"] = json!({"turn_id": turn_id, "index": 0});
    }
    snapshot
}

pub fn session_event_notification(
    session_id: &str,
    log_epoch: u64,
    seq: u64,
    event: Value,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/event",
        "params": {
            "session_id": session_id,
            "log_epoch": log_epoch,
            "seq": seq,
            "event_id": format!("event-{seq}"),
            "timestamp": seq,
            "event": event,
        },
    })
}

pub fn default_reply(request: &Value) -> Vec<Value> {
    let method = request["method"].as_str().unwrap_or("");
    match method {
        "initialize" => result_reply(request, initialize_result(None)),
        "session/create" => result_reply(request, json!({"session_id": "s-1"})),
        "session/load" => result_reply(request, json!({"snapshot": snapshot("s-1", 1, 0, None)})),
        "session/subscribe" | "session/resume" => result_reply(
            request,
            json!({"snapshot": snapshot("s-1", 1, 0, None), "replayed": false}),
        ),
        "session/prompt" => result_reply(request, json!({"turn_id": "turn-1", "queued": false})),
        "session/cancel" => result_reply(request, json!({"status": "no_active_turn"})),
        "session/unsubscribe" => result_reply(
            request,
            json!({
                "session_id": request["params"]["session_id"],
                "unsubscribed": true,
            }),
        ),
        "interaction/resolve" => result_reply(
            request,
            json!({
                "interaction_id": request["params"]["interaction_id"],
                "status": "resolved",
            }),
        ),
        "extension/ui/resolve" => result_reply(
            request,
            json!({
                "request_id": request["params"]["request_id"],
                "resolved": true,
            }),
        ),
        _ => result_reply(request, json!({})),
    }
}
