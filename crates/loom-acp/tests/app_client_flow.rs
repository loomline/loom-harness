mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_acp::{AppClientBackend, Incoming, RequestId, Response, RpcError, error_codes};
use loom_app_server::{ApprovalRecorder, ServerConfig, serve};
use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream, Role, StopReason,
};
use loom_testing::{MemoryBlobStore, ScriptedProvider};
use serde_json::{Value, json};
use support::test_backend::{RecordingApproval, backend_factory_with_recorder};
use support::{AcpTestClient, initialize_params, spawn_acp};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

struct TestEnv {
    _home: TempDir,
    workspace: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        Self {
            _home: home,
            workspace,
        }
    }

    fn workspace(&self) -> &Path {
        &self.workspace
    }
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn tool_call_response(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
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

struct Stack {
    client: AcpTestClient,
    acp_handle: JoinHandle<std::io::Result<()>>,
    app_handle: JoinHandle<Result<(), LoomError>>,
    proxy_handle: JoinHandle<()>,
}

async fn spawn_stack(
    workspace: &Path,
    require_approval: bool,
    provider: Arc<dyn ModelProvider>,
) -> Stack {
    spawn_stack_with(workspace, require_approval, provider, None, false).await
}

async fn spawn_stack_with(
    workspace: &Path,
    require_approval: bool,
    provider: Arc<dyn ModelProvider>,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
    always_allow: bool,
) -> Stack {
    let (backend_io, mut proxy_client) = tokio::io::duplex(512 * 1024);
    let (mut proxy_server, server_io) = tokio::io::duplex(512 * 1024);
    let proxy_handle = tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut proxy_client, &mut proxy_server).await;
    });
    let (read, write) = tokio::io::split(server_io);
    let server_config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let factory = backend_factory_with_recorder(
        workspace.to_path_buf(),
        provider,
        require_approval,
        approval_recorder,
    );
    let app_handle = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    let backend = AppClientBackend::connect_stream(backend_io)
        .await
        .expect("connect app client backend")
        .with_always_allow(always_allow);
    let (client, acp_handle) = spawn_acp(Arc::new(backend)).await;
    Stack {
        client,
        acp_handle,
        app_handle,
        proxy_handle,
    }
}

async fn initialize_acp(client: &mut AcpTestClient) -> Value {
    client
        .call_ok("initialize", Some(initialize_params()))
        .await
}

async fn new_session(client: &mut AcpTestClient, cwd: &Path) -> String {
    let result = client
        .call_ok(
            "session/new",
            Some(json!({"cwd": cwd.to_str().unwrap(), "mcpServers": []})),
        )
        .await;
    result["sessionId"].as_str().expect("sessionId").to_string()
}

async fn send_prompt(client: &mut AcpTestClient, session_id: &str, text: &str) -> RequestId {
    client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": text}]
            })),
        )
        .await
}

fn update_text(update: &Value, kind: &str) -> Option<String> {
    if update["sessionUpdate"].as_str() != Some(kind) {
        return None;
    }
    update["content"]["text"].as_str().map(str::to_string)
}

async fn collect_prompt(client: &mut AcpTestClient, prompt_id: RequestId) -> (Vec<Value>, Value) {
    let mut updates = Vec::new();
    loop {
        match client.next().await {
            Incoming::Notification(notification) if notification.method == "session/update" => {
                updates.push(notification.params.expect("update params")["update"].clone());
            }
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                return (updates, result);
            }
            Incoming::Response(Response::Error { id, error }) if id == prompt_id => {
                panic!("prompt failed: {error:?}");
            }
            other => panic!("unexpected ACP message: {other:?}"),
        }
    }
}

fn assert_acp_error(error: &RpcError, code: i64) {
    assert_eq!(error.code, code, "unexpected error: {error:?}");
}

#[tokio::test]
async fn text_prompt_streams_updates_and_loads_existing_session() {
    let env = TestEnv::new();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        vec![
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: "plan".to_string(),
            },
            ModelEvent::TextDelta {
                index: 1,
                delta: "hel".to_string(),
            },
            ModelEvent::TextDelta {
                index: 1,
                delta: "lo".to_string(),
            },
            ModelEvent::Message(Message::assistant_text("hello")),
        ],
        text_response("after load"),
    ]));
    let provider: Arc<dyn ModelProvider> = scripted.clone();
    let mut stack = spawn_stack(env.workspace(), false, provider).await;

    let init = initialize_acp(&mut stack.client).await;
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        init["agentCapabilities"]["promptCapabilities"]["image"],
        false
    );
    assert_eq!(init["authMethods"], json!([]));

    let session_id = new_session(&mut stack.client, env.workspace()).await;
    assert!(!session_id.is_empty());
    let prompt_id = send_prompt(&mut stack.client, &session_id, "say hello").await;
    let (updates, result) = collect_prompt(&mut stack.client, prompt_id).await;
    assert_eq!(result["stopReason"], "end_turn");

    let thoughts: Vec<String> = updates
        .iter()
        .filter_map(|update| update_text(update, "agent_thought_chunk"))
        .collect();
    assert_eq!(thoughts, vec!["plan".to_string()]);
    let chunks: Vec<String> = updates
        .iter()
        .filter_map(|update| update_text(update, "agent_message_chunk"))
        .collect();
    assert_eq!(chunks.concat(), "hello");
    assert_eq!(chunks, vec!["hel".to_string(), "lo".to_string()]);

    let requests = scripted.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages[0].content,
        vec![ContentBlock::text("say hello")]
    );

    // session/load reattaches to the existing app-server session; the next
    // prompt uses the second scripted response.
    let loaded = stack
        .client
        .call_ok("session/load", Some(json!({"sessionId": session_id})))
        .await;
    assert_eq!(loaded, json!({}));
    let prompt_id = send_prompt(&mut stack.client, &session_id, "again").await;
    let (updates, result) = collect_prompt(&mut stack.client, prompt_id).await;
    assert_eq!(result["stopReason"], "end_turn");
    let text: String = updates
        .iter()
        .filter_map(|update| update_text(update, "agent_message_chunk"))
        .collect();
    assert_eq!(text, "after load");
    assert_eq!(scripted.requests().len(), 2);

    let error = stack
        .client
        .call_err(
            "session/load",
            Some(json!({"sessionId": "missing-session"})),
        )
        .await;
    assert_acp_error(&error, error_codes::SESSION_NOT_FOUND);

    drop(stack.client);
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.acp_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.app_handle).await;
}

#[tokio::test]
async fn tool_calls_and_permission_requests_map_over_acp() {
    let env = TestEnv::new();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        tool_call_response(
            "call-write",
            "write",
            json!({"path": "out.txt", "content": "hello"}),
        ),
        text_response("done"),
        tool_call_response(
            "call-reject",
            "write",
            json!({"path": "reject.txt", "content": "no"}),
        ),
        text_response("could not write"),
    ]));
    let provider: Arc<dyn ModelProvider> = scripted.clone();
    let mut stack = spawn_stack(env.workspace(), true, provider).await;
    initialize_acp(&mut stack.client).await;
    let session_id = new_session(&mut stack.client, env.workspace()).await;

    let prompt_id = send_prompt(&mut stack.client, &session_id, "write file").await;
    let mut updates = Vec::new();
    let mut permission_tool_call = None;
    let result = loop {
        match stack.client.next().await {
            Incoming::Notification(notification) if notification.method == "session/update" => {
                updates.push(notification.params.expect("params")["update"].clone());
            }
            Incoming::Request(request) => {
                assert_eq!(request.method, "session/request_permission");
                let params = request.params.as_ref().expect("params");
                assert_eq!(params["sessionId"], session_id);
                assert_eq!(params["toolCall"]["toolCallId"], "call-write");
                let option_ids: Vec<&str> = params["options"]
                    .as_array()
                    .expect("options")
                    .iter()
                    .map(|option| option["optionId"].as_str().expect("optionId"))
                    .collect();
                assert_eq!(
                    option_ids,
                    vec!["allow_once", "reject_once", "reject_always"]
                );
                permission_tool_call = Some(params["toolCall"]["toolCallId"].clone());
                stack
                    .client
                    .send_response(
                        request.id,
                        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
                    )
                    .await;
            }
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                break result;
            }
            Incoming::Response(Response::Error { id, error }) if id == prompt_id => {
                panic!("prompt failed: {error:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(permission_tool_call, Some(json!("call-write")));
    let tool_call = updates
        .iter()
        .find(|update| update["sessionUpdate"] == "tool_call")
        .expect("tool_call update");
    assert_eq!(tool_call["toolCallId"], "call-write");
    assert_eq!(tool_call["title"], "write");
    assert_eq!(tool_call["status"], "in_progress");
    assert_eq!(tool_call["rawInput"]["path"], "out.txt");
    let completed = updates
        .iter()
        .find(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == "call-write"
                && update["status"] == "completed"
        })
        .expect("completed tool_call_update");
    assert!(completed["content"].is_array());
    let message: String = updates
        .iter()
        .filter_map(|update| update_text(update, "agent_message_chunk"))
        .collect();
    assert_eq!(message, "done");
    assert_eq!(
        std::fs::read_to_string(env.workspace().join("out.txt")).unwrap(),
        "hello"
    );

    let prompt_id = send_prompt(&mut stack.client, &session_id, "write rejected").await;
    let mut reject_updates = Vec::new();
    let result = loop {
        match stack.client.next().await {
            Incoming::Notification(notification) if notification.method == "session/update" => {
                reject_updates.push(notification.params.expect("params")["update"].clone());
            }
            Incoming::Request(request) => {
                assert_eq!(request.method, "session/request_permission");
                let params = request.params.as_ref().expect("params");
                assert_eq!(params["toolCall"]["toolCallId"], "call-reject");
                stack
                    .client
                    .send_response(
                        request.id,
                        json!({"outcome": {"outcome": "selected", "optionId": "reject_once"}}),
                    )
                    .await;
            }
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                break result;
            }
            Incoming::Response(Response::Error { id, error }) if id == prompt_id => {
                panic!("prompt failed: {error:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert_eq!(result["stopReason"], "end_turn");
    let failed = reject_updates
        .iter()
        .find(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == "call-reject"
                && update["status"] == "failed"
        })
        .expect("failed tool_call_update");
    assert_eq!(failed["toolCallId"], "call-reject");
    assert!(!env.workspace().join("reject.txt").exists());
    assert_eq!(scripted.requests().len(), 4);

    drop(stack.client);
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.acp_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.app_handle).await;
}

#[tokio::test]
async fn allow_always_is_offered_with_recorder_and_records_approval() {
    let env = TestEnv::new();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        tool_call_response(
            "call-one",
            "write",
            json!({"path": "one.txt", "content": "first"}),
        ),
        tool_call_response(
            "call-two",
            "write",
            json!({"path": "two.txt", "content": "second"}),
        ),
        text_response("done"),
    ]));
    let provider: Arc<dyn ModelProvider> = scripted;
    let recorder = RecordingApproval::new();
    let mut stack = spawn_stack_with(
        env.workspace(),
        true,
        provider,
        Some(recorder.clone()),
        true,
    )
    .await;
    initialize_acp(&mut stack.client).await;
    let session_id = new_session(&mut stack.client, env.workspace()).await;

    let prompt_id = send_prompt(&mut stack.client, &session_id, "write two files").await;
    let mut permission_requests = 0;
    let mut updates = Vec::new();
    let result = loop {
        match stack.client.next().await {
            Incoming::Notification(notification) if notification.method == "session/update" => {
                updates.push(notification.params.expect("params")["update"].clone());
            }
            Incoming::Request(request) => {
                assert_eq!(request.method, "session/request_permission");
                permission_requests += 1;
                let params = request.params.as_ref().expect("params");
                let option_ids: Vec<&str> = params["options"]
                    .as_array()
                    .expect("options")
                    .iter()
                    .map(|option| option["optionId"].as_str().expect("optionId"))
                    .collect();
                assert_eq!(
                    option_ids,
                    vec!["allow_once", "allow_always", "reject_once", "reject_always"]
                );
                stack
                    .client
                    .send_response(
                        request.id,
                        json!({"outcome": {"outcome": "selected", "optionId": "allow_always"}}),
                    )
                    .await;
            }
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                break result;
            }
            Incoming::Response(Response::Error { id, error }) if id == prompt_id => {
                panic!("prompt failed: {error:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(
        permission_requests, 1,
        "remembered approval must skip the second prompt"
    );
    let text: String = updates
        .iter()
        .filter_map(|update| update_text(update, "agent_message_chunk"))
        .collect();
    assert_eq!(text, "done");
    assert_eq!(
        std::fs::read_to_string(env.workspace().join("one.txt")).unwrap(),
        "first"
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace().join("two.txt")).unwrap(),
        "second"
    );
    assert_eq!(recorder.calls.lock().unwrap().len(), 1);

    drop(stack.client);
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.acp_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.app_handle).await;
}

#[tokio::test]
async fn max_tokens_stop_reason_maps_from_turn_end() {
    let env = TestEnv::new();
    let mut final_message = Message::assistant_text("partial");
    final_message.stop_reason = Some(StopReason::MaxTokens);
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "partial".to_string(),
        },
        ModelEvent::Message(final_message),
    ]]));
    let mut stack = spawn_stack(env.workspace(), false, provider).await;
    initialize_acp(&mut stack.client).await;
    let session_id = new_session(&mut stack.client, env.workspace()).await;
    let prompt_id = send_prompt(&mut stack.client, &session_id, "long answer").await;
    let (updates, result) = collect_prompt(&mut stack.client, prompt_id).await;
    assert_eq!(result["stopReason"], "max_tokens");
    let text: String = updates
        .iter()
        .filter_map(|update| update_text(update, "agent_message_chunk"))
        .collect();
    assert_eq!(text, "partial");

    drop(stack.client);
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.acp_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.app_handle).await;
}

struct PendingProvider {
    started: mpsc::UnboundedSender<()>,
    cancelled: mpsc::UnboundedSender<()>,
}

impl ModelProvider for PendingProvider {
    fn name(&self) -> &str {
        "pending-provider"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let _ = self.started.send(());
        let cancelled = self.cancelled.clone();
        let cancel = request.attempt.cancel.clone();
        Box::pin(futures::stream::once(async move {
            cancel.cancelled().await;
            let _ = cancelled.send(());
            ModelEvent::Error(LoomError::new(ErrorKind::Cancelled, "cancelled"))
        }))
    }
}

#[tokio::test]
async fn cancellation_and_backend_disconnect_map_to_acp_results() {
    let env = TestEnv::new();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (cancelled_tx, mut cancelled_rx) = mpsc::unbounded_channel();
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider {
        started: started_tx,
        cancelled: cancelled_tx,
    });
    let mut stack = spawn_stack(env.workspace(), false, provider).await;
    initialize_acp(&mut stack.client).await;
    let session_id = new_session(&mut stack.client, env.workspace()).await;
    let prompt_id = send_prompt(&mut stack.client, &session_id, "wait forever").await;
    tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("provider started")
        .expect("started channel");
    stack
        .client
        .send_notification("session/cancel", Some(json!({"sessionId": session_id})))
        .await;
    match tokio::time::timeout(Duration::from_secs(5), stack.client.next())
        .await
        .expect("prompt response")
    {
        Incoming::Response(Response::Success { id, result }) => {
            assert_eq!(id, prompt_id);
            assert_eq!(result["stopReason"], "cancelled");
        }
        other => panic!("unexpected: {other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(5), cancelled_rx.recv())
        .await
        .expect("provider cancelled")
        .expect("cancelled channel");

    drop(stack.client);
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.acp_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.app_handle).await;

    // Cutting the app-server connection while a prompt is active fails the
    // prompt with a transport error instead of hanging.
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (cancelled_tx, _cancelled_rx) = mpsc::unbounded_channel();
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider {
        started: started_tx,
        cancelled: cancelled_tx,
    });
    let mut stack = spawn_stack(env.workspace(), false, provider).await;
    initialize_acp(&mut stack.client).await;
    let session_id = new_session(&mut stack.client, env.workspace()).await;
    let prompt_id = send_prompt(&mut stack.client, &session_id, "wait again").await;
    tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("provider started")
        .expect("started channel");
    stack.proxy_handle.abort();
    match tokio::time::timeout(Duration::from_secs(5), stack.client.next())
        .await
        .expect("disconnect response")
    {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, prompt_id);
            assert_acp_error(&error, error_codes::TRANSPORT_ERROR);
        }
        other => panic!("unexpected: {other:?}"),
    }
    drop(stack.client);
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.acp_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), stack.app_handle).await;
}

#[tokio::test]
async fn client_disconnect_cancels_active_app_server_turn_and_cleans_up() {
    let env = TestEnv::new();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (cancelled_tx, mut cancelled_rx) = mpsc::unbounded_channel();
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider {
        started: started_tx,
        cancelled: cancelled_tx,
    });
    let mut stack = spawn_stack(env.workspace(), false, provider).await;
    initialize_acp(&mut stack.client).await;
    let session_id = new_session(&mut stack.client, env.workspace()).await;
    let _prompt_id = send_prompt(&mut stack.client, &session_id, "wait for cleanup").await;
    tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("provider started")
        .expect("started channel");
    drop(stack.client);
    let acp = tokio::time::timeout(Duration::from_secs(5), stack.acp_handle)
        .await
        .expect("ACP server finishes after EOF");
    assert!(acp.is_ok(), "ACP server join failed: {acp:?}");
    tokio::time::timeout(Duration::from_secs(5), cancelled_rx.recv())
        .await
        .expect("provider cancelled on disconnect")
        .expect("cancelled channel");
    let _ = tokio::time::timeout(Duration::from_secs(5), stack.app_handle).await;
}
