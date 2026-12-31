use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Message, ModelEvent, Role, StopReason, Usage,
};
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

fn tool_result_texts(session: &CodingSession) -> Vec<(String, String, bool)> {
    let projected = session.project().unwrap();
    let mut results = Vec::new();
    for message in projected
        .iter()
        .filter(|message| message.role == Role::Tool)
    {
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
                results.push((tool_name.clone().unwrap_or_default(), text, *is_error));
            }
        }
    }
    results
}

fn child_session_id(result_text: &str) -> String {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .expect("delegate result names the child session")
        .trim()
        .to_string()
}

fn done_marker_count(workspace: &Path) -> usize {
    std::fs::read_dir(workspace)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("done-"))
        .count()
}

#[tokio::test]
async fn two_delegate_calls_in_one_message_overlap() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    // Each child's shell blocks until both children have started, so the
    // barrier only releases if the delegate calls actually run concurrently.
    let barrier = r#"touch started-$$; for i in $(seq 1 60); do count=$(ls started-* 2>/dev/null | wc -l); if [ "$count" -ge 2 ]; then touch done-$$; exit 0; fi; sleep 0.05; done; exit 1"#;
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![
            (
                "call_one",
                "delegate",
                json!({"prompt": "one", "subagent": "general-purpose"}),
            ),
            (
                "call_two",
                "delegate",
                json!({"prompt": "two", "subagent": "general-purpose"}),
            ),
        ]),
        assistant_calls(vec![("call_barrier", "bash", json!({"command": barrier}))]),
        assistant_calls(vec![("call_barrier", "bash", json!({"command": barrier}))]),
        assistant_text("child done"),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        session
            .run_turn("delegate twice", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let results: Vec<_> = tool_result_texts(&session)
        .into_iter()
        .filter(|(tool, _, _)| tool == "delegate")
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    for (_, text, is_error) in &results {
        assert!(!is_error, "{text}");
        assert!(text.contains("child done"), "{text}");
    }
    let first = child_session_id(&results[0].1);
    let second = child_session_id(&results[1].1);
    assert_ne!(first, second);
    assert_eq!(
        done_marker_count(&workspace),
        2,
        "both children must pass the barrier, not time out sequentially"
    );
    assert_eq!(provider.requests().len(), 6);
}
