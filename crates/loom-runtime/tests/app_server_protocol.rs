mod session_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, ChildEventSerializer, RememberedApproval, ServerConfig, SessionBackend, serve,
};
use loom_core::{
    AgentEvent, ContentBlock, ErrorKind, InteractionKind, LoomError, Message, ModelEvent,
    ModelProvider, PendingInteraction, PermissionMode, PermissionRequest, ToolAnnotations,
    UserInputBroker,
};
use loom_protocol::jsonrpc::Request;
use loom_protocol::{SessionEvent, SessionEventParams, read_frame, write_frame};
use loom_runtime::{
    AppServerFactoryBuilder, RuntimeConfig, RuntimeHooks, RuntimeSessionBackend,
    app_server::RuntimeApprovalRecorder,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, TestTool, bypass_config};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf, split};

struct RecordingUserInput {
    answer: String,
    prompts: Mutex<Vec<String>>,
}

impl RecordingUserInput {
    fn new(answer: &str) -> Self {
        Self {
            answer: answer.to_string(),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl UserInputBroker for RecordingUserInput {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        Ok(self.answer.clone())
    }
}

#[derive(Default)]
struct CountingSerializer {
    calls: AtomicUsize,
}

impl ChildEventSerializer for CountingSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        run();
    }
}

#[derive(Default)]
struct RecordingApprovalRecorder {
    calls: Mutex<Vec<PendingInteraction>>,
}

impl ApprovalRecorder for RecordingApprovalRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.calls.lock().unwrap().push(interaction.clone());
        RuntimeApprovalRecorder::new().remember_tool_approval(interaction)
    }
}

struct ProtocolClient {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: i64,
    inbox: Vec<Value>,
    responses: Vec<Value>,
}

fn response_outcome(message: Value) -> Result<Value, Value> {
    match message.get("error") {
        Some(error) => Err(error.clone()),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    }
}

impl ProtocolClient {
    fn new(stream: DuplexStream) -> Self {
        let (read, write) = split(stream);
        Self {
            reader: BufReader::new(read),
            writer: write,
            next_id: 1,
            inbox: Vec::new(),
            responses: Vec::new(),
        }
    }

    async fn send(&mut self, line: &str) {
        write_frame(&mut self.writer, line).await.unwrap();
    }

    async fn read_raw(&mut self) -> Value {
        let frame = read_frame(&mut self.reader, 16 * 1024 * 1024)
            .await
            .unwrap()
            .expect("frame before EOF");
        serde_json::from_slice(&frame).unwrap()
    }

    async fn wait_response(&mut self, id: i64) -> Result<Value, Value> {
        loop {
            if let Some(position) = self
                .responses
                .iter()
                .position(|message| message.get("id").and_then(Value::as_i64) == Some(id))
            {
                let message = self.responses.remove(position);
                return response_outcome(message);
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

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method).with_params(params);
        self.send(&serde_json::to_string(&request).unwrap()).await;
        self.wait_response(id).await
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        match self.request(method, params).await {
            Ok(result) => result,
            Err(error) => panic!("{method} failed: {error}"),
        }
    }

    async fn initialize(&mut self) {
        self.call(
            "initialize",
            json!({
                "client_info": {"name": "runtime-test", "version": "0.1.0"},
                "protocol_version": 1
            }),
        )
        .await;
    }

    async fn next_event(&mut self) -> SessionEventParams {
        loop {
            let position = self.inbox.iter().position(|message| {
                message.get("method").and_then(Value::as_str) == Some("session/event")
            });
            if let Some(position) = position {
                let message = self.inbox.remove(position);
                let params = message.get("params").cloned().expect("event params");
                return serde_json::from_value(params).expect("valid session event params");
            }
            let message = self.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some("session/event") {
                let params = message.get("params").cloned().expect("event params");
                return serde_json::from_value(params).expect("valid session event params");
            }
            if message.get("method").is_some() {
                self.inbox.push(message);
            } else {
                self.responses.push(message);
            }
        }
    }

    async fn events_until(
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

    async fn until_agent_end(&mut self) -> Vec<SessionEventParams> {
        self.events_until(|params| matches!(params.event, SessionEvent::AgentEnd { .. }))
            .await
    }
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

fn approval_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some(PermissionMode::DEFAULT.to_string()),
        ..RuntimeConfig::default()
    }
}

async fn wait_for_pending(client: &mut ProtocolClient) -> PendingInteraction {
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    events
        .into_iter()
        .rev()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending")
}

#[tokio::test]
async fn backend_delegates_user_input_broker_and_child_event_slots() {
    let env = TestEnv::new();
    let mut backend = RuntimeSessionBackend::new(env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::default(),
    ));
    assert!(backend.approval_recorder().is_some());
    assert!(backend.session().user_input_broker().is_none());

    let broker = Arc::new(RecordingUserInput::new("answer"));
    backend.set_user_input_broker(Some(broker.clone()));
    let installed = backend
        .session()
        .user_input_broker()
        .expect("user input broker installed through backend");
    assert_eq!(
        UserInputBroker::request_user_input(installed.as_ref(), "question")
            .await
            .unwrap(),
        "answer"
    );
    assert_eq!(broker.prompts.lock().unwrap().as_slice(), ["question"]);
    backend.set_user_input_broker(None);
    assert!(backend.session().user_input_broker().is_none());

    let forwarded = Arc::new(Mutex::new(Vec::new()));
    let sink_events = forwarded.clone();
    backend.set_child_event_sink(Arc::new(move |child_id, event| {
        sink_events.lock().unwrap().push((child_id, event));
    }));
    assert!(backend.session().child_event_sink().is_some());
    backend
        .session()
        .emit_child_event("child-1", &AgentEvent::AgentStart);
    let entries = forwarded.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "child-1");
    assert!(matches!(entries[0].1, AgentEvent::AgentStart));
    drop(entries);

    let serializer = Arc::new(CountingSerializer::default());
    backend.set_child_event_serializer(serializer.clone());
    assert!(backend.session().child_event_serializer().is_some());
    assert_eq!(backend.session().serialize_child_event(|| 41 + 1), 42);
    assert_eq!(serializer.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn default_approval_recorder_scopes_by_annotations_and_rejects_user_input() {
    let recorder = RuntimeApprovalRecorder::new();
    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-1",
        "mutate",
        json!({"path": "src/a.txt"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    let approval = recorder.remember_tool_approval(&interaction).unwrap();
    let request = |path: &str| {
        PermissionRequest::new(
            "call-2",
            "mutate",
            json!({"path": path}),
            PermissionMode::default(),
            false,
        )
    };
    assert!(approval.matches(&request("./src/a.txt")));
    assert!(!approval.matches(&request("src/b.txt")));
    assert!(!approval.matches(&PermissionRequest::new(
        "call-3",
        "other",
        json!({"path": "src/a.txt"}),
        PermissionMode::default(),
        false,
    )));

    let error = recorder
        .remember_tool_approval(&PendingInteraction::user_input("int-2", "which?"))
        .err()
        .expect("user input is not a tool approval");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn approved_always_auto_allows_matching_request_through_runtime_backend() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call("call-1", "mutate", json!({"path": "a.txt"})),
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        tool_call("call-2", "mutate", json!({"path": "a.txt"})),
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let hooks = RuntimeHooks::default().with_tool(Arc::new(TestTool::new("mutate").annotations(
        ToolAnnotations {
            file_edit_hint: true,
            ..ToolAnnotations::default()
        },
    )));
    let factory = AppServerFactoryBuilder::new(env.paths(), approval_config())
        .with_options(env.options())
        .with_hooks(hooks)
        .with_provider(provider.clone())
        .build_sync();
    let server_config = ServerConfig::new(env.blob.clone());
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = split(server_io);
    let handle = tokio::spawn(async move { serve(reader, writer, server_config, factory).await });
    let mut client = ProtocolClient::new(client_io);
    client.initialize().await;
    let created = client.call("session/create", json!({})).await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "mutate"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let InteractionKind::ToolApproval {
        call_id,
        tool_name,
        arguments,
        ..
    } = &interaction.kind
    else {
        panic!("expected tool approval interaction");
    };
    assert_eq!(call_id, "call-1");
    assert_eq!(tool_name, "mutate");
    assert_eq!(arguments, &json!({"path": "a.txt"}), "tool args");
    let interaction_id = interaction.id.clone();
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::InteractionResolved {
            interaction_id: id,
            resolution: loom_core::InteractionResolution::ApprovedAlways,
        } if id == &interaction_id
    )));
    let tool_ends: Vec<_> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error, result, ..
            } => Some((*is_error, result.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ends.len(), 1);
    assert!(!tool_ends[0].0);

    client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "mutate again"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let events = client.until_agent_end().await;
    assert!(
        !events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::InteractionPending { .. })),
        "remembered approval must auto-allow without prompting: {events:?}"
    );
    let tool_ends: Vec<_> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error, result, ..
            } => Some((*is_error, result.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ends.len(), 1);
    assert!(!tool_ends[0].0);
    assert_eq!(provider.requests().len(), 4);

    drop(client);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("server shutdown");
    assert!(joined.unwrap().is_ok());
}

#[tokio::test]
async fn factory_injected_approval_recorder_handles_approved_always_resolution() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call("call-1", "mutate", json!({"path": "a.txt"})),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let hooks = RuntimeHooks::default().with_tool(Arc::new(TestTool::new("mutate").annotations(
        ToolAnnotations {
            file_edit_hint: true,
            ..ToolAnnotations::default()
        },
    )));
    let recorder = Arc::new(RecordingApprovalRecorder::default());
    let factory = AppServerFactoryBuilder::new(env.paths(), approval_config())
        .with_options(env.options())
        .with_hooks(hooks)
        .with_provider(provider)
        .with_approval_recorder(recorder.clone())
        .build_sync();
    let server_config = ServerConfig::new(env.blob.clone());
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = split(server_io);
    let handle = tokio::spawn(async move { serve(reader, writer, server_config, factory).await });
    let mut client = ProtocolClient::new(client_io);
    client.initialize().await;
    let created = client.call("session/create", json!({})).await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "mutate"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction.id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error, result, ..
            } => Some((*is_error, result.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert!(!tool_end.0);

    let calls = recorder.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let InteractionKind::ToolApproval { tool_name, .. } = &calls[0].kind else {
        panic!("expected tool approval interaction");
    };
    assert_eq!(tool_name, "mutate");

    drop(client);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("server shutdown");
    assert!(joined.unwrap().is_ok());
}

#[tokio::test]
async fn factory_default_backend_reports_accurate_session_info() {
    let env = TestEnv::new();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let factory = AppServerFactoryBuilder::new(
        env.paths(),
        RuntimeConfig {
            model: Some("embed-model".to_string()),
            provider: Some("openai".to_string()),
            permission_mode: Some("default".to_string()),
            thinking: Some("low".to_string()),
            ..RuntimeConfig::default()
        },
    )
    .with_options(env.options())
    .with_hooks(RuntimeHooks::default())
    .with_provider(provider)
    .build_sync();
    let mut backend = factory(loom_app_server::BackendRequest {
        session_id: None,
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .expect("create backend");
    let info = backend.session_info();
    assert_eq!(info.model.as_deref(), Some("embed-model"));
    assert_eq!(info.permission_mode.as_deref(), Some("default"));
    assert_eq!(info.thinking_level.as_deref(), Some("low"));
    assert!(backend.approval_recorder().is_some());
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_thinking_level("high")
        .await
        .unwrap();
    assert_eq!(
        backend.session_info().thinking_level.as_deref(),
        Some("high")
    );
}

#[tokio::test]
async fn injected_user_input_slot_observes_backend_broker() {
    let env = TestEnv::new();
    let slot: loom_runtime::UserInputSlot = Default::default();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let factory = AppServerFactoryBuilder::new(env.paths(), bypass_config("gpt-4o-mini"))
        .with_options(env.options().with_user_input_slot(slot.clone()))
        .with_hooks(RuntimeHooks::default())
        .with_provider(provider)
        .build_sync();
    let mut backend = factory(loom_app_server::BackendRequest {
        session_id: None,
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .expect("create backend");
    assert!(!slot.is_some());
    let broker: Arc<dyn UserInputBroker> = Arc::new(RecordingUserInput::new("yes"));
    backend.set_user_input_broker(Some(broker));
    assert!(slot.is_some());
    backend.set_user_input_broker(None);
    assert!(!slot.is_some());
}

#[test]
fn runtime_approval_recorder_rejects_protected_paths_and_escaping_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let secret_outside = outside.join("secret.txt");
    std::fs::write(&secret_outside, "secret").unwrap();
    let inside_ok = workspace.join("ok.txt");
    std::fs::write(&inside_ok, "ok").unwrap();
    let protected_file = workspace.join("secrets/key.pem");
    std::fs::create_dir_all(protected_file.parent().unwrap()).unwrap();
    std::fs::write(&protected_file, "key").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret_outside, workspace.join("escape_link")).unwrap();
    }

    let recorder = RuntimeApprovalRecorder::new()
        .with_workspace_root(&workspace)
        .with_protected_paths(["secrets/**"]);

    let make_interaction = |id: &str, path: &str, read_only: bool| {
        let mut annotations = ToolAnnotations::default().with_file_edit_hint(!read_only);
        annotations.read_only_hint = read_only;
        PendingInteraction::tool_approval(id, "call-1", "file_op", json!({ "path": path }), None)
            .with_tool_annotations(annotations)
    };

    // Allowed normal workspace file produces a scoped approval that still
    // matches the file.
    let ok_interaction = make_interaction("int-ok", "ok.txt", false);
    let approval = recorder.remember_tool_approval(&ok_interaction).unwrap();
    assert!(approval.matches(&PermissionRequest::new(
        "c2",
        "file_op",
        json!({ "path": "ok.txt" }),
        PermissionMode::default(),
        false,
    )));

    // Protected path is rejected for both remember and availability reason.
    let protected = make_interaction("int-prot", "secrets/key.pem", false);
    assert!(recorder.remember_tool_approval(&protected).is_err());
    assert!(
        recorder
            .always_allow_unavailable_reason(&protected)
            .is_some()
    );

    // Path traversal outside workspace is rejected.
    let traversal = make_interaction("int-trav", "../outside/secret.txt", false);
    assert!(recorder.remember_tool_approval(&traversal).is_err());
    assert!(
        recorder
            .always_allow_unavailable_reason(&traversal)
            .is_some()
    );

    // Symlink escaping workspace is rejected for both mutating and read-only.
    #[cfg(unix)]
    {
        let mut_link = make_interaction("int-sym-w", "escape_link", false);
        assert!(recorder.remember_tool_approval(&mut_link).is_err());
        assert!(
            recorder
                .always_allow_unavailable_reason(&mut_link)
                .is_some()
        );

        let ro_link = make_interaction("int-sym-r", "escape_link", true);
        assert!(recorder.remember_tool_approval(&ro_link).is_err());
        assert!(recorder.always_allow_unavailable_reason(&ro_link).is_some());

        // Even after a valid rule was recorded for `ok.txt`, replacing it with
        // a symlink escaping workspace must stop `matches()` from allowing it.
        std::fs::remove_file(&inside_ok).unwrap();
        std::os::unix::fs::symlink(&secret_outside, &inside_ok).unwrap();
        assert!(!approval.matches(&PermissionRequest::new(
            "c3",
            "file_op",
            json!({ "path": "ok.txt" }),
            PermissionMode::default(),
            false,
        )));
    }
}
