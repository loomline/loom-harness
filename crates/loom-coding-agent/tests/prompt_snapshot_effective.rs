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
async fn prompt_snapshot_records_effective_request_prompt_after_mid_run_plan_change() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    // Writing this session's plan file during the first tool turn makes the
    // PlanPromptHook add a plan section for the second model call of the run.
    let command = "id=$(basename \"$(ls .loom/sessions/*.jsonl | head -n 1)\" .jsonl) \
                   && mkdir -p .loom/plans \
                   && printf '# Mid-run plan\\nstep' > \".loom/plans/$id.md\"";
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
    let first_system = requests[0].system.as_deref().unwrap();
    assert!(!first_system.contains("# Plan\n"), "{first_system}");
    let second_system = requests[1].system.as_deref().unwrap();
    assert!(
        second_system.contains("# Plan\nCurrent plan"),
        "{second_system}"
    );
    assert!(second_system.contains("# Mid-run plan"), "{second_system}");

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
        vec!["role", "workspace", "plan", "tools", "guidelines"]
    );
    assert!(snapshot.prompt.contains("# Mid-run plan"));
}
