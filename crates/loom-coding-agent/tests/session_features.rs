use loom_testing::ScriptedProvider;
use std::path::PathBuf;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use serde_json::{Value, json};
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

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn tool_result_texts(messages: &[Message]) -> Vec<(bool, String)> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((*is_error, text))
            }
            _ => None,
        })
        .collect()
}

fn expected_initial_tools() -> Vec<String> {
    let mut names: Vec<String> = [
        "read",
        "write",
        "edit",
        "ask_user",
        "delegate",
        "send_message",
        "stop_subagent",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    #[cfg(feature = "scripting")]
    names.extend(["get_goal", "create_goal", "update_goal"].map(String::from));
    names.push("tool_search".to_string());
    names
}

#[tokio::test]
async fn active_groups_limits_tools_until_tool_search_activates_shell() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.tools.active_groups = Some(vec!["files".to_string()]);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_search", "tool_search", json!({"query": "shell"})),
        assistant_call("call_bash", "bash", json!({"command": "echo activated"})),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    let default_active: Vec<(String, bool)> = session
        .toolkit()
        .groups()
        .iter()
        .map(|group| (group.name.clone(), group.default_active))
        .collect();
    assert_eq!(
        default_active,
        vec![
            ("files".to_string(), true),
            ("search".to_string(), false),
            ("shell".to_string(), false),
            ("planning".to_string(), false),
        ]
    );

    let initial_names: Vec<String> = session
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert_eq!(initial_names, expected_initial_tools());
    assert!(!initial_names.contains(&"bash".to_string()));

    assert_eq!(
        run(&mut session, "activate shell").await,
        AgentEndReason::Completed
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let names_for = |index: usize| -> Vec<String> {
        requests[index]
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect()
    };
    assert!(!names_for(0).contains(&"bash".to_string()));
    assert!(names_for(1).contains(&"bash".to_string()));
    assert!(names_for(2).contains(&"bash".to_string()));

    let results = tool_result_texts(&session.project().unwrap());
    assert_eq!(results.len(), 2);
    assert!(!results[0].0, "{}", results[0].1);
    assert!(results[0].1.contains("shell"), "{}", results[0].1);
    assert!(!results[1].0, "{}", results[1].1);
    assert!(results[1].1.contains("activated"), "{}", results[1].1);

    let final_names: Vec<String> = session
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(final_names.contains(&"bash".to_string()));
    assert!(!final_names.contains(&"glob".to_string()));
}

#[tokio::test]
async fn unknown_tool_group_is_rejected_at_session_construction() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.tools.active_groups = Some(vec!["files".to_string(), "bogus".to_string()]);
    let error = match CodingSession::new_with_provider(
        &workspace,
        config,
        Arc::new(ScriptedProvider::new(vec![])),
    ) {
        Ok(_) => panic!("unknown tool group must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.kind, loom_core::ErrorKind::Config);
    assert!(
        error.message.contains("unknown tool group: bogus"),
        "{error}"
    );
}

#[tokio::test]
async fn microcompaction_truncates_old_tool_results_in_request_only() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_big", "bash", json!({"command": "printf '%05000d' 0"})),
        assistant_text("first done"),
        assistant_text("second done"),
        assistant_text("third done"),
        assistant_text("fourth done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "third").await, AgentEndReason::Completed);

    // Within a single epoch, previously sent tool results stay verbatim so the
    // request prefix never mutates mid-epoch.
    let intra_epoch_results = tool_result_texts(&provider.requests()[3].messages);
    assert_eq!(intra_epoch_results.len(), 1);
    assert!(!intra_epoch_results[0].1.contains("[truncated]"));

    // Starting a new epoch (for example resuming the session) computes and
    // freezes request-only microcompaction for older tool results while keeping
    // the canonical session store intact.
    let session_id = session.session_id().to_string();
    drop(session);
    let mut resumed = CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        &session_id,
        provider.clone(),
    )
    .unwrap();
    assert_eq!(run(&mut resumed, "fourth").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let request_results = tool_result_texts(&requests[4].messages);
    assert_eq!(request_results.len(), 1);
    assert!(
        request_results[0].1.contains("[truncated]"),
        "older tool result must be microcompacted in the request on a new epoch"
    );

    let stored_results = tool_result_texts(&resumed.project().unwrap());
    assert_eq!(stored_results.len(), 1);
    assert!(
        !stored_results[0].1.contains("[truncated]"),
        "session projection keeps full tool result"
    );
    assert!(stored_results[0].1.len() >= 5000);
}
