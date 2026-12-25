use loom_testing::ScriptedProvider;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{
    CompactionSettings, Config, FALLBACK_CONTEXT_WINDOW, ModelOverride,
};
use loom_coding_agent::session::{
    CodingSession, ProviderSummarizer, SESSIONS_SUBDIR, build_system_prompt, render_transcript,
    sessions_dir,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, ModelEvent,
    ModelParams, Role, StopReason, ToolDefinition,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore, Summarizer};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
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

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn canonical(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

async fn run(session: &mut CodingSession, input: &str) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    (reason, events)
}

fn expected_tool_names() -> Vec<String> {
    let mut names: Vec<String> = [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "task_output",
        "task_input",
        "task_stop",
        "task_list",
        "ask_user",
        "delegate",
        "send_message",
        "stop_subagent",
        "list_subagents",
        "define_subagent",
        "context_read",
        "enter_plan_mode",
        "exit_plan_mode",
        "write_plan",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    #[cfg(feature = "scripting")]
    names.extend(
        [
            "get_goal",
            "create_goal",
            "update_goal",
            "swarm",
            "teamwork",
        ]
        .map(String::from),
    );
    names.push("tool_search".to_string());
    names
}

mod lifecycle;
mod resume_and_summarizer;
