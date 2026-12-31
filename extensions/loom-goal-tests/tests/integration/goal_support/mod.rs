#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostUiBroker, ExtensionUiHandle as HostUiHandle,
    ExtensionUiRequest as HostUiRequest,
};
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ContextTrust, LoomError, Message, ModelEvent,
    ModelProvider, ModelRequest, ModelStream, Role, StopReason, ToolContext, ToolResult, Usage,
};
use loom_protocol::ui::{
    ExtensionUiAction as WireAction, ExtensionUiResponse as WireUiResponse,
    UiDocument as WireUiDocument,
};
use loom_session::{
    EntryKind, ExtensionInputVisibility, ExtensionReadEntry, ExtensionStateSnapshot,
};
use serde_json::{Value, json};
use tempfile::tempdir;

pub const TIMEOUT: Duration = Duration::from_secs(5);

pub fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

pub fn base_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        trust_project: true,
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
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

pub fn goal_config(value: Value) -> Config {
    let mut config = base_config();
    config.extensions.insert("loom-goal".to_string(), value);
    config
}

pub fn config_dir_for(workspace: &Path) -> PathBuf {
    workspace
        .parent()
        .map(|parent| parent.join("loom-config"))
        .unwrap_or_else(|| workspace.join(".loom-config"))
}

pub fn session_with_config(
    workspace: &Path,
    config: Config,
    provider: Arc<dyn ModelProvider>,
) -> CodingSession {
    let options = SessionOptions::new().with_config_dir(config_dir_for(workspace));
    CodingSession::builder(workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap()
}

pub fn resume_with_config(
    workspace: &Path,
    config: Config,
    session_id: &str,
    provider: Arc<dyn ModelProvider>,
) -> CodingSession {
    let options = SessionOptions::new().with_config_dir(config_dir_for(workspace));
    CodingSession::builder(workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .resume(session_id)
        .build()
        .unwrap()
}

pub fn sessions_dir_for(workspace: &Path) -> PathBuf {
    loom_coding_agent::config::project_state_dir(workspace, &config_dir_for(workspace))
        .join("sessions")
}

pub fn session_with(workspace: &Path, provider: Arc<dyn ModelProvider>) -> CodingSession {
    session_with_config(workspace, base_config(), provider)
}

pub fn message_with(
    role: Role,
    content: Vec<ContentBlock>,
    stop_reason: Option<StopReason>,
    usage: Option<Usage>,
) -> Message {
    Message {
        provenance: None,
        provider: None,
        model: None,
        role,
        content,
        stop_reason,
        usage,
    }
}

pub fn text_events_with_usage(text: &str, usage: Option<Usage>) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(message_with(
        Role::Assistant,
        vec![ContentBlock::text(text)],
        Some(StopReason::EndTurn),
        usage,
    ))]
}

pub fn text_events(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

pub fn tool_call_events(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    tool_call_events_with_usage(id, name, arguments, None)
}

pub fn tool_call_events_with_usage(
    id: &str,
    name: &str,
    arguments: Value,
    usage: Option<Usage>,
) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(message_with(
        Role::Assistant,
        vec![ContentBlock::tool_call(id, name, arguments)],
        Some(StopReason::ToolUse),
        usage,
    ))]
}

pub fn error_events(error: LoomError) -> Vec<ModelEvent> {
    vec![ModelEvent::Error(error)]
}

pub fn usage(input_tokens: u64, output_tokens: u64) -> Usage {
    Usage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        reasoning_tokens: None,
        budget_units: None,
    }
}

pub fn assistant_text_with_usage(text: &str, usage: Usage) -> Vec<ModelEvent> {
    text_events_with_usage(text, Some(usage))
}

pub fn assistant_tool_call_with_usage(
    id: &str,
    name: &str,
    arguments: Value,
    usage: Usage,
) -> Vec<ModelEvent> {
    tool_call_events_with_usage(id, name, arguments, Some(usage))
}

pub enum VerifierReply {
    Events(Vec<ModelEvent>),
    Pending(Arc<AtomicBool>),
}

struct PendingTurn {
    started: Option<tokio::sync::oneshot::Sender<()>>,
    dropped: Arc<AtomicBool>,
}

/// Provider that separates tool-bearing agent turns from tool-less auxiliary
/// model jobs (the goal verifier) into independent scripted queues.
pub struct GoalProvider {
    name: String,
    turn: Mutex<VecDeque<Vec<ModelEvent>>>,
    turn_pending: Mutex<VecDeque<PendingTurn>>,
    verifier: Mutex<VecDeque<VerifierReply>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Default for GoalProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl GoalProvider {
    pub fn new() -> Self {
        Self {
            name: "goal-provider".to_string(),
            turn: Mutex::new(VecDeque::new()),
            turn_pending: Mutex::new(VecDeque::new()),
            verifier: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn push_turn(&self, events: Vec<ModelEvent>) {
        self.turn.lock().unwrap().push_back(events);
    }

    pub fn push_text(&self, text: &str) {
        self.push_turn(text_events(text));
    }

    pub fn push_tool_call(&self, id: &str, name: &str, arguments: Value) {
        self.push_turn(tool_call_events(id, name, arguments));
    }

    /// Script a pending agent turn stream; the returned flag is set once the
    /// stream is dropped (for example when the turn is cancelled).
    pub fn push_turn_pending(&self) -> Arc<AtomicBool> {
        let dropped = Arc::new(AtomicBool::new(false));
        self.turn_pending.lock().unwrap().push_back(PendingTurn {
            started: None,
            dropped: dropped.clone(),
        });
        dropped
    }

    /// Script a pending agent turn stream that signals `started` as soon as
    /// `ModelProvider::stream` is entered and sets `dropped` when cancelled.
    pub fn push_turn_pending_with_started(
        &self,
    ) -> (tokio::sync::oneshot::Receiver<()>, Arc<AtomicBool>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        self.turn_pending.lock().unwrap().push_back(PendingTurn {
            started: Some(tx),
            dropped: dropped.clone(),
        });
        (rx, dropped)
    }

    pub fn push_verifier(&self, events: Vec<ModelEvent>) {
        self.verifier
            .lock()
            .unwrap()
            .push_back(VerifierReply::Events(events));
    }

    pub fn push_verifier_text(&self, text: &str) {
        self.push_verifier(text_events(text));
    }

    pub fn push_verifier_text_with_usage(&self, text: &str, usage: Usage) {
        self.push_verifier(text_events_with_usage(text, Some(usage)));
    }

    pub fn push_verifier_error(&self, message: &str) {
        self.push_verifier(error_events(LoomError::provider(message)));
    }

    pub fn push_verifier_tool_call(&self, id: &str, name: &str) {
        self.push_verifier(tool_call_events(id, name, json!({})));
    }

    /// Script a pending verifier stream; the returned flag is set once the
    /// stream is dropped (for example when the job is cancelled).
    pub fn push_verifier_pending(&self) -> Arc<AtomicBool> {
        let dropped = Arc::new(AtomicBool::new(false));
        self.verifier
            .lock()
            .unwrap()
            .push_back(VerifierReply::Pending(dropped.clone()));
        dropped
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn turn_requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| !request.tools.is_empty() && !request.skip_cache_write)
            .cloned()
            .collect()
    }

    pub fn verifier_requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.tools.is_empty() || request.skip_cache_write)
            .cloned()
            .collect()
    }

    pub fn verifier_request_count(&self) -> usize {
        self.verifier_requests().len()
    }
}

struct PendingStream {
    dropped: Arc<AtomicBool>,
}

impl futures::Stream for PendingStream {
    type Item = ModelEvent;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Pending
    }
}

impl Drop for PendingStream {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl ModelProvider for GoalProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests.lock().unwrap().push(request.clone());
        if request.tools.is_empty() || request.skip_cache_write {
            let reply = self.verifier.lock().unwrap().pop_front();
            match reply {
                Some(VerifierReply::Events(events)) => Box::pin(futures::stream::iter(events)),
                Some(VerifierReply::Pending(dropped)) => Box::pin(PendingStream { dropped }),
                None => Box::pin(futures::stream::iter(error_events(LoomError::provider(
                    "no scripted verifier response",
                )))),
            }
        } else {
            if let Some(pending) = self.turn_pending.lock().unwrap().pop_front() {
                if let Some(tx) = pending.started {
                    let _ = tx.send(());
                }
                return Box::pin(PendingStream {
                    dropped: pending.dropped,
                });
            }
            let events =
                self.turn.lock().unwrap().pop_front().unwrap_or_else(|| {
                    error_events(LoomError::provider("no scripted turn response"))
                });
            Box::pin(futures::stream::iter(events))
        }
    }
}

pub fn provider() -> Arc<GoalProvider> {
    Arc::new(GoalProvider::new())
}

pub async fn run_turn(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

pub async fn run_wake(session: &mut CodingSession) -> AgentEndReason {
    session
        .run_wake_turn(Default::default(), CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

pub async fn command(session: &mut CodingSession, args: &str) -> String {
    session.run_command("goal", args).await.unwrap()
}

pub fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

pub async fn call_tool(session: &CodingSession, name: &str, args: Value) -> ToolResult {
    let tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("tool `{name}` not found"));
    let ctx = ToolContext {
        call_id: format!("call-{name}"),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    };
    tool.execute(args, ctx).await
}

pub fn result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn goal_snapshot(session: &CodingSession) -> Option<ExtensionStateSnapshot> {
    let loaded = session.load_session().unwrap();
    loom_session::extension_states(&loaded)
        .unwrap()
        .into_iter()
        .find(|snapshot| snapshot.extension == "loom-goal" && snapshot.key == "goal")
}

/// Current goal value, or `None` when cleared/absent.
pub fn goal(session: &CodingSession) -> Option<Value> {
    let snapshot = goal_snapshot(session)?;
    if snapshot.value.get("cleared").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    Some(snapshot.value)
}

pub fn goal_status(session: &CodingSession) -> Option<String> {
    goal(session)?
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn goal_tokens(session: &CodingSession) -> u64 {
    goal(session)
        .and_then(|value| value.get("tokens_used").and_then(Value::as_u64))
        .unwrap_or(0)
}

pub fn path_entries(session: &CodingSession) -> Vec<EntryKind> {
    let loaded = session.load_session().unwrap();
    loaded
        .current_path()
        .unwrap()
        .into_iter()
        .map(|entry| entry.kind.clone())
        .collect()
}

pub fn all_entries(session: &CodingSession) -> Vec<EntryKind> {
    session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.kind)
        .collect()
}

pub fn verification_records(session: &CodingSession) -> Vec<Value> {
    let loaded = session.load_session().unwrap();
    loom_session::read_extension_entries(&loaded, "loom-goal", Some("goal"), None)
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry {
            ExtensionReadEntry::Custom { data, .. } => {
                (data.get("kind").and_then(Value::as_str) == Some("verification")).then_some(data)
            }
            ExtensionReadEntry::State { .. } => None,
            ExtensionReadEntry::Content { .. } => None,
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct ExtensionInputRecord {
    pub extension: String,
    pub source: String,
    pub trigger: String,
    pub visibility: ExtensionInputVisibility,
    pub key: String,
    pub message: Message,
}

pub fn extension_inputs(session: &CodingSession) -> Vec<ExtensionInputRecord> {
    path_entries(session)
        .into_iter()
        .filter_map(|entry| match entry {
            EntryKind::ExtensionInput {
                extension,
                source,
                trigger,
                visibility,
                idempotency_key,
                message,
            } => Some(ExtensionInputRecord {
                extension,
                source,
                trigger,
                visibility,
                key: idempotency_key,
                message,
            }),
            _ => None,
        })
        .collect()
}

pub fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn request_text(request: &ModelRequest) -> String {
    request
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n---\n")
}

pub fn context_messages(request: &ModelRequest) -> Vec<&Message> {
    assert!(
        !request.messages.iter().any(|message| {
            message.provenance.as_ref().is_some_and(|provenance| {
                provenance.source == "extension:loom-goal"
                    && matches!(provenance.kind.as_str(), "goal_objective" | "goal_reminder")
            })
        }),
        "goal request_context items must live in ephemeral_tail, not S1+S2 messages"
    );
    request
        .ephemeral_tail
        .iter()
        .filter(|message| {
            message.provenance.as_ref().is_some_and(|provenance| {
                provenance.source == "extension:loom-goal"
                    && matches!(provenance.kind.as_str(), "goal_objective" | "goal_reminder")
            })
        })
        .collect()
}

pub async fn wait_goal<F>(session: &CodingSession, mut predicate: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if let Some(value) = goal(session)
            && predicate(&value)
        {
            return value;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "goal state did not satisfy predicate; last: {:?}; records: {:?}",
                goal(session),
                verification_records(session)
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub async fn wait_status(session: &CodingSession, status: &str) -> Value {
    wait_goal(session, |value| {
        value.get("status").and_then(Value::as_str) == Some(status)
    })
    .await
}

pub async fn wait_until<F>(mut predicate: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if predicate() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("condition did not become true before timeout");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Scriptable mock host UI broker for `/goal edit` tests.
pub struct MockUiBroker {
    response: Mutex<WireUiResponse>,
    pub shows: Mutex<Vec<HostUiRequest>>,
}

impl MockUiBroker {
    pub fn submitted(values: Value) -> Arc<Self> {
        let map: BTreeMap<String, Value> = match values {
            Value::Object(map) => map.into_iter().collect(),
            Value::Null => BTreeMap::new(),
            other => panic!("submitted values must be an object, got {other}"),
        };
        Arc::new(Self {
            response: Mutex::new(WireUiResponse {
                action: WireAction::Submitted,
                action_id: None,
                values: map,
            }),
            shows: Mutex::new(Vec::new()),
        })
    }

    pub fn cancelled() -> Arc<Self> {
        Arc::new(Self {
            response: Mutex::new(WireUiResponse {
                action: WireAction::Cancelled,
                action_id: None,
                values: BTreeMap::new(),
            }),
            shows: Mutex::new(Vec::new()),
        })
    }

    pub fn show_count(&self) -> usize {
        self.shows.lock().unwrap().len()
    }
}

#[async_trait]
impl HostUiBroker for MockUiBroker {
    async fn show(&self, request: HostUiRequest) -> Result<HostUiHandle, LoomError> {
        let mut shows = self.shows.lock().unwrap();
        shows.push(request.clone());
        Ok(HostUiHandle {
            request_id: format!("goal-ui-{}", shows.len()),
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _handle: &HostUiHandle,
        _document: WireUiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &HostUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &HostUiHandle) -> Result<WireUiResponse, LoomError> {
        Ok(self.response.lock().unwrap().clone())
    }
}

pub fn assert_provenance(message: &Message, kind: &str) {
    let provenance = message.provenance.as_ref().expect("context provenance");
    assert_eq!(provenance.source, "extension:loom-goal");
    assert_eq!(provenance.trust, ContextTrust::Untrusted);
    assert_eq!(provenance.kind, kind);
}
