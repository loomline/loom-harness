use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use loom_session::{FileSessionStore, SessionStore};
use loom_testing::ScriptedProvider;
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
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn text_of_result(block: &ContentBlock) -> String {
    match block {
        ContentBlock::ToolResult { content, .. } => content
            .iter()
            .filter_map(|inner| match inner {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("expected tool result block, got {other:?}"),
    }
}

/// Extract `(tool_call_id, tool_name, result_text)` for every tool-result block
/// in a projected message.
fn tool_results_of(message: &Message) -> Vec<(String, Option<String>, String)> {
    assert_eq!(message.role, Role::Tool);
    message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                ..
            } => (
                tool_call_id.clone(),
                tool_name.clone(),
                text_of_result(block),
            ),
            other => panic!("expected tool result block, got {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn six_builtin_tools_end_to_end() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "src/data.txt", "content": "hello\nworld\n"}),
        )]),
        assistant_calls(vec![
            (
                "call_edit",
                "edit",
                json!({
                    "path": "src/data.txt",
                    "old_string": "world",
                    "new_string": "loom"
                }),
            ),
            ("call_read", "read", json!({"path": "src/data.txt"})),
            ("call_glob", "glob", json!({"pattern": "**/*.txt"})),
        ]),
        assistant_calls(vec![
            (
                "call_grep",
                "grep",
                json!({"pattern": "loom", "path": "src"}),
            ),
            (
                "call_bash",
                "bash",
                json!({"command": "cat src/data.txt", "timeout": 5}),
            ),
        ]),
        assistant_text("all done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    // Every builtin tool, in order.
    let tool_names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut expected_tools = vec![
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
        "context_search",
        "enter_plan_mode",
        "exit_plan_mode",
        "write_plan",
    ];
    // The bundled packages (loom-goal, loom-swarm, loom-teamwork) are enabled
    // by default when scripting is compiled in and append their main-scope
    // orchestration tools after built-ins.
    #[cfg(feature = "scripting")]
    expected_tools.extend([
        "get_goal",
        "create_goal",
        "update_goal",
        "swarm",
        "teamwork",
    ]);
    assert_eq!(tool_names, expected_tools);

    // Tool schemas travel in `request.tools` rather than duplicating full
    // descriptions inside S0 (`# Tools` is omitted).
    let prompt = loom_coding_agent::session::build_system_prompt(
        &workspace,
        &session.active_tool_definitions(),
        session.resources(),
    );
    assert_eq!(session.project().unwrap().len(), 0);
    assert!(!prompt.contains("# Tools"), "{prompt}");
    for tool in &tool_names {
        let needle = format!("- {tool}: ");
        assert!(
            !prompt.contains(&needle),
            "system prompt must not duplicate tool description `{needle}`:\n{prompt}"
        );
    }

    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn("do the work", cancel, &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    // Every builtin tool started and ended exactly once, successfully.
    let expected_tools = ["read", "write", "edit", "bash", "glob", "grep"];
    for name in expected_tools {
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentEvent::ToolExecutionStart { tool_name, .. } if tool_name == name
                ))
                .count(),
            1,
            "expected exactly one ToolExecutionStart for {name}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == name
                ))
                .count(),
            1,
            "expected exactly one ToolExecutionEnd for {name}"
        );
    }
    for event in &events {
        if let AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error,
            ..
        } = event
        {
            assert!(!is_error, "tool {tool_name} returned an error");
        }
    }

    // The real workspace file was edited.
    assert_eq!(
        std::fs::read_to_string(workspace.join("src/data.txt")).unwrap(),
        "hello\nloom\n"
    );

    // Collect result texts per tool from the emitted events.
    let mut result_texts: std::collections::BTreeMap<String, String> = Default::default();
    let mut result_ids: std::collections::BTreeMap<String, String> = Default::default();
    for event in &events {
        if let AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            ..
        } = event
        {
            let text = result
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            result_texts.insert(tool_name.clone(), text);
            result_ids.insert(tool_name.clone(), tool_call_id.clone());
        }
    }
    assert_eq!(result_texts.len(), 6);

    let read_text = &result_texts["read"];
    assert!(read_text.contains("2: loom"), "read result: {read_text}");
    let glob_text = &result_texts["glob"];
    assert!(
        glob_text.contains("src/data.txt"),
        "glob result: {glob_text}"
    );
    let grep_text = &result_texts["grep"];
    assert!(
        grep_text.contains("src/data.txt:2: loom"),
        "grep result: {grep_text}"
    );
    let bash_text = &result_texts["bash"];
    assert!(
        bash_text.contains("hello\nloom"),
        "bash result: {bash_text}"
    );
    let edit_text = &result_texts["edit"];
    assert!(
        edit_text.contains("edited src/data.txt"),
        "edit result: {edit_text}"
    );
    let write_text = &result_texts["write"];
    assert!(
        write_text.contains("wrote 12 bytes to src/data.txt"),
        "write result: {write_text}"
    );

    // Projection order and contents (system prompt is not projected).
    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 8, "projected: {projected:?}");
    assert_eq!(projected[0], Message::user("do the work"));

    assert_eq!(projected[1].role, Role::Assistant);
    assert_eq!(projected[1].stop_reason, Some(StopReason::ToolUse));
    assert!(matches!(
        &projected[1].content[0],
        ContentBlock::ToolCall { id, name, .. } if id == "call_write" && name == "write"
    ));
    assert_eq!(
        tool_results_of(&projected[2]),
        vec![(
            "call_write".to_string(),
            Some("write".to_string()),
            result_texts["write"].clone()
        )]
    );

    assert_eq!(projected[3].role, Role::Assistant);
    let batch_calls: Vec<(String, String)> = projected[3]
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolCall { id, name, .. } => (id.clone(), name.clone()),
            other => panic!("expected tool call, got {other:?}"),
        })
        .collect();
    assert_eq!(
        batch_calls,
        vec![
            ("call_edit".to_string(), "edit".to_string()),
            ("call_read".to_string(), "read".to_string()),
            ("call_glob".to_string(), "glob".to_string()),
        ]
    );
    assert_eq!(
        tool_results_of(&projected[4]),
        vec![
            (
                "call_edit".to_string(),
                Some("edit".to_string()),
                result_texts["edit"].clone()
            ),
            (
                "call_read".to_string(),
                Some("read".to_string()),
                result_texts["read"].clone()
            ),
            (
                "call_glob".to_string(),
                Some("glob".to_string()),
                result_texts["glob"].clone()
            ),
        ]
    );
    // Each result's tool_call_id matches the event's tool_call_id.
    for (tool_name, expected_id) in [
        ("edit", "call_edit"),
        ("read", "call_read"),
        ("glob", "call_glob"),
    ] {
        assert_eq!(result_ids[tool_name], expected_id);
    }

    assert_eq!(projected[5].role, Role::Assistant);
    let batch2_calls: Vec<(String, String)> = projected[5]
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolCall { id, name, .. } => (id.clone(), name.clone()),
            other => panic!("expected tool call, got {other:?}"),
        })
        .collect();
    assert_eq!(
        batch2_calls,
        vec![
            ("call_grep".to_string(), "grep".to_string()),
            ("call_bash".to_string(), "bash".to_string()),
        ]
    );
    assert_eq!(
        tool_results_of(&projected[6]),
        vec![
            (
                "call_grep".to_string(),
                Some("grep".to_string()),
                result_texts["grep"].clone()
            ),
            (
                "call_bash".to_string(),
                Some("bash".to_string()),
                result_texts["bash"].clone()
            ),
        ]
    );
    assert_eq!(projected[7], Message::assistant_text("all done"));

    // Four assistant messages in total.
    assert_eq!(
        projected
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .count(),
        4
    );

    // The session JSONL reloads to the same projection.
    let session_id = session.session_id().to_string();
    let path = sessions_dir(&workspace).join(format!("{session_id}.jsonl"));
    assert!(path.exists(), "missing session file at {}", path.display());
    let store = FileSessionStore::new(sessions_dir(&workspace));
    let reloaded = store.load(&session_id).unwrap();
    assert_eq!(reloaded.project().unwrap(), projected);
    assert_eq!(store.list().unwrap().len(), 1);
}
