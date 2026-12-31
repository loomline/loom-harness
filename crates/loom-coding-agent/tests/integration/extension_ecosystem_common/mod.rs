//! Shared helpers for extension ecosystem integration tests.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_coding_agent::config::{CompactionSettings, Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Message, ModelEvent,
    ModelProvider, Role, StopReason,
};
use loom_protocol::ExtensionStateSnapshot;
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::Value;
use tempfile::tempdir;

pub const WAIT: Duration = Duration::from_secs(3);

pub fn test_config() -> Config {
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

pub fn compact_config() -> Config {
    let mut config = test_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    config
}

pub fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

pub fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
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

pub fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

pub fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

pub fn write_script(workspace: &Path, name: &str, contents: &str) {
    write_file(
        &workspace.join(".loom").join("extensions").join(name),
        contents,
    );
}

pub fn write_package(workspace: &Path, name: &str, requires: &[&str], source: &str) {
    let tokens = requires
        .iter()
        .map(|token| format!("\"{token}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let manifest = format!("name = \"{name}\"\nversion = \"0.1.0\"\nrequires = [{tokens}]\n");
    let dir = workspace.join(".loom").join("extensions").join(name);
    write_file(&dir.join("manifest.toml"), &manifest);
    write_file(&dir.join("main.lua"), source);
}

pub fn session_with_provider(
    workspace: &Path,
    config: Config,
    provider: Arc<dyn ModelProvider>,
) -> CodingSession {
    CodingSession::builder(workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap()
}

pub fn session(workspace: &Path, config: Config, responses: Vec<Vec<ModelEvent>>) -> CodingSession {
    session_with_provider(
        workspace,
        config,
        Arc::new(ScriptedProvider::new(responses)),
    )
}

pub fn empty_provider() -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::new(Vec::new()))
}

pub async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    run_with_events(session, input).await.0
}

pub async fn run_with_events(
    session: &mut CodingSession,
    input: &str,
) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(AgentInput::from(input), cancel, &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    (reason, events)
}

pub fn message_entry_ids(session: &loom_session::Session, role: Role) -> Vec<String> {
    session
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == role => Some(entry.id.clone()),
            _ => None,
        })
        .collect()
}

pub fn branch_summaries(session: &CodingSession) -> Vec<String> {
    session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::BranchSummary { summary, .. } => Some(summary),
            _ => None,
        })
        .collect()
}

pub fn compaction_summaries(session: &CodingSession) -> Vec<String> {
    session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Compaction { summary, .. } => Some(summary),
            _ => None,
        })
        .collect()
}

pub async fn wait_state_update(session: &CodingSession, key: &str) -> ExtensionStateSnapshot {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        for update in session.take_extension_state_updates() {
            if update.key == key {
                return update;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("state update `{key}` was not delivered before timeout");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub async fn collect_state_values(session: &CodingSession, key: &str, count: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut values = Vec::new();
    loop {
        for update in session.take_extension_state_updates() {
            if update.key == key {
                values.push(update.value);
                if values.len() >= count {
                    return values;
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "state update `{key}` produced {} of {count} values before timeout",
                values.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
