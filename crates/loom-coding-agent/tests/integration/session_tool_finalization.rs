use std::sync::Arc;
use std::time::Duration;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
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

fn assistant_tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: calls
            .iter()
            .map(|(id, name, arguments)| ContentBlock::tool_call(*id, *name, arguments.clone()))
            .collect(),
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

#[tokio::test]
async fn cancelled_turn_persists_results_for_every_pending_tool_call() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_calls(&[
            ("call_a", "bash", json!({"command": "sleep 5"})),
            ("call_b", "bash", json!({"command": "sleep 5"})),
        ]),
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let cancel = CancellationToken::new();
    let trigger = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.cancel();
        })
    };
    let mut events: Vec<AgentEvent> = Vec::new();
    let reason = session
        .run_turn("run tools", cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    trigger.abort();
    assert_eq!(reason, AgentEndReason::Cancelled);

    let projected = session.project().unwrap();
    let call_ids: Vec<&str> = projected
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(call_ids, vec!["call_a", "call_b"]);

    let result_ids: Vec<(&str, bool, bool, bool)> = projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                synthetic,
                failure,
                ..
            } => Some((
                tool_call_id.as_str(),
                *is_error,
                *synthetic,
                failure.is_some(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        result_ids,
        vec![("call_a", true, true, true), ("call_b", true, true, true)],
        "every cancelled assistant tool call must persist a synthetic tool result with failure metadata"
    );

    // A subsequent turn must send a provider-valid transcript containing a
    // matching result for each tool call in source order.
    let reason = session
        .run_turn("continue", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    let assistant_index = messages
        .iter()
        .position(|message| message.role == Role::Assistant)
        .expect("assistant tool call message present");
    let tool_result_ids: Vec<String> = messages[assistant_index + 1..]
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_result_ids, vec!["call_a", "call_b"]);
}
