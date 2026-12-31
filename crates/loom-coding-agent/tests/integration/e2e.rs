use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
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

async fn run(session: &mut CodingSession, input: &str) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    (reason, events)
}

#[tokio::test]
async fn end_to_end_mock_agent_task_resume_and_reload() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider1 = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello loom"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider1.clone())
        .build()
        .unwrap();
    let id = session.session_id().to_string();

    let (reason, events) = run(&mut session, "write notes.txt").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error: false,
            ..
        } if tool_name == "write"
    )));
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello loom"
    );
    drop(session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("final answer")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider2.clone())
        .resume(&id)
        .build()
        .unwrap();
    let (reason, _events) = run(&mut resumed, "continue").await;
    assert_eq!(reason, AgentEndReason::Completed);

    // The resumed provider saw the full transcript at request time.
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0]
        .system
        .as_deref()
        .expect("request carries rendered system prompt");
    assert!(system.contains("# Role"));
    assert!(!system.contains("# Tools"));
    assert!(requests[0].tools.iter().any(|tool| tool.name == "write"));
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|message| message.role != Role::System)
    );
    let messages = &requests[0].messages;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0], Message::user("write notes.txt"));
    assert_eq!(messages[1].role, Role::Assistant);
    assert!(matches!(
        &messages[1].content[0],
        ContentBlock::ToolCall { name, .. } if name == "write"
    ));
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[3], Message::assistant_text("done"));
    assert_eq!(messages[4].role, Role::User);
    assert_eq!(text_of(messages.last().unwrap()), "continue");

    // Reload the final session JSONL from disk and verify projection.
    let store = FileSessionStore::new(sessions_dir(&workspace));
    let reloaded = store.load(&id).unwrap();
    let projected = reloaded.project().unwrap();
    assert_eq!(projected, resumed.project().unwrap());
    assert_eq!(projected.len(), 6);
    assert_eq!(projected[0], Message::user("write notes.txt"));
    assert_eq!(projected[1].role, Role::Assistant);
    assert_eq!(projected[2].role, Role::Tool);
    assert_eq!(projected[3], Message::assistant_text("done"));
    assert_eq!(projected[4], Message::user("continue"));
    assert_eq!(projected[5], Message::assistant_text("final answer"));

    // Session entries: model change first, with the effective post-hook prompt
    // snapshot recorded on turn 1.
    assert!(matches!(
        reloaded.entries[0].kind,
        EntryKind::ModelChange { .. }
    ));
    assert!(
        reloaded
            .entries
            .iter()
            .any(|e| matches!(e.kind, EntryKind::PromptSnapshot { .. }))
    );
}

#[tokio::test]
async fn unknown_tool_and_invalid_args_yield_error_results_and_continue() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_unknown", "does_not_exist", json!({})),
        assistant_tool_call("call_bad_args", "write", json!({"path": 123})),
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, events) = run(&mut session, "try bad tools").await;
    assert_eq!(reason, AgentEndReason::Completed);

    let tool_ends: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                is_error,
                ..
            } => Some((tool_name.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_ends,
        vec![
            ("does_not_exist".to_string(), true),
            ("write".to_string(), true),
        ]
    );

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 6);
    assert_eq!(projected[0], Message::user("try bad tools"));
    for tool_message in [&projected[2], &projected[4]] {
        assert_eq!(tool_message.role, Role::Tool);
        match &tool_message.content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(is_error);
                assert!(!content.is_empty());
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }
    assert_eq!(projected[5], Message::assistant_text("recovered"));
    assert_eq!(provider.requests().len(), 3);
    assert!(!workspace.join("notes.txt").exists());
    assert!(!workspace.join("123").exists());
}
