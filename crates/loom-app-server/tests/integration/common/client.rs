use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_app_server::attachments::sha256_hex;
use loom_core::{MediaKind, Role};
use loom_protocol::jsonrpc::{Request, RequestId};
use loom_protocol::{SessionEvent, SessionEventParams, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

pub struct TestClient {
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

impl TestClient {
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

    pub async fn send_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write bytes");
        self.writer.flush().await.expect("flush");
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
                "client_info": {"name": "test-client", "version": "0.1.0"},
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

pub fn parse_event(message: Value) -> SessionEventParams {
    let params = message.get("params").cloned().expect("event params");
    serde_json::from_value(params).expect("valid session event params")
}

pub fn prompt_params(session_id: &str, text: &str, behavior: &str) -> Value {
    json!({
        "session_id": session_id,
        "content": [{"type": "text", "text": text}],
        "streaming_behavior": behavior
    })
}

pub async fn create_session(client: &mut TestClient) -> String {
    let result = client.call("session/create", json!({})).await;
    result["session_id"]
        .as_str()
        .expect("session id")
        .to_string()
}

pub async fn prompt_and_run(client: &mut TestClient, session_id: &str, text: &str) -> Value {
    let result = client
        .call(
            "session/prompt",
            prompt_params(session_id, text, "follow_up"),
        )
        .await;
    client.until_agent_end().await;
    result
}

pub async fn upload(
    client: &mut TestClient,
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

pub fn request_id_number(id: i64) -> RequestId {
    RequestId::Number(id)
}

pub fn media_kind_image() -> MediaKind {
    MediaKind::Image
}

pub fn role_user() -> Role {
    Role::User
}

/// Issues an unrelated request after the caller expects no pending
/// notifications: any notification read while waiting for its response would
/// be parked in the inbox, so an event-free inbox proves nothing was emitted.
pub async fn assert_no_pending_events(client: &mut TestClient, session_id: &str) {
    let _ = client
        .request("session/cancel", json!({"session_id": session_id}))
        .await;
    let stray: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .collect();
    assert!(stray.is_empty(), "unexpected events: {stray:?}");
}
