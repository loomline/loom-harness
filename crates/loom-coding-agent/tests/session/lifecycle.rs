use super::*;

#[tokio::test]
async fn new_with_provider_creates_session_with_prompt_snapshot_and_model_change() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(session.workspace(), workspace.as_path());
    assert_eq!(session.model(), "test-model");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.info().id, "test-model");
    assert_eq!(session.info().provider, "openai");
    assert_eq!(session.info().id, "test-model");
    assert_eq!(session.info().provider, "openai");
    assert_eq!(
        session.info().effective.context_window,
        FALLBACK_CONTEXT_WINDOW
    );

    let path = loom_coding_agent::session::sessions_dir(&workspace)
        .join(format!("{}.jsonl", session.session_id()));
    assert!(path.exists(), "expected session file at {}", path.display());

    let loaded = session.load_session().unwrap();
    assert_eq!(loaded.entries.len(), 2);
    match &loaded.entries[0].kind {
        EntryKind::ModelChange { model, provider } => {
            assert_eq!(model, "test-model");
            assert_eq!(provider.as_deref(), Some("openai"));
        }
        other => panic!("expected model change, got {other:?}"),
    }
    match &loaded.entries[1].kind {
        EntryKind::PromptSnapshot {
            prompt,
            sections,
            tools,
            changed_sections,
            tools_changed,
        } => {
            assert!(prompt.contains(&canonical(&workspace).display().to_string()));
            assert!(!prompt.contains("# Tools"));
            let ids: Vec<&str> = sections.iter().map(|s| s.id.as_str()).collect();
            assert_eq!(ids, vec!["role", "workspace", "guidelines"]);
            assert_eq!(sections[0].title, "Role");
            assert_eq!(
                sections[0].body,
                "You are loom, a coding agent working in the user's workspace."
            );
            assert_eq!(
                sections[1].body,
                canonical(&workspace).display().to_string()
            );
            assert!(sections[2].body.contains("- Report what changed."));
            let expected_prompt = loom_core::SystemPrompt {
                sections: sections.clone(),
            }
            .render();
            assert_eq!(prompt, &expected_prompt);
            let expected_tools = expected_tool_names();
            assert_eq!(tools.as_slice(), expected_tools.as_slice());
            assert_eq!(changed_sections, &None);
            assert!(!tools_changed);
        }
        other => panic!("expected prompt snapshot, got {other:?}"),
    }
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::Message { .. })),
        "initial session must not store a system Message entry"
    );

    assert!(session.project().unwrap().is_empty());
    assert!(provider.requests().is_empty());
    assert_eq!(session.sessions().unwrap().len(), 1);
}

#[tokio::test]
async fn run_turn_tool_call_flow_persists_and_projects() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call(
            "call_1",
            "write",
            json!({"path": "hello.txt", "content": "hi"}),
        ),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    let (reason, events) = run(&mut session, "write hello").await;
    assert_eq!(reason, AgentEndReason::Completed);

    assert_eq!(
        std::fs::read_to_string(workspace.join("hello.txt")).unwrap(),
        "hi"
    );

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionStart { tool_name, .. } if tool_name == "write"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error: false,
            ..
        } if tool_name == "write"
    )));
    // The core agent emits MessageEnd for the echoed user input, the
    // assistant tool call, the tool-result message, and the final reply.
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::MessageEnd { .. }))
            .count(),
        4
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 4);
    assert_eq!(projected[0], Message::user("write hello"));
    assert_eq!(projected[1].role, Role::Assistant);
    assert!(matches!(
        &projected[1].content[0],
        ContentBlock::ToolCall { id, name, .. } if id == "call_1" && name == "write"
    ));
    assert_eq!(projected[2].role, Role::Tool);
    match &projected[2].content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "call_1");
            assert!(!is_error);
            assert!(!content.is_empty());
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    assert_eq!(projected[3], Message::assistant_text("done"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0]
        .system
        .as_deref()
        .expect("request.system carries the rendered prompt");
    assert!(system.contains(&canonical(&workspace).display().to_string()));
    assert!(!system.contains("# Tools"));
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|message| message.role != Role::System)
    );
    let last = requests[0].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(text_of(last), "write hello");
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| message.role == Role::Tool)
    );
    assert!(requests[0].tools.iter().any(|tool| tool.name == "write"));
}

#[tokio::test]
async fn run_turn_drains_steering_at_turn_end() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("first"),
        assistant_text("second"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();
    let handle = session.steering_handle();
    handle.steer("steered");

    let (reason, _events) = run(&mut session, "original").await;
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(text_of(last), "steered");

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 4);
    assert_eq!(projected[0], Message::user("original"));
    assert_eq!(projected[1], Message::assistant_text("first"));
    assert_eq!(projected[2], Message::user("steered"));
    assert_eq!(projected[3], Message::assistant_text("second"));
}

#[tokio::test]
async fn undelivered_steering_is_not_persisted_on_max_turns_exit() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("first")]));
    let mut config = test_config();
    config.max_turns = Some(1);
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();
    let handle = session.steering_handle();
    handle.steer("steered");

    let (reason, _events) = run(&mut session, "original").await;
    assert_eq!(reason, AgentEndReason::MaxTurns);

    let projected = session.project().unwrap();
    assert_eq!(
        projected,
        vec![Message::user("original"), Message::assistant_text("first")],
        "steering that was never sent to the model must not enter the session log"
    );
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn compact_forced_summarizes_and_projects() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("summary text"),
        assistant_text("three"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(run(&mut session, "u1").await.0, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "u2").await.0, AgentEndReason::Completed);
    assert_eq!(
        session.project().unwrap().len(),
        4,
        "expected 2 turns before compaction"
    );

    let entry = session
        .compact(true)
        .await
        .unwrap()
        .expect("expected a compaction entry");
    match &entry.kind {
        EntryKind::Compaction { summary, .. } => assert_eq!(summary, "summary text"),
        other => panic!("expected compaction entry, got {other:?}"),
    }

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 3);
    assert_eq!(
        projected[0],
        Message::user("[compaction summary]\nsummary text")
    );
    assert_eq!(projected[1], Message::user("u2"));
    assert_eq!(projected[2], Message::assistant_text("two"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let summarizer_request = &requests[2];
    assert_eq!(summarizer_request.model, "test-model");
    let summary_system = summarizer_request
        .system
        .as_deref()
        .expect("summarizer sets request.system");
    assert!(summary_system.contains("summarize"));
    assert_eq!(summarizer_request.messages.len(), 1);
    assert_eq!(summarizer_request.messages[0].role, Role::User);
    let transcript = text_of(&summarizer_request.messages[0]);
    assert!(transcript.contains("[user]\nu1"));
    assert!(transcript.contains("[assistant]\none"));

    let (reason, events) = run(&mut session, "u3").await;
    assert_eq!(reason, AgentEndReason::Completed, "events: {events:?}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[3]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("# Role"))
    );
    assert_eq!(
        requests[3].messages[0],
        Message::user("[compaction summary]\nsummary text")
    );
    assert_eq!(text_of(requests[3].messages.last().unwrap()), "u3");
    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 5);
    assert_eq!(projected[4], Message::assistant_text("three"));

    // Nothing left to compact when forced with a single kept turn? There are 3 turns
    // now, so a second forced compaction is still possible; a fresh session with one
    // turn returns None.
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("only")]));
    let mut single = CodingSession::new_with_provider(&workspace, test_config(), provider).unwrap();
    assert_eq!(run(&mut single, "solo").await.0, AgentEndReason::Completed);
    assert!(single.compact(true).await.unwrap().is_none());
    assert!(single.compact(false).await.unwrap().is_none());
}

#[tokio::test]
async fn run_turn_auto_compacts_before_model_request() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    // Pick a window large enough for S0 (~4_700 tokens) + post-compaction
    // summary + u3 while small enough that S0 + the two seeded turns exceed
    // input_limit (6_400).
    config.models.get_mut("test-model").unwrap().context_window = Some(8_000);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("summary text"),
        assistant_text("final answer"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    // Seed two completed turns through the session's leased store.
    let store = session.store();
    let id = session.session_id().to_string();
    for message in [
        Message::user("u1 ".repeat(2_000)),
        Message::assistant_text("a1 ".repeat(2_000)),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store.append(&id, EntryKind::Message { message }).unwrap();
    }
    assert_eq!(session.project().unwrap().len(), 4);

    let (reason, events) = run(&mut session, "u3").await;
    assert_eq!(reason, AgentEndReason::Completed, "events: {events:?}");

    let loaded = session.load_session().unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Compaction { summary, .. } if summary == "summary text"
        )),
        "expected compaction entry in session"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("summarize"))
    );
    assert_eq!(requests[0].messages.len(), 1);
    assert!(
        requests[1]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("# Role"))
    );
    assert_eq!(
        requests[1].messages[0],
        Message::user("[compaction summary]\nsummary text")
    );
    assert_eq!(text_of(requests[1].messages.last().unwrap()), "u3");

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 5);
    assert_eq!(
        projected[0],
        Message::user("[compaction summary]\nsummary text")
    );
    assert_eq!(projected[1], Message::user("u2"));
    assert_eq!(projected[2], Message::assistant_text("a2"));
    assert_eq!(projected[3], Message::user("u3"));
    assert_eq!(projected[4], Message::assistant_text("final answer"));
}

#[tokio::test]
async fn switch_model_updates_state_and_persists_model_change() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    session.switch_model("mock-other").unwrap();
    assert_eq!(session.model(), "mock-other");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(
        session.config().model.as_deref(),
        Some("mock-other"),
        "switch_model must update the session config model"
    );
    let loaded = session.load_session().unwrap();
    match &loaded.entries.last().unwrap().kind {
        EntryKind::ModelChange { model, provider } => {
            assert_eq!(model, "mock-other");
            assert_eq!(provider.as_deref(), Some("openai"));
        }
        other => panic!("expected model change, got {other:?}"),
    }

    let (reason, _events) = run(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "mock-other");

    session.switch_model("gpt-4o").unwrap();
    assert_eq!(session.model(), "gpt-4o");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.info().id, "gpt-4o");
    assert_eq!(session.info().effective.context_window, 128_000);
}

#[tokio::test]
async fn switch_model_failure_leaves_state_unchanged() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    // Provider is inferable only from the model override, so an unknown model
    // cannot be resolved.
    config.provider = None;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();
    let before = session.load_session().unwrap().entries.len();

    let err = session.switch_model("totally-unknown-model").unwrap_err();
    assert!(err.kind == loom_core::ErrorKind::Config);
    assert_eq!(session.model(), "test-model");
    assert_eq!(session.load_session().unwrap().entries.len(), before);
}

#[tokio::test]
async fn fork_switches_leaf_and_branches() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("branch summary"),
        assistant_text("branch"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "first").await.0,
        AgentEndReason::Completed
    );
    assert_eq!(
        run(&mut session, "second").await.0,
        AgentEndReason::Completed
    );

    let loaded_before = session.load_session().unwrap();
    let old_leaf = loaded_before.leaf.clone().unwrap();
    let first_user_id = loaded_before
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(entry.id.clone()),
            _ => None,
        })
        .unwrap();

    let summary = session.fork(&first_user_id).await.unwrap();
    assert_eq!(summary.as_deref(), Some("branch summary"));
    let forked_leaf = session.load_session().unwrap().leaf.clone().unwrap();
    assert_ne!(forked_leaf, first_user_id);
    assert!(matches!(
        session
            .load_session()
            .unwrap()
            .get(&forked_leaf)
            .unwrap()
            .kind,
        EntryKind::BranchSummary { .. }
    ));
    let projected = session.project().unwrap();
    assert_eq!(
        projected,
        vec![
            Message::user("first"),
            Message::user("[branch summary]\nbranch summary")
        ]
    );

    assert_eq!(
        run(&mut session, "branched").await.0,
        AgentEndReason::Completed
    );
    let branched = session.project().unwrap();
    assert_eq!(branched.len(), 4);
    assert_eq!(branched[0], Message::user("first"));
    assert_eq!(
        branched[1],
        Message::user("[branch summary]\nbranch summary")
    );
    assert_eq!(branched[2], Message::user("branched"));
    assert_eq!(branched[3], Message::assistant_text("branch"));

    let reloaded = session.load_session().unwrap();
    let original = reloaded.project_at(&old_leaf).unwrap();
    assert_eq!(original.len(), 4);
    assert_eq!(original[0], Message::user("first"));
    assert_eq!(original[1], Message::assistant_text("one"));
    assert_eq!(original[2], Message::user("second"));
    assert_eq!(original[3], Message::assistant_text("two"));
}

#[tokio::test]
async fn new_session_creates_fresh_session_and_keeps_old() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("hello")]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();
    assert_eq!(
        run(&mut session, "first").await.0,
        AgentEndReason::Completed
    );

    let old_id = session.session_id().to_string();
    let old_path =
        loom_coding_agent::session::sessions_dir(&workspace).join(format!("{old_id}.jsonl"));
    let old_contents = std::fs::read_to_string(&old_path).unwrap();

    let new_id = session.new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(session.session_id(), new_id);
    assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_contents);

    let new_path =
        loom_coding_agent::session::sessions_dir(&workspace).join(format!("{new_id}.jsonl"));
    assert!(new_path.exists());

    assert!(session.project().unwrap().is_empty());
    let loaded_new = session.load_session().unwrap();
    assert_eq!(loaded_new.entries.len(), 2);
    assert!(matches!(
        loaded_new.entries[0].kind,
        EntryKind::ModelChange { .. }
    ));
    assert!(matches!(
        loaded_new.entries[1].kind,
        EntryKind::PromptSnapshot { .. }
    ));

    let sessions = session.sessions().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().any(|summary| summary.id == old_id));
    assert!(sessions.iter().any(|summary| summary.id == new_id));
}

#[tokio::test]
async fn tool_search_activated_groups_survive_rebuild_and_reset_on_new_session() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.tools.active_groups = Some(vec!["files".to_string()]);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_search", "tool_search", json!({"query": "shell"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();
    let active_names = |session: &CodingSession| -> Vec<String> {
        session
            .active_tool_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    };
    assert!(!active_names(&session).contains(&"bash".to_string()));

    assert_eq!(
        run(&mut session, "activate shell").await.0,
        AgentEndReason::Completed
    );
    assert!(
        active_names(&session).contains(&"bash".to_string()),
        "tool_search must activate the deferred shell group"
    );

    session.switch_model("gpt-4o").unwrap();
    assert!(
        active_names(&session).contains(&"bash".to_string()),
        "activated groups must survive a session rebuild after switch_model"
    );

    session.new_session().unwrap();
    assert!(
        !active_names(&session).contains(&"bash".to_string()),
        "a new session must reset dynamically activated groups"
    );
}
