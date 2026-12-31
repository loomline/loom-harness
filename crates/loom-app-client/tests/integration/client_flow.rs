use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, CursorAdvance, EventStream, InteractionKind,
    InteractionResolution, InteractionResolveStatus, MessageDelta, ModelSummary,
    PendingInteractions, PromptContent, SessionCursor, SessionEvent, SessionEventParams,
    SessionInfo, SessionListEntry, SessionStatus, StreamingBehavior, connect_stream, methods,
};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_artifacts::BlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ArtifactRef as CoreArtifactRef, CancellationToken,
    ContentBlock, ErrorKind, LoomError, Message, MessageDelta as CoreMessageDelta,
    PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest, Role, StopReason,
    ToolResult, Usage,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio::time::timeout;

#[derive(Clone)]
enum Behavior {
    Script,
    Approval { call_id: String, tool_name: String },
}

struct NoBlobs;

#[async_trait]
impl BlobStore for NoBlobs {
    async fn put(&self, _bytes: Vec<u8>) -> Result<CoreArtifactRef, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "blob store unused"))
    }

    async fn len(&self, _artifact: &CoreArtifactRef) -> Result<u64, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "blob store unused"))
    }

    async fn read(
        &self,
        _artifact: &CoreArtifactRef,
        _offset: usize,
        _limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "blob store unused"))
    }
}

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct MiniBackend {
    session_id: String,
    store: Arc<FileSessionStore>,
    model: Option<String>,
    thinking_level: Option<String>,
    permission_mode: Option<String>,
    broker: Option<Arc<dyn PermissionBroker>>,
    behaviors: Arc<Mutex<VecDeque<Behavior>>>,
}

fn assistant_message(text: &str, usage: Usage) -> Message {
    let mut message = Message::assistant_text(text);
    message.stop_reason = Some(StopReason::EndTurn);
    message.usage = Some(usage);
    message
}

#[async_trait]
impl SessionBackend for MiniBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.broker = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;
        let behavior = self
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Behavior::Script);
        let usage = Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        };
        let mut emit = |event: AgentEvent| on_event(&event);
        match behavior {
            Behavior::Script => {
                let message = assistant_message("hello back", usage);
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                emit(AgentEvent::MessageStart {
                    message: Message::assistant(Vec::new()),
                });
                emit(AgentEvent::MessageUpdate {
                    delta: CoreMessageDelta::TextDelta {
                        index: 0,
                        delta: "hello ".to_string(),
                    },
                });
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                });
                self.store
                    .append(&self.session_id, EntryKind::Message { message })?;
                emit(AgentEvent::TurnEnd { turn: 0 });
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
            Behavior::Approval { call_id, tool_name } => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: json!({"path": "x"}),
                });
                let broker = self.broker.clone().ok_or_else(|| {
                    LoomError::new(ErrorKind::Internal, "permission broker not installed")
                })?;
                let request = PermissionRequest::new(
                    call_id.clone(),
                    tool_name.clone(),
                    json!({"path": "x"}),
                    PermissionMode::default(),
                    false,
                );
                let decision = broker.request_approval(&request).await;
                let allowed = matches!(decision, PermissionDecision::Allow);
                let result = if allowed {
                    ToolResult::text("tool-ok")
                } else {
                    ToolResult::error("tool-denied")
                };
                emit(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call_id,
                    tool_name,
                    result,
                    is_error: !allowed,
                });
                let text = if allowed { "approved" } else { "denied" };
                let message = assistant_message(text, usage);
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                });
                self.store
                    .append(&self.session_id, EntryKind::Message { message })?;
                emit(AgentEvent::TurnEnd { turn: 0 });
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
        }
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = SessionInfo::default();
        info.model = self.model.clone();
        info.permission_mode = self.permission_mode.clone();
        info.thinking_level = self.thinking_level.clone();
        info
    }

    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for MiniBackend {
    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.model = Some(model.to_string());
        Ok(())
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        self.permission_mode = Some(mode.to_string());
        Ok(())
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        self.thinking_level = Some(level.to_string());
        Ok(())
    }

    fn models(&self) -> Vec<ModelSummary> {
        vec![ModelSummary {
            id: "mini-model".to_string(),
            provider: "mini".to_string(),
            api: None,
            context_window: 8192,
            max_output_tokens: 1024,
            capabilities: None,
            pricing: None,
            base_url_override: None,
            context_window_overridden: None,
        }]
    }
}

struct TestEnv {
    _tmp: TempDir,
    behaviors: Arc<Mutex<VecDeque<Behavior>>>,
    factory: BackendFactory,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        let behaviors = Arc::new(Mutex::new(VecDeque::new()));
        let factory_behaviors = behaviors.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            let store = Arc::new(FileSessionStore::new(root.clone()));
            let session_id = match request.session_id {
                Some(session_id) => {
                    store.load(&session_id)?;
                    session_id
                }
                None => store.create()?.id,
            };
            let backend: Box<dyn SessionBackend> = Box::new(MiniBackend {
                session_id,
                store,
                model: request.model.or_else(|| Some("mini-model".to_string())),
                thinking_level: None,
                permission_mode: None,
                broker: None,
                behaviors: factory_behaviors.clone(),
            });
            Ok(backend)
        });
        Self {
            _tmp: tmp,
            behaviors,
            factory,
        }
    }

    fn push_behavior(&self, behavior: Behavior) {
        self.behaviors.lock().unwrap().push_back(behavior);
    }
}

struct Harness {
    client: AppClient,
    events: EventStream,
    server: JoinHandle<Result<(), LoomError>>,
}

impl Harness {
    async fn stop(self) {
        let Harness {
            client,
            events,
            server,
        } = self;
        drop(client);
        drop(events);
        timeout(Duration::from_secs(5), server)
            .await
            .expect("server shutdown timeout")
            .expect("server join")
            .expect("serve result");
    }
}

async fn spawn_server(env: &TestEnv) -> Harness {
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let config = ServerConfig::new(Arc::new(NoBlobs));
    let factory = env.factory.clone();
    let server = tokio::spawn(serve(server_reader, server_writer, config, factory));
    let (client, events) = connect_stream(client_io, ClientConfig::new("flow-client", "0.1.0"))
        .await
        .expect("connect");
    Harness {
        client,
        events,
        server,
    }
}

async fn next_session_event(events: &mut EventStream) -> SessionEventParams {
    let event = timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("event timeout")
        .expect("event stream closed");
    match event {
        ClientEvent::Session(params) => params,
        ClientEvent::ExtensionUiShow(_)
        | ClientEvent::ExtensionUiUpdate(_)
        | ClientEvent::ExtensionUiClose(_)
        | ClientEvent::ExtensionUiResourceMessage(_) => panic!("unexpected extension UI event"),
        ClientEvent::Notification { method, .. } => {
            panic!("unexpected notification {method}")
        }
        ClientEvent::ProtocolError(error) => panic!("protocol error: {error:?}"),
        ClientEvent::Disconnected(detail) => panic!("disconnected: {detail:?}"),
    }
}

fn content_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn message_text(message: &Message) -> String {
    content_text(&message.content)
}

#[tokio::test]
async fn client_flow_against_real_server() {
    let env = TestEnv::new();
    let mut harness = spawn_server(&env).await;
    let client = harness.client.clone();

    let initialized = client.initialize().await.expect("initialize");
    assert_eq!(
        initialized.protocol_version,
        loom_app_client::PROTOCOL_VERSION
    );
    assert_eq!(initialized.server_info.name, "loom-app-server");
    assert!(!initialized.server_info.version.is_empty());
    assert!(initialized.capabilities.attachments);
    assert!(
        initialized
            .capabilities
            .methods
            .iter()
            .any(|method| method == methods::SESSION_PROMPT)
    );

    let created = client.session_create(None).await.expect("session create");
    let session_id = created.session_id;
    let loaded = client
        .session_load(&session_id)
        .await
        .expect("session load");
    let initial_snapshot = loaded.snapshot;
    assert_eq!(initial_snapshot.session_id, session_id);
    assert_eq!(initial_snapshot.seq, 0);
    assert_eq!(initial_snapshot.status, SessionStatus::Idle);
    assert!(initial_snapshot.messages.is_empty());
    assert!(initial_snapshot.pending_interactions.is_empty());
    assert_eq!(initial_snapshot.info.model.as_deref(), Some("mini-model"));

    let models = client.model_list(None).await.expect("model list");
    assert_eq!(models.models.len(), 1);
    assert_eq!(models.models[0].id, "mini-model");

    let mut cursor = SessionCursor::from_snapshot(&initial_snapshot);
    let mut pending = PendingInteractions::from_snapshot(&initial_snapshot);

    let prompt = client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "hello".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .expect("session prompt");
    assert!(!prompt.queued);
    assert!(prompt.turn_id.is_some());

    let mut first_events = Vec::new();
    loop {
        let params = next_session_event(&mut harness.events).await;
        if matches!(params.event, SessionEvent::UiPromptStateChanged { .. }) {
            assert_eq!(cursor.advance(&params), CursorAdvance::Transient);
            continue;
        }
        assert_eq!(cursor.advance(&params), CursorAdvance::Advanced);
        assert!(!pending.apply(&params.event));
        let done = matches!(params.event, SessionEvent::AgentEnd { .. });
        first_events.push(params);
        if done {
            break;
        }
    }
    assert_eq!(cursor.seq, first_events.last().expect("events").seq);
    let mut saw_agent_start = false;
    let mut saw_turn_start = false;
    let mut saw_delta = false;
    let mut saw_assistant_end = false;
    let mut saw_turn_end = false;
    for params in &first_events {
        match &params.event {
            SessionEvent::AgentStart => saw_agent_start = true,
            SessionEvent::TurnStart { .. } => saw_turn_start = true,
            SessionEvent::MessageDelta { delta, .. } => {
                if let MessageDelta::TextDelta { delta, .. } = delta
                    && delta == "hello "
                {
                    saw_delta = true;
                }
            }
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                assert_eq!(message_text(message), "hello back");
                saw_assistant_end = true;
            }
            SessionEvent::TurnEnd { .. } => saw_turn_end = true,
            SessionEvent::AgentEnd { reason } => {
                assert_eq!(reason, &AgentEndReason::Completed);
            }
            _ => {}
        }
    }
    assert!(saw_agent_start);
    assert!(saw_turn_start);
    assert!(saw_delta);
    assert!(saw_assistant_end);
    assert!(saw_turn_end);

    let loaded = client
        .session_load(&session_id)
        .await
        .expect("load after prompt");
    let snapshot = loaded.snapshot;
    assert_eq!(snapshot.seq, cursor.seq);
    assert_eq!(snapshot.status, SessionStatus::Idle);
    assert_eq!(snapshot.messages.len(), 2);
    assert!(
        snapshot
            .messages
            .iter()
            .all(|message| message.entry_id.is_some())
    );
    assert_eq!(message_text(&snapshot.messages[0].message), "hello");
    assert_eq!(message_text(&snapshot.messages[1].message), "hello back");
    assert!(pending.is_empty());

    let thinking = client
        .session_set_thinking(&session_id, "high")
        .await
        .expect("set thinking");
    assert_eq!(thinking.session_id, session_id);
    assert_eq!(thinking.thinking_level, "high");
    let state_event = next_session_event(&mut harness.events).await;
    match &state_event.event {
        SessionEvent::StateChanged { info } => {
            assert_eq!(info.thinking_level.as_deref(), Some("high"));
        }
        other => panic!("expected state_changed, got {other:?}"),
    }
    assert_eq!(cursor.advance(&state_event), CursorAdvance::Advanced);
    assert!(!pending.apply(&state_event.event));
    let loaded = client
        .session_load(&session_id)
        .await
        .expect("load after thinking");
    assert_eq!(loaded.snapshot.seq, cursor.seq);
    assert_eq!(loaded.snapshot.info.thinking_level.as_deref(), Some("high"));

    let replay_from = SessionCursor::from_snapshot(&initial_snapshot);
    let subscribed = client
        .session_subscribe(&session_id, Some(&replay_from))
        .await
        .expect("subscribe");
    assert!(subscribed.replayed);
    assert_eq!(subscribed.snapshot.seq, cursor.seq);
    assert_eq!(subscribed.snapshot.log_epoch, replay_from.log_epoch);
    let mut replay_cursor = replay_from.clone();
    let replay_count = subscribed.snapshot.seq;
    for expected_seq in 1..=replay_count {
        let params = next_session_event(&mut harness.events).await;
        assert_eq!(params.seq, expected_seq);
        assert_eq!(replay_cursor.advance(&params), CursorAdvance::Advanced);
    }
    assert_eq!(replay_cursor.seq, subscribed.snapshot.seq);

    let resume_from = SessionCursor::new(
        session_id.clone(),
        initial_snapshot.log_epoch,
        cursor.seq - 2,
    );
    let resumed = client.session_resume(&resume_from).await.expect("resume");
    assert!(resumed.replayed);
    assert_eq!(resumed.snapshot.seq, cursor.seq);
    let mut resume_cursor = resume_from.clone();
    for expected_seq in (resume_from.seq + 1)..=cursor.seq {
        let params = next_session_event(&mut harness.events).await;
        assert_eq!(params.seq, expected_seq);
        assert_eq!(resume_cursor.advance(&params), CursorAdvance::Advanced);
    }

    env.push_behavior(Behavior::Approval {
        call_id: "call-1".to_string(),
        tool_name: "write".to_string(),
    });
    let prompt = client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "please write".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .expect("approval prompt");
    assert!(!prompt.queued);
    let (interaction_id, interaction) = loop {
        let params = next_session_event(&mut harness.events).await;
        if matches!(params.event, SessionEvent::UiPromptStateChanged { .. }) {
            assert_eq!(cursor.advance(&params), CursorAdvance::Transient);
            continue;
        }
        assert_eq!(cursor.advance(&params), CursorAdvance::Advanced);
        let changed = pending.apply(&params.event);
        match &params.event {
            SessionEvent::InteractionPending { interaction } => {
                assert!(changed);
                assert_eq!(pending.len(), 1);
                assert_eq!(pending.get(&interaction.id), Some(interaction));
                match &interaction.kind {
                    InteractionKind::ToolApproval {
                        call_id, tool_name, ..
                    } => {
                        assert_eq!(call_id, "call-1");
                        assert_eq!(tool_name, "write");
                    }
                    other => panic!("unexpected interaction kind: {other:?}"),
                }
                break (interaction.id.clone(), interaction.clone());
            }
            _ => assert!(!changed),
        }
    };

    let resolved = client
        .interaction_resolve_for(&interaction, InteractionResolution::approved())
        .await
        .expect("resolve interaction");
    assert_eq!(resolved.interaction_id, interaction_id);
    assert_eq!(resolved.status, InteractionResolveStatus::Resolved);

    let mut saw_resolved = false;
    let mut tool_is_error = None;
    let mut tool_output = None;
    let mut assistant_after = None;
    loop {
        let params = next_session_event(&mut harness.events).await;
        if matches!(params.event, SessionEvent::UiPromptStateChanged { .. }) {
            assert_eq!(cursor.advance(&params), CursorAdvance::Transient);
            continue;
        }
        assert_eq!(cursor.advance(&params), CursorAdvance::Advanced);
        let changed = pending.apply(&params.event);
        match &params.event {
            SessionEvent::InteractionResolved {
                interaction_id: id,
                resolution,
            } => {
                assert!(changed);
                assert_eq!(id, &interaction_id);
                assert_eq!(resolution, &InteractionResolution::approved());
                saw_resolved = true;
            }
            SessionEvent::ToolEnd {
                tool_call_id,
                is_error,
                result,
                ..
            } => {
                assert!(!changed);
                assert_eq!(tool_call_id, "call-1");
                tool_is_error = Some(*is_error);
                tool_output = Some(content_text(&result.content));
            }
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                assert!(!changed);
                assistant_after = Some(message_text(message));
            }
            SessionEvent::AgentEnd { reason } => {
                assert_eq!(reason, &AgentEndReason::Completed);
                break;
            }
            _ => assert!(!changed),
        }
    }
    assert!(saw_resolved);
    assert_eq!(tool_is_error, Some(false));
    assert_eq!(tool_output.as_deref(), Some("tool-ok"));
    assert_eq!(assistant_after.as_deref(), Some("approved"));
    assert!(pending.is_empty());

    let loaded = client
        .session_load(&session_id)
        .await
        .expect("load after approval");
    assert_eq!(loaded.snapshot.seq, cursor.seq);
    assert_eq!(loaded.snapshot.messages.len(), 4);
    assert!(loaded.snapshot.pending_interactions.is_empty());
    assert!(
        loaded
            .snapshot
            .messages
            .iter()
            .all(|message| message.entry_id.is_some())
    );
    assert_eq!(
        message_text(&loaded.snapshot.messages[3].message),
        "approved"
    );
    assert!(PendingInteractions::from_snapshot(&loaded.snapshot).is_empty());

    let renamed = client
        .session_set_name(&session_id, "Flow session")
        .await
        .expect("set name");
    assert_eq!(renamed.session_id, session_id);
    assert_eq!(renamed.name, "Flow session");
    let name_event = next_session_event(&mut harness.events).await;
    match &name_event.event {
        SessionEvent::StateChanged { info } => {
            assert_eq!(info.name.as_deref(), Some("Flow session"));
        }
        other => panic!("expected state_changed, got {other:?}"),
    }
    assert_eq!(cursor.advance(&name_event), CursorAdvance::Advanced);

    let list = client.session_list().await.expect("session list");
    let entry: &SessionListEntry = list
        .sessions
        .iter()
        .find(|entry| entry.session_id == session_id)
        .expect("session listed");
    assert_eq!(entry.name.as_deref(), Some("Flow session"));
    assert_eq!(entry.message_count, 4);
    assert!(entry.entry_count >= 5);
    assert!(entry.leaf.is_some());

    drop(client);
    harness.stop().await;
}
