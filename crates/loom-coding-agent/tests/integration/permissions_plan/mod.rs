use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use loom_coding_agent::config::{Config, ModelOverride, resolved_permission_mode};
use loom_coding_agent::repl::{CommandAction, handle_command, run_repl_with_lines_mode, usage};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, InteractionKind,
    InteractionResolution, Message, ModelEvent, ModelProvider, PermissionBroker,
    PermissionDecision, PermissionMode, PermissionRequest, Role, StopReason,
};
use loom_session::{
    EntryKind, FileSessionStore, SessionEntry, SessionStore, latest_prompt_snapshot,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config_with_mode(mode: Option<&str>) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: mode.map(str::to_string),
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

fn test_config() -> Config {
    test_config_with_mode(None)
}

fn config_with_mode(mode: &str) -> Config {
    test_config_with_mode(Some(mode))
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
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

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

async fn run_turn(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn results_from_messages(messages: &[Message]) -> Vec<(String, bool, String)> {
    let mut results = Vec::new();
    for message in messages {
        if message.role != Role::Tool {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((tool_name.clone().unwrap_or_default(), *is_error, text));
            }
        }
    }
    results
}

fn tool_results(session: &CodingSession) -> Vec<(String, bool, String)> {
    results_from_messages(&session.project().unwrap())
}

struct RecordingBroker {
    decision: PermissionDecision,
    requests: Mutex<Vec<PermissionRequest>>,
}

impl RecordingBroker {
    fn new(decision: PermissionDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<PermissionRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait]
impl PermissionBroker for RecordingBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        self.decision.clone()
    }
}

fn install_broker(session: &mut CodingSession, broker: &Arc<RecordingBroker>) {
    let dynamic: Arc<dyn PermissionBroker> = broker.clone();
    session.set_permission_broker(Some(dynamic));
}

fn assert_plan_context(request: &loom_core::ModelRequest, contents: &str) {
    let system = request.system.as_deref().unwrap_or_default();
    assert!(
        !system.contains("# Plan\n"),
        "mutable plan must stay out of S0:\n{system}"
    );
    assert!(
        !system.contains(contents),
        "plan contents must stay out of S0:\n{system}"
    );
    assert!(
        !request.messages.iter().any(|message| {
            message
                .provenance
                .as_ref()
                .is_some_and(|prov| prov.source == "coding_agent:plan")
        }),
        "plan context must live in ephemeral_tail, not S1+S2 messages:\n{:?}",
        request.messages
    );
    let plan_messages: Vec<&Message> = request
        .ephemeral_tail
        .iter()
        .filter(|message| {
            message.provenance.as_ref().is_some_and(|prov| {
                prov.source == "coding_agent:plan"
                    && prov.trust == loom_core::ContextTrust::Trusted
                    && prov.kind == "plan_context"
            })
        })
        .collect();
    assert_eq!(
        plan_messages.len(),
        1,
        "expected one plan request_context item in ephemeral_tail:\n{:?}",
        request.ephemeral_tail
    );
    let text = plan_messages[0]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Current plan ("),
        "unexpected plan context:\n{text}"
    );
    assert!(text.contains(contents), "missing plan contents:\n{text}");
}

mod enforcement;
mod plan_and_repl;
