#![allow(dead_code)]

pub mod fake_app_server;
pub mod test_backend;

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_acp::{
    AcpBackend, AcpError, AcpEvent, AcpEventSink, AcpPromptBlock, AcpServer, AcpServerConfig,
    AcpStopReason, DEFAULT_MAX_FRAME_BYTES, Incoming, Notification, PermissionToolCall, Request,
    RequestId, RequestPermissionOutcome, RequestPermissionParams, Response, RpcError,
    SessionUpdate, parse_frame_bytes, parse_incoming, read_frame, serve_acp, to_line,
};
use loom_core::CancellationToken;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;

pub struct AcpTestClient {
    writer: WriteHalf<DuplexStream>,
    reader: BufReader<ReadHalf<DuplexStream>>,
    next_id: i64,
}

impl AcpTestClient {
    pub async fn send_raw_line(&mut self, line: &str) {
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write raw line");
        self.writer.write_all(b"\n").await.expect("write newline");
        self.writer.flush().await.expect("flush");
    }

    pub async fn send_request(&mut self, method: &str, params: Option<Value>) -> RequestId {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = Request::new(id, method);
        if let Some(params) = params {
            request = request.with_params(params);
        }
        self.send_raw_line(to_line(&request).unwrap().trim_end())
            .await;
        RequestId::Number(id)
    }

    pub async fn send_notification(&mut self, method: &str, params: Option<Value>) {
        let mut notification = Notification::new(method);
        if let Some(params) = params {
            notification = notification.with_params(params);
        }
        self.send_raw_line(to_line(&notification).unwrap().trim_end())
            .await;
    }

    pub async fn send_response(&mut self, id: RequestId, result: Value) {
        let response = Response::success(id, result);
        self.send_raw_line(serde_json::to_string(&response).unwrap().as_str())
            .await;
    }

    pub async fn send_error_response(&mut self, id: RequestId, error: RpcError) {
        let response = Response::error(id, error);
        self.send_raw_line(serde_json::to_string(&response).unwrap().as_str())
            .await;
    }

    pub async fn next(&mut self) -> Incoming {
        tokio::time::timeout(Duration::from_secs(5), async {
            let frame = read_frame(&mut self.reader, DEFAULT_MAX_FRAME_BYTES)
                .await
                .expect("frame error")
                .expect("unexpected EOF from server");
            let line = parse_frame_bytes(&frame).expect("utf8 frame");
            parse_incoming(line)
        })
        .await
        .expect("timed out waiting for ACP message")
    }

    pub async fn call_ok(&mut self, method: &str, params: Option<Value>) -> Value {
        let id = self.send_request(method, params).await;
        match self.wait_response(&id).await {
            Response::Success { result, .. } => result,
            Response::Error { error, .. } => {
                panic!("expected success for {method}, got error {error:?}")
            }
        }
    }

    pub async fn call_err(&mut self, method: &str, params: Option<Value>) -> RpcError {
        let id = self.send_request(method, params).await;
        match self.wait_response(&id).await {
            Response::Error { error, .. } => error,
            Response::Success { result, .. } => {
                panic!("expected error for {method}, got result {result}")
            }
        }
    }

    pub async fn wait_response(&mut self, id: &RequestId) -> Response {
        match self.next().await {
            Incoming::Response(response) if response.id() == id => response,
            other => panic!("unexpected message while waiting for {id}: {other:?}"),
        }
    }

    pub async fn expect_silence(&mut self) {
        let result = tokio::time::timeout(
            Duration::from_millis(150),
            read_frame(&mut self.reader, DEFAULT_MAX_FRAME_BYTES),
        )
        .await;
        assert!(result.is_err(), "expected no message, got {result:?}");
    }
}

pub async fn spawn_acp<B>(backend: Arc<B>) -> (AcpTestClient, JoinHandle<std::io::Result<()>>)
where
    B: AcpBackend + 'static,
{
    let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    let (client_read, client_write) = tokio::io::split(client_stream);
    let handle = tokio::spawn(async move { serve_acp(server_read, server_write, backend).await });
    let client = AcpTestClient {
        writer: client_write,
        reader: BufReader::new(client_read),
        next_id: 1,
    };
    (client, handle)
}

pub async fn spawn_acp_with<B, F>(
    backend: Arc<B>,
    config: AcpServerConfig,
    shutdown: F,
) -> (AcpTestClient, JoinHandle<std::io::Result<()>>)
where
    B: AcpBackend + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    let (client_read, client_write) = tokio::io::split(client_stream);
    let handle = tokio::spawn(async move {
        AcpServer::new(backend)
            .with_config(config)
            .serve_with_shutdown(server_read, server_write, shutdown)
            .await
    });
    let client = AcpTestClient {
        writer: client_write,
        reader: BufReader::new(client_read),
        next_id: 1,
    };
    (client, handle)
}

pub fn initialize_params() -> Value {
    json!({"protocolVersion": 1, "clientCapabilities": {}})
}

pub async fn initialized_client<B>(
    backend: Arc<B>,
) -> (AcpTestClient, JoinHandle<std::io::Result<()>>)
where
    B: AcpBackend + 'static,
{
    let (mut client, handle) = spawn_acp(backend).await;
    let result = client
        .call_ok("initialize", Some(initialize_params()))
        .await;
    assert_eq!(result["protocolVersion"], 1);
    (client, handle)
}

#[derive(Clone)]
pub enum PromptMode {
    Simple {
        reply: String,
    },
    CancelWait,
    Permission {
        interaction_id: String,
        tool_call_id: String,
    },
    Gate {
        started: mpsc::UnboundedSender<String>,
        release: Arc<Semaphore>,
    },
    Error {
        message: String,
    },
}

pub struct FakeBackend {
    next_session: AtomicUsize,
    pub load_supported: AtomicBool,
    pub fail_always_allow: AtomicBool,
    pub created: Mutex<Vec<String>>,
    pub loads: Mutex<Vec<(String, Option<String>)>>,
    pub cancels: Mutex<Vec<String>>,
    pub prompts: Mutex<Vec<(String, Vec<AcpPromptBlock>)>>,
    pub outcomes: Mutex<HashMap<String, RequestPermissionOutcome>>,
    pub resolve_attempts: Mutex<Vec<(String, RequestPermissionOutcome)>>,
    cancel_tokens: Mutex<HashMap<String, CancellationToken>>,
    resolve_notify: tokio::sync::Notify,
    pub modes: Mutex<HashMap<String, PromptMode>>,
    default_mode: Mutex<PromptMode>,
}

impl FakeBackend {
    pub fn new(default_mode: PromptMode) -> Self {
        Self {
            next_session: AtomicUsize::new(1),
            load_supported: AtomicBool::new(false),
            fail_always_allow: AtomicBool::new(false),
            created: Mutex::new(Vec::new()),
            loads: Mutex::new(Vec::new()),
            cancels: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            outcomes: Mutex::new(HashMap::new()),
            resolve_attempts: Mutex::new(Vec::new()),
            cancel_tokens: Mutex::new(HashMap::new()),
            resolve_notify: tokio::sync::Notify::new(),
            modes: Mutex::new(HashMap::new()),
            default_mode: Mutex::new(default_mode),
        }
    }

    pub fn set_mode(&self, session_id: &str, mode: PromptMode) {
        self.modes
            .lock()
            .unwrap()
            .insert(session_id.to_string(), mode);
    }
}

#[async_trait]
impl AcpBackend for FakeBackend {
    async fn create_session(&self, cwd: &str) -> Result<String, AcpError> {
        if cwd == "/fail" {
            return Err(AcpError::backend("create failed"));
        }
        let index = self.next_session.fetch_add(1, Ordering::SeqCst);
        let session_id = format!("s-{index}");
        self.created.lock().unwrap().push(cwd.to_string());
        Ok(session_id)
    }

    fn supports_load_session(&self) -> bool {
        self.load_supported.load(Ordering::SeqCst)
    }

    async fn load_session(&self, session_id: &str, cwd: Option<&str>) -> Result<(), AcpError> {
        if !self.supports_load_session() {
            return Err(AcpError::unsupported("session/load"));
        }
        if session_id == "missing" {
            return Err(AcpError::session_not_found(session_id));
        }
        self.loads
            .lock()
            .unwrap()
            .push((session_id.to_string(), cwd.map(str::to_string)));
        Ok(())
    }

    async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<AcpPromptBlock>,
        events: AcpEventSink,
    ) -> Result<AcpStopReason, AcpError> {
        self.prompts
            .lock()
            .unwrap()
            .push((session_id.to_string(), blocks));
        let mode = self
            .modes
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| self.default_mode.lock().unwrap().clone());
        match mode {
            PromptMode::Simple { reply } => {
                events(AcpEvent::Update(SessionUpdate::message_chunk(reply)));
                Ok(AcpStopReason::EndTurn)
            }
            PromptMode::CancelWait => {
                let token = CancellationToken::new();
                self.cancel_tokens
                    .lock()
                    .unwrap()
                    .insert(session_id.to_string(), token.clone());
                events(AcpEvent::Update(SessionUpdate::thought_chunk("waiting")));
                token.cancelled().await;
                self.cancel_tokens.lock().unwrap().remove(session_id);
                Ok(AcpStopReason::Cancelled)
            }
            PromptMode::Permission {
                interaction_id,
                tool_call_id,
            } => {
                events(AcpEvent::PermissionRequest {
                    interaction_id: interaction_id.clone(),
                    tool_call: PermissionToolCall::new(
                        tool_call_id,
                        "shell",
                        Some(json!({"cmd": "ls"})),
                    ),
                    options: RequestPermissionParams::options(self.supports_always_allow()),
                });
                loop {
                    if let Some(outcome) = self.outcomes.lock().unwrap().remove(&interaction_id) {
                        let text = match outcome {
                            RequestPermissionOutcome::Selected { option_id } => {
                                format!("outcome:{option_id}")
                            }
                            RequestPermissionOutcome::Cancelled => "outcome:cancelled".to_string(),
                        };
                        events(AcpEvent::Update(SessionUpdate::message_chunk(text)));
                        return Ok(AcpStopReason::EndTurn);
                    }
                    self.resolve_notify.notified().await;
                }
            }
            PromptMode::Gate { started, release } => {
                let _ = started.send(session_id.to_string());
                let permit = release.acquire().await.expect("release semaphore closed");
                drop(permit);
                events(AcpEvent::Update(SessionUpdate::message_chunk(format!(
                    "gated:{session_id}"
                ))));
                Ok(AcpStopReason::EndTurn)
            }
            PromptMode::Error { message } => Err(AcpError::backend(message)),
        }
    }

    async fn cancel(&self, session_id: &str) -> Result<(), AcpError> {
        self.cancels.lock().unwrap().push(session_id.to_string());
        if let Some(token) = self.cancel_tokens.lock().unwrap().get(session_id) {
            token.cancel();
        }
        Ok(())
    }

    fn supports_permissions(&self) -> bool {
        true
    }

    fn supports_always_allow(&self) -> bool {
        true
    }

    async fn resolve_permission(
        &self,
        interaction_id: &str,
        outcome: RequestPermissionOutcome,
    ) -> Result<(), AcpError> {
        self.resolve_attempts
            .lock()
            .unwrap()
            .push((interaction_id.to_string(), outcome.clone()));
        if self.fail_always_allow.load(Ordering::SeqCst)
            && matches!(
                &outcome,
                RequestPermissionOutcome::Selected { option_id } if option_id == "allow_always"
            )
        {
            return Err(AcpError::backend("remembered approvals are not supported"));
        }
        self.outcomes
            .lock()
            .unwrap()
            .insert(interaction_id.to_string(), outcome);
        self.resolve_notify.notify_one();
        Ok(())
    }
}
