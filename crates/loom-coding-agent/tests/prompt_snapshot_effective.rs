use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use loom_session::latest_prompt_snapshot;
use loom_testing::ScriptedProvider;
use serde_json::json;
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

fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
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

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

#[tokio::test]
async fn prompt_snapshot_records_effective_request_prompt_after_mid_run_context_change() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    // Writing AGENTS.md during the first tool turn makes ContextPromptHook add
    // a context section for the second model call of the run.
    let command = "printf 'Mid-run workspace rule\\n' > AGENTS.md";
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_ctx", "bash", json!({ "command": command })),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("create context", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first_system = requests[0].system.as_deref().unwrap();
    assert!(!first_system.contains("# Context\n"), "{first_system}");
    let second_system = requests[1].system.as_deref().unwrap();
    assert!(second_system.contains("# Context\n"), "{second_system}");
    assert!(
        second_system.contains("Mid-run workspace rule"),
        "{second_system}"
    );

    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(
        snapshot.prompt, second_system,
        "snapshot must record the effective request-time prompt"
    );
    assert_eq!(
        snapshot
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .collect::<Vec<_>>(),
        vec!["role", "workspace", "context", "guidelines"]
    );
    assert!(snapshot.prompt.contains("Mid-run workspace rule"));
}

#[tokio::test]
async fn mid_run_plan_file_creation_keeps_s0_unchanged_and_delivers_plan_in_request_context() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    // Writing this session's plan file during the first tool turn must NOT
    // mutate S0 or append a new PromptSnapshot; PlanPromptHook delivers it in
    // S3 (`request_context`) on the second model call.
    let layout = loom_coding_agent::config::workspace_layout(&workspace);
    let sessions_dir = layout.state_dir().join("sessions");
    let plans_dir = layout.state_dir().join("plans");
    let command = format!(
        "id=$(basename \"$(ls '{}'/*.jsonl | head -n 1)\" .jsonl) \
         && mkdir -p '{}' \
         && printf '# Mid-run plan\\nstep' > '{}'/\"$id.md\"",
        sessions_dir.display(),
        plans_dir.display(),
        plans_dir.display()
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_plan", "bash", json!({ "command": command })),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("create plan", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].system, requests[1].system,
        "plan file creation must not mutate S0"
    );
    let second_system = requests[1].system.as_deref().unwrap();
    assert!(!second_system.contains("# Plan\n"), "{second_system}");
    assert!(!second_system.contains("# Mid-run plan"), "{second_system}");

    assert!(
        !requests[1].messages.iter().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "coding_agent:plan")
        }),
        "plan context must not be appended to S1+S2 messages"
    );
    let trailing = requests[1].ephemeral_tail.last().unwrap();
    assert_eq!(trailing.role, Role::User);
    assert_eq!(
        trailing.provenance.as_ref().map(|p| p.source.as_str()),
        Some("coding_agent:plan")
    );
    let trailing_text = trailing
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(trailing_text.contains("# Mid-run plan"), "{trailing_text}");

    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(snapshot.prompt, second_system);
    assert_eq!(
        snapshot
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .collect::<Vec<_>>(),
        vec!["role", "workspace", "guidelines"]
    );
}
