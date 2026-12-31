use std::path::PathBuf;
use std::sync::Arc;

use loom_coding_agent::config::{
    Config, ModelOverride, PermissionRuleConfig, SubagentDefinitionConfig, SubagentSettings,
    WorktreeCleanup, build_catalog, resolve_subagent_model, validate_subagent_config,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    PermissionMode, Role, StopReason, Usage,
};
use loom_session::{EntryKind, latest_prompt_snapshot};
use loom_subagent::SubagentLimits;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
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
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_calls(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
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

struct ToolOutcome {
    tool_name: Option<String>,
    text: String,
    is_error: bool,
}

fn results_from_messages(messages: &[Message]) -> Vec<ToolOutcome> {
    let mut results = Vec::new();
    for message in messages.iter().filter(|message| message.role == Role::Tool) {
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
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push(ToolOutcome {
                    tool_name: tool_name.clone(),
                    text,
                    is_error: *is_error,
                });
            }
        }
    }
    results
}

fn delegate_outcome(session: &CodingSession) -> ToolOutcome {
    results_from_messages(&session.project().unwrap())
        .into_iter()
        .find(|result| result.tool_name.as_deref() == Some("delegate"))
        .expect("delegate tool result")
}

fn child_results(session: &CodingSession, child_id: &str) -> Vec<ToolOutcome> {
    let child = session.store().load(child_id).unwrap();
    results_from_messages(&child.project().unwrap())
}

fn child_session_id(result_text: &str) -> String {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .expect("delegate result names the child session")
        .trim()
        .to_string()
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

fn load_user_toml(contents: &str) -> Result<Config, LoomError> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("user.toml");
    std::fs::write(&path, contents).unwrap();
    Config::load_paths(None, Some(&path))
}

fn assert_invalid_definition(contents: &str, needle: &str) {
    let config: Config = toml::from_str(contents).unwrap();
    let catalog = build_catalog(&config);
    let error = validate_subagent_config(&config, &catalog, "openai").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(needle), "{error}");
}

fn assert_load_invalid(contents: &str, needle: &str) {
    let error = load_user_toml(contents).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(needle), "{error}");
}

mod config;
mod runtime;
