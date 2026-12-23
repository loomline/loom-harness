#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::Stream;
use loom_coding_agent::config::{
    Config, ModelOverride, SubagentDefinitionConfig, SubagentSettings,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Role, StopReason, Usage,
};
use loom_session::{EntryKind, SessionStore};
use serde_json::Value;
use tempfile::tempdir;
use tokio::sync::Notify;

pub fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

pub fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    add_model(&mut config, "test-model");
    config
}

pub fn add_model(config: &mut Config, model: &str) {
    config.models.insert(
        model.to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
}

pub fn add_child_model_definition(
    config: &mut Config,
    name: &str,
    model: &str,
    definition: SubagentDefinitionConfig,
) {
    add_model(config, model);
    config.subagents.insert(name.to_string(), definition);
}

pub fn worker_definition(model: &str) -> SubagentDefinitionConfig {
    SubagentDefinitionConfig {
        description: "background worker".to_string(),
        model: Some(model.to_string()),
        ..SubagentDefinitionConfig::default()
    }
}

pub fn default_background_settings(enabled: bool) -> SubagentSettings {
    SubagentSettings {
        default_background: Some(enabled),
        ..SubagentSettings::default()
    }
}

pub fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

pub fn assistant_calls(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
    let content = calls
        .into_iter()
        .map(|(id, name, arguments)| ContentBlock::tool_call(id, name, arguments))
        .collect();
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content,
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage::default()),
    })]
}

pub fn tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    assistant_calls(vec![(id, name, arguments)])
}

pub fn provider_error(message: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Error(loom_core::LoomError::new(
        loom_core::ErrorKind::InvalidRequest,
        message,
    ))]
}

pub fn all_text(message: &Message) -> String {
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

pub fn user_texts(request: &ModelRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(all_text)
        .collect()
}

pub fn tool_names(request: &ModelRequest) -> Vec<&str> {
    request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}

pub fn child_session_id(result_text: &str) -> String {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .expect("delegate result names the child session")
        .trim()
        .to_string()
}

pub fn tool_result_text(session: &CodingSession, tool_name: &str) -> String {
    let projected = session.project().unwrap();
    for message in projected
        .iter()
        .rev()
        .filter(|message| message.role == Role::Tool)
    {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name: name,
                content,
                ..
            } = block
                && name.as_deref() == Some(tool_name)
            {
                let text: String = content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return text;
            }
        }
    }
    panic!("no tool result for `{tool_name}`");
}

pub async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

pub fn session_entries(session: &CodingSession) -> Vec<EntryKind> {
    let loaded = session
        .store()
        .load(session.session_id())
        .expect("load session");
    loaded.entries.into_iter().map(|entry| entry.kind).collect()
}

pub fn notification_entries(
    entries: &[EntryKind],
) -> Vec<(
    &str,
    loom_session::SubagentNotificationKind,
    &str,
    Option<&str>,
)> {
    entries
        .iter()
        .filter_map(|kind| match kind {
            EntryKind::SubagentNotification {
                child_session_id,
                kind,
                text,
                definition,
                ..
            } => Some((
                child_session_id.as_str(),
                *kind,
                text.as_str(),
                definition.as_deref(),
            )),
            _ => None,
        })
        .collect()
}

pub fn status_records(entries: &[EntryKind]) -> Vec<Value> {
    entries
        .iter()
        .filter_map(|kind| match kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent"
                && data.get("record").and_then(Value::as_str) == Some("status") =>
            {
                Some(data.clone())
            }
            _ => None,
        })
        .collect()
}

pub fn child_metadata(entries: &[EntryKind]) -> Option<Value> {
    entries.iter().find_map(|kind| match kind {
        EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } if namespace == "subagent"
            && data.get("child_session_id").is_none()
            && data.get("parent_session_id").is_some()
            && !data
                .get("record")
                .is_some_and(|record| record.as_str() != Some("child_metadata")) =>
        {
            Some(data.clone())
        }
        _ => None,
    })
}

pub fn load_entries(store: &Arc<dyn SessionStore>, session_id: &str) -> Vec<EntryKind> {
    store
        .load(session_id)
        .map(|session| {
            session
                .entries
                .into_iter()
                .map(|entry| entry.kind)
                .collect()
        })
        .unwrap_or_default()
}

pub async fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut check: F) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub async fn wait_for_notification(
    store: &Arc<dyn SessionStore>,
    parent_session_id: &str,
    kind: loom_session::SubagentNotificationKind,
    timeout: Duration,
) -> EntryKind {
    let found = wait_until(timeout, || {
        load_entries(store, parent_session_id).iter().any(
            |entry| matches!(entry, EntryKind::SubagentNotification { kind: k, .. } if *k == kind),
        )
    })
    .await;
    assert!(found, "notification {kind:?} was not delivered");
    load_entries(store, parent_session_id)
        .into_iter()
        .rev()
        .find(
            |entry| matches!(entry, EntryKind::SubagentNotification { kind: k, .. } if *k == kind),
        )
        .unwrap()
}

pub async fn wait_for_notification_count(
    store: &Arc<dyn SessionStore>,
    parent_session_id: &str,
    kind: loom_session::SubagentNotificationKind,
    count: usize,
    timeout: Duration,
) -> Vec<EntryKind> {
    let found = wait_until(timeout, || {
        notification_count(store, parent_session_id, kind) >= count
    })
    .await;
    assert!(
        found,
        "expected {count} {kind:?} notifications, got {}",
        notification_count(store, parent_session_id, kind)
    );
    load_entries(store, parent_session_id)
        .into_iter()
        .filter(
            |entry| matches!(entry, EntryKind::SubagentNotification { kind: k, .. } if *k == kind),
        )
        .collect()
}

fn notification_count(
    store: &Arc<dyn SessionStore>,
    parent_session_id: &str,
    kind: loom_session::SubagentNotificationKind,
) -> usize {
    load_entries(store, parent_session_id)
        .iter()
        .filter(
            |entry| matches!(entry, EntryKind::SubagentNotification { kind: k, .. } if *k == kind),
        )
        .count()
}

/// Provider that routes responses by requested model so parent and background
/// child requests never race for a FIFO script. Supports gating and pending
/// streams for deterministic background tests.
pub struct RoutingProvider {
    name: String,
    queues: Mutex<HashMap<String, VecDeque<Vec<ModelEvent>>>>,
    requests: Mutex<Vec<ModelRequest>>,
    gates: Mutex<HashMap<String, Arc<Notify>>>,
    pending: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl RoutingProvider {
    pub fn new() -> Self {
        Self {
            name: "routing".to_string(),
            queues: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            gates: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn push(&self, model: &str, events: Vec<ModelEvent>) {
        self.queues
            .lock()
            .unwrap()
            .entry(model.to_string())
            .or_default()
            .push_back(events);
    }

    pub fn push_text(&self, model: &str, text: &str) {
        self.push(model, assistant_text(text));
    }

    pub fn push_calls(&self, model: &str, calls: Vec<(&str, &str, Value)>) {
        self.push(model, assistant_calls(calls));
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn requests_for(&self, model: &str) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.model == model)
            .cloned()
            .collect()
    }

    pub fn request_count(&self, model: &str) -> usize {
        self.requests_for(model).len()
    }

    /// Hold the next request for `model` until `release_gate(model)`.
    pub fn gate_next(&self, model: &str) {
        self.gates
            .lock()
            .unwrap()
            .insert(model.to_string(), Arc::new(Notify::new()));
    }

    pub fn release_gate(&self, model: &str) {
        if let Some(notify) = self.gates.lock().unwrap().remove(model) {
            notify.notify_one();
        }
    }

    /// Make the next request for `model` stay pending forever (until
    /// cancelled). Returns a flag set when the pending stream is dropped.
    pub fn pending_forever(&self, model: &str) -> Arc<AtomicBool> {
        let dropped = Arc::new(AtomicBool::new(false));
        self.pending
            .lock()
            .unwrap()
            .insert(model.to_string(), dropped.clone());
        dropped
    }
}

impl ModelProvider for RoutingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let model = request.model.clone();
        self.requests.lock().unwrap().push(request);
        if let Some(dropped) = self.pending.lock().unwrap().remove(&model) {
            return Box::pin(PendingStream { dropped });
        }
        let gate = self.gates.lock().unwrap().get(&model).cloned();
        let events = self
            .queues
            .lock()
            .unwrap()
            .get_mut(&model)
            .and_then(|queue| queue.pop_front())
            .unwrap_or_else(|| {
                vec![ModelEvent::Error(loom_core::LoomError::provider(format!(
                    "no routing response for model `{model}`"
                )))]
            });
        match gate {
            Some(notify) => Box::pin(futures::stream::unfold(
                (notify, false, VecDeque::from(events)),
                |(notify, waited, mut queue)| async move {
                    if !waited {
                        notify.notified().await;
                    }
                    let event = queue.pop_front()?;
                    Some((event, (notify, true, queue)))
                },
            )),
            None => Box::pin(futures::stream::iter(events)),
        }
    }
}

struct PendingStream {
    dropped: Arc<AtomicBool>,
}

impl Stream for PendingStream {
    type Item = ModelEvent;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Pending
    }
}

impl Drop for PendingStream {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

pub fn definition_config(
    description: &str,
    model: Option<&str>,
    tools: Option<Vec<&str>>,
    disallowed: Vec<&str>,
) -> SubagentDefinitionConfig {
    SubagentDefinitionConfig {
        description: description.to_string(),
        model: model.map(str::to_string),
        tools: tools.map(|tools| tools.into_iter().map(str::to_string).collect()),
        disallowed_tools: disallowed.into_iter().map(str::to_string).collect(),
        ..SubagentDefinitionConfig::default()
    }
}

pub fn workspace_path(workspace: &Path) -> PathBuf {
    workspace.to_path_buf()
}

pub fn default_background_config(default_background: bool) -> Config {
    let mut config = test_config();
    config.subagent = default_background_settings(default_background);
    config
}
