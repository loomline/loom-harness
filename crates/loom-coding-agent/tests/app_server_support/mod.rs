#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_app_server::BackendFactory;
use loom_app_server::{ServerConfig, serve};
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_core::{ContentBlock, LoomError, Message, ModelEvent, ModelProvider, Role, StopReason};
use loom_protocol::jsonrpc::Request;
use loom_protocol::{SessionEvent, SessionEventParams, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;

pub type ServerHandle = JoinHandle<Result<(), LoomError>>;

/// Model config for offline tests: catalog-listed override so provider/name
/// resolution succeeds without real API credentials.
pub fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

/// Vision-capable builtin model config; used with an injected scripted
/// provider so no network credentials are needed.
pub fn vision_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    }
}

pub fn spawn_server(
    workspace: &Path,
    config: Config,
    provider: Option<Arc<dyn ModelProvider>>,
) -> (Client, ServerHandle) {
    spawn_server_with(workspace, config, provider, 256 * 1024)
}

pub fn spawn_server_with(
    workspace: &Path,
    config: Config,
    provider: Option<Arc<dyn ModelProvider>>,
    duplex_bytes: usize,
) -> (Client, ServerHandle) {
    let (server_io, client_io) = tokio::io::duplex(duplex_bytes);
    let (read, write) = tokio::io::split(server_io);
    let server_config = ServerConfig::new(Arc::new(FileBlobStore::for_layout(
        &loom_coding_agent::config::workspace_layout(workspace),
    )));
    let factory: BackendFactory = app_server_factory(workspace.to_path_buf(), config, provider);
    let handle = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    (Client::new(client_io), handle)
}

pub fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

pub fn tool_call_response(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

pub fn parse_event(message: Value) -> SessionEventParams {
    let params = message.get("params").cloned().expect("event params");
    serde_json::from_value(params).expect("valid session event params")
}

pub struct Client {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: i64,
    pub inbox: Vec<Value>,
    pub responses: Vec<Value>,
}

fn response_outcome(message: Value) -> Result<Value, Value> {
    match message.get("error") {
        Some(error) => Err(error.clone()),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    }
}

impl Client {
    pub fn new(stream: DuplexStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read),
            writer: write,
            next_id: 1,
            inbox: Vec::new(),
            responses: Vec::new(),
        }
    }

    pub async fn send_line(&mut self, line: &str) {
        write_frame(&mut self.writer, line)
            .await
            .expect("write frame");
    }

    pub async fn read_raw_opt(&mut self) -> Option<Value> {
        read_frame(&mut self.reader, 16 * 1024 * 1024)
            .await
            .expect("read frame")
            .map(|frame| serde_json::from_slice(&frame).expect("json frame"))
    }

    pub async fn read_raw(&mut self) -> Value {
        self.read_raw_opt().await.expect("frame before EOF")
    }

    fn take_response(&mut self, id: i64) -> Option<Result<Value, Value>> {
        let position = self
            .responses
            .iter()
            .position(|message| message.get("id").and_then(Value::as_i64) == Some(id))?;
        let message = self.responses.remove(position);
        Some(response_outcome(message))
    }

    pub async fn request_id(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method).with_params(params);
        self.send_line(&serde_json::to_string(&request).unwrap())
            .await;
        id
    }

    pub async fn wait_response(&mut self, id: i64) -> Result<Value, Value> {
        loop {
            if let Some(outcome) = self.take_response(id) {
                return outcome;
            }
            let message = self.read_raw().await;
            if message.get("method").is_some() {
                self.inbox.push(message);
            } else if message.get("id").and_then(Value::as_i64) == Some(id) {
                return response_outcome(message);
            } else {
                self.responses.push(message);
            }
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.request_id(method, params).await;
        self.wait_response(id).await
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        match self.request(method, params).await {
            Ok(result) => result,
            Err(error) => panic!("{method} failed: {error}"),
        }
    }

    pub async fn call_err(&mut self, method: &str, params: Value) -> Value {
        match self.request(method, params).await {
            Ok(result) => panic!("{method} unexpectedly succeeded: {result}"),
            Err(error) => error,
        }
    }

    pub async fn initialize(&mut self) -> Value {
        self.call(
            "initialize",
            json!({
                "client_info": {"name": "coding-agent-test", "version": "0.1.0"},
                "protocol_version": 1
            }),
        )
        .await
    }

    pub async fn next_event(&mut self) -> SessionEventParams {
        loop {
            let position = self.inbox.iter().position(|message| {
                message.get("method").and_then(Value::as_str) == Some("session/event")
            });
            if let Some(position) = position {
                let message = self.inbox.remove(position);
                return parse_event(message);
            }
            let message = self.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some("session/event") {
                return parse_event(message);
            }
            if message.get("method").is_some() {
                self.inbox.push(message);
            } else {
                self.responses.push(message);
            }
        }
    }

    pub async fn events_until(
        &mut self,
        mut predicate: impl FnMut(&SessionEventParams) -> bool,
    ) -> Vec<SessionEventParams> {
        let mut events = Vec::new();
        loop {
            let params = self.next_event().await;
            let done = predicate(&params);
            events.push(params);
            if done {
                return events;
            }
        }
    }

    pub async fn until_agent_end(&mut self) -> Vec<SessionEventParams> {
        self.events_until(|params| matches!(params.event, SessionEvent::AgentEnd { .. }))
            .await
    }
}

pub fn text_prompt(session_id: &str, text: &str, behavior: &str) -> Value {
    json!({
        "session_id": session_id,
        "content": [{"type": "text", "text": text}],
        "streaming_behavior": behavior
    })
}

pub async fn create_session(client: &mut Client) -> String {
    let result = client.call("session/create", json!({})).await;
    result["session_id"]
        .as_str()
        .expect("session id")
        .to_string()
}

/// Uploads small bytes as a single-chunk attachment and returns the commit
/// result (`{"ref": AttachmentRef}`).
pub async fn upload(
    client: &mut Client,
    session_id: &str,
    upload_id: &str,
    name: &str,
    mime: &str,
    data: &[u8],
) -> Value {
    let sha = sha256_hex(data);
    client
        .call(
            "attachment/begin",
            json!({
                "upload_id": upload_id,
                "session_id": session_id,
                "name": name,
                "mime": mime,
                "total_bytes": data.len(),
                "total_chunks": 1,
                "sha256": sha
            }),
        )
        .await;
    client
        .call(
            "attachment/chunk",
            json!({
                "upload_id": upload_id,
                "chunk_index": 0,
                "data_base64": STANDARD.encode(data)
            }),
        )
        .await;
    client
        .call("attachment/commit", json!({"upload_id": upload_id}))
        .await
}

pub fn attachment_prompt_content(committed: &Value) -> Value {
    let mut item = committed["ref"].as_object().expect("ref object").clone();
    item.insert("type".to_string(), Value::String("attachment".to_string()));
    Value::Object(item)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Polls `session/load` until the session reports an idle snapshot with no
/// pending interactions (the turn task clears its active state right after
/// emitting `agent_end`).
pub async fn wait_idle(client: &mut Client, session_id: &str) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        let loaded = client
            .call("session/load", json!({"session_id": session_id}))
            .await;
        let snapshot = loaded["snapshot"].clone();
        let idle = snapshot["status"] == "idle"
            && snapshot.get("active_turn").is_none_or(Value::is_null)
            && snapshot["pending_interactions"] == json!([]);
        last = snapshot;
        if idle {
            return last;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("session never became idle: {last}");
}
