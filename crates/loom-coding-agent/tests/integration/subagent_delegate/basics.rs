use super::*;

#[test]
fn subagent_settings_parse_merge_and_resolve() {
    let parsed: Config = toml::from_str(
        r#"
[subagent]
max_concurrent = 2
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.subagent,
        SubagentSettings {
            max_concurrent: Some(2),
            max_turns: None,
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        }
    );
    assert_eq!(
        parsed.subagent.resolved(),
        SubagentLimits {
            max_concurrent: 2,
            max_turns: 20,
            max_depth: 10,
        }
    );
    assert_eq!(
        SubagentSettings::default().resolved(),
        SubagentLimits {
            max_concurrent: 4,
            max_turns: 20,
            max_depth: 10,
        }
    );

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        },
        ..Config::default()
    };
    let overlay = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(1),
            max_turns: None,
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        },
        ..Config::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(
        merged.subagent,
        SubagentSettings {
            max_concurrent: Some(1),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        }
    );
    let reverse = overlay.merged_with(&base);
    assert_eq!(
        reverse.subagent,
        SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        }
    );
}

#[tokio::test]
async fn delegate_runs_fresh_child_with_restricted_tools_and_persists_session() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X", "subagent": "general-purpose"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let parent_id = session.session_id().to_string();

    assert_eq!(
        run(&mut session, "please delegate").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name.as_deref(), Some("delegate"));
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        results[0].text.contains("child done"),
        "{}",
        results[0].text
    );
    assert!(results[0].text.contains("subagent session: "));

    let child_id = child_session_id(&results[0].text);
    assert_ne!(child_id, parent_id);
    let projected = session.project().unwrap();
    let last_assistant = projected
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .expect("parent final assistant message");
    assert!(text_of(last_assistant).contains("parent done"));

    let child = session.store().load(&child_id).unwrap();
    let metadata = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data),
            _ => None,
        })
        .expect("child session has subagent metadata");
    assert_eq!(metadata["parent_session_id"], json!(parent_id));
    assert_eq!(metadata["mode"], json!("fresh"));
    assert_eq!(metadata["worktree"], json!(false));
    assert!(
        child
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::ModelChange { .. }))
    );
    assert!(
        child
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::PromptSnapshot { .. }))
    );
    let child_messages: Vec<&Message> = child
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        child_messages
            .iter()
            .any(|message| message.role == Role::User && text_of(message).contains("do X"))
    );
    assert!(child_messages.iter().any(|message| {
        message.role == Role::Assistant && text_of(message).contains("child done")
    }));

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let child_tools: Vec<String> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert_eq!(
        child_tools,
        vec![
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
            "delegate",
            "stop_subagent",
            "list_subagents",
            "define_subagent",
            "context_read",
            "tool_search",
            "send_message"
        ]
    );
    assert!(child_tools.contains(&"delegate".to_string()));
    assert!(!child_tools.contains(&"ask_user".to_string()));
    assert!(!child_tools.iter().any(|name| name.contains("plan")));
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(
        child_system.to_lowercase().contains("subagent"),
        "{child_system}"
    );
    assert_eq!(requests[1].model, "test-model");
}

#[tokio::test]
async fn delegate_child_error_becomes_tool_error_and_parent_continues() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "fail", "subagent": "general-purpose"}),
        )]),
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "child boom",
        ))],
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate failing work").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name.as_deref(), Some("delegate"));
    assert!(results[0].is_error);
    assert!(
        results[0].text.contains("delegation failed:"),
        "{}",
        results[0].text
    );
    assert!(
        results[0].text.contains("child boom"),
        "{}",
        results[0].text
    );
    let projected = session.project().unwrap();
    let last_assistant = projected
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .expect("parent final assistant message");
    assert!(text_of(last_assistant).contains("recovered"));
}

#[tokio::test]
async fn concurrent_delegations_are_bounded_by_config_limits() {
    let (_dir, workspace) = make_workspace();
    let mut config: Config = toml::from_str(
        r#"
model = "test-model"
provider = "openai"
permission_mode = "bypass"

[subagent]
max_concurrent = 1
max_turns = 2
"#,
    )
    .unwrap();
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    assert_eq!(
        config.subagent.resolved(),
        SubagentLimits {
            max_concurrent: 1,
            max_turns: 2,
            max_depth: 10,
        }
    );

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
        assistant_text("child one"),
        assistant_text("child two"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate twice").await,
        AgentEndReason::Completed
    );
    let results: Vec<ToolOutcome> = projected_tool_results(&session)
        .into_iter()
        .filter(|result| result.tool_name.as_deref() == Some("delegate"))
        .collect();
    assert_eq!(results.len(), 2);
    for result in &results {
        assert!(!result.is_error, "{}", result.text);
        assert!(
            result.text.contains("subagent session: "),
            "{}",
            result.text
        );
    }
    assert_eq!(provider.requests().len(), 4);
    assert_eq!(session.sessions().unwrap().len(), 3);
}

#[tokio::test]
async fn delegate_keeps_last_non_empty_assistant_text() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "general-purpose"}),
        )]),
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("useful answer"),
                ContentBlock::tool_call("call_read", "read", json!({"path": "README.txt"})),
            ],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage::default()),
        })],
        assistant_text(""),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate work").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        results[0].text.contains("useful answer"),
        "{}",
        results[0].text
    );
}

#[tokio::test]
async fn delegate_model_change_records_logical_provider() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "check", "subagent": "general-purpose"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    let child_id = child_session_id(&results[0].text);
    let child = session.store().load(&child_id).unwrap();
    let provider_name = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { provider, .. } => provider.clone(),
            _ => None,
        })
        .expect("child session has a model change entry");
    assert_eq!(provider_name, "openai");
}

#[tokio::test]
async fn empty_delegate_prompt_returns_tool_error_without_child_session() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "  ", "subagent": "general-purpose"}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "empty delegation").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(
        results[0]
            .text
            .contains("delegation prompt must not be empty"),
        "{}",
        results[0].text
    );
    assert_eq!(session.sessions().unwrap().len(), 1);
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn delegate_tool_declares_parallel_mutating_metadata() {
    use loom_core::ExecutionMode;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let delegate = session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    assert!(!delegate.is_read_only());
    assert_eq!(delegate.execution_mode(), ExecutionMode::Parallel);
    assert!(delegate.is_concurrency_safe());
}
