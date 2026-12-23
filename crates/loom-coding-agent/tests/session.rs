use loom_testing::ScriptedProvider;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{
    CompactionSettings, Config, FALLBACK_CONTEXT_WINDOW, ModelOverride,
};
use loom_coding_agent::session::{
    CodingSession, ProviderSummarizer, SESSIONS_SUBDIR, build_system_prompt, render_transcript,
    sessions_dir,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, ModelEvent,
    ModelParams, Role, StopReason, ToolDefinition,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore, Summarizer};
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

fn canonical(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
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

fn expected_tool_names() -> Vec<String> {
    let mut names: Vec<String> = [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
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

    let path = workspace
        .join(SESSIONS_SUBDIR)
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
            for tool in ["read", "write", "edit", "bash", "glob", "grep"] {
                assert!(prompt.contains(&format!("- {tool}: ")), "missing {tool}");
            }
            let ids: Vec<&str> = sections.iter().map(|s| s.id.as_str()).collect();
            assert_eq!(ids, vec!["role", "workspace", "tools", "guidelines"]);
            assert_eq!(sections[0].title, "Role");
            assert_eq!(
                sections[0].body,
                "You are loom, a coding agent working in the user's workspace."
            );
            assert_eq!(
                sections[1].body,
                canonical(&workspace).display().to_string()
            );
            assert!(sections[2].body.contains("- read: "));
            assert!(sections[3].body.contains("- Report what changed."));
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
    assert!(system.contains("- write: "));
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

    let (reason, _events) = run(&mut session, "u3").await;
    assert_eq!(reason, AgentEndReason::Completed);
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
    // The projected transcript no longer carries the system prompt, so pick a
    // window small enough that the four seeded messages exceed the threshold.
    config.models.get_mut("test-model").unwrap().context_window = Some(4);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("summary text"),
        assistant_text("final answer"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    // Seed two completed turns directly in the store (beyond the kept turns).
    let store = FileSessionStore::new(sessions_dir(&workspace));
    let id = session.session_id().to_string();
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store.append(&id, EntryKind::Message { message }).unwrap();
    }
    assert_eq!(session.project().unwrap().len(), 4);

    let (reason, _events) = run(&mut session, "u3").await;
    assert_eq!(reason, AgentEndReason::Completed);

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
    let old_path = workspace
        .join(SESSIONS_SUBDIR)
        .join(format!("{old_id}.jsonl"));
    let old_contents = std::fs::read_to_string(&old_path).unwrap();

    let new_id = session.new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(session.session_id(), new_id);
    assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_contents);

    let new_path = workspace
        .join(SESSIONS_SUBDIR)
        .join(format!("{new_id}.jsonl"));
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

#[tokio::test]
async fn resume_restores_persisted_model_change() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider1).unwrap();
    session.switch_model("mock-other").unwrap();
    let id = session.session_id().to_string();
    drop(session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("resumed")]));
    let mut resumed =
        CodingSession::resume_with_provider(&workspace, test_config(), &id, provider2.clone())
            .unwrap();
    assert_eq!(resumed.model(), "mock-other");
    assert_eq!(resumed.provider_name(), "openai");
    assert_eq!(resumed.config().model.as_deref(), Some("mock-other"));

    assert_eq!(
        run(&mut resumed, "hello").await.0,
        AgentEndReason::Completed
    );
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "mock-other");
}

#[tokio::test]
async fn resume_invalid_persisted_model_falls_back_to_config() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::new_with_provider(&workspace, test_config(), provider1).unwrap();
    let id = session.session_id().to_string();
    drop(session);

    let store = FileSessionStore::new(sessions_dir(&workspace));
    store
        .append(
            &id,
            EntryKind::ModelChange {
                model: "totally-unknown-model".to_string(),
                provider: None,
            },
        )
        .unwrap();

    let mut resume_config = test_config();
    resume_config.provider = None;
    let provider2 = Arc::new(ScriptedProvider::new(vec![]));
    let resumed =
        CodingSession::resume_with_provider(&workspace, resume_config, &id, provider2).unwrap();
    assert_eq!(resumed.model(), "test-model");
    assert_eq!(resumed.provider_name(), "openai");
}

#[tokio::test]
async fn resume_explicit_model_overrides_persisted_model_change() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider1).unwrap();
    session.switch_model("mock-other").unwrap();
    let id = session.session_id().to_string();
    drop(session);

    let mut resume_config = test_config();
    resume_config.model = Some("test-model".to_string());
    let provider2 = Arc::new(ScriptedProvider::new(vec![]));
    let resumed = CodingSession::resume_with_provider_explicit_model(
        &workspace,
        resume_config,
        &id,
        provider2,
    )
    .unwrap();
    assert_eq!(resumed.model(), "test-model");
    assert_eq!(resumed.config().model.as_deref(), Some("test-model"));
}

#[tokio::test]
async fn resume_with_provider_continues_session() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![assistant_text("first")]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider1).unwrap();
    assert_eq!(
        run(&mut session, "hello").await.0,
        AgentEndReason::Completed
    );
    let id = session.session_id().to_string();
    let before = session.project().unwrap();
    drop(session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("second")]));
    let mut resumed =
        CodingSession::resume_with_provider(&workspace, test_config(), &id, provider2.clone())
            .unwrap();
    assert_eq!(resumed.session_id(), id);
    assert_eq!(resumed.project().unwrap(), before);

    assert_eq!(
        run(&mut resumed, "again").await.0,
        AgentEndReason::Completed
    );
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("# Role"))
    );
    let messages = &requests[0].messages;
    assert_eq!(messages[0], Message::user("hello"));
    assert_eq!(messages[1], Message::assistant_text("first"));
    assert_eq!(messages[2], Message::user("again"));

    let after = resumed.project().unwrap();
    assert_eq!(after.len(), 4);
    assert_eq!(after[0], Message::user("hello"));
    assert_eq!(after[1], Message::assistant_text("first"));
    assert_eq!(after[2], Message::user("again"));
    assert_eq!(after[3], Message::assistant_text("second"));
}

#[tokio::test]
async fn resume_missing_session_returns_session_error() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let err = match CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        "does-not-exist",
        provider,
    ) {
        Ok(_) => panic!("expected resume to fail"),
        Err(err) => err,
    };
    assert!(err.kind == loom_core::ErrorKind::Session);
}

#[test]
fn system_prompt_is_deterministic_and_lists_tools() {
    let definitions = vec![ToolDefinition {
        name: "read".to_string(),
        description: "Read a file".to_string(),
        parameters: json!({}),
    }];
    let resources = loom_resources::ResourceSet::default();
    let a = build_system_prompt(Path::new("/tmp/ws"), &definitions, &resources);
    let b = build_system_prompt(Path::new("/tmp/ws"), &definitions, &resources);
    assert_eq!(a, b);
    assert!(a.contains("# Role"));
    assert!(a.contains("loom"));
    assert!(a.contains("# Workspace"));
    assert!(a.contains("/tmp/ws"));
    assert!(a.contains("# Tools"));
    assert!(a.contains("- read: Read a file"));
    assert!(a.contains("# Guidelines"));
}

#[test]
fn render_transcript_formats_blocks() {
    let messages = vec![
        Message::user("hello"),
        Message::new(
            Role::Assistant,
            vec![
                ContentBlock::thinking("hmm"),
                ContentBlock::tool_call("c1", "read", json!({"path": "a.txt"})),
            ],
        ),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("read".to_string()),
            vec![ContentBlock::text("contents")],
            true,
        )]),
    ];
    let transcript = render_transcript(&messages);
    assert!(transcript.contains("[user]\nhello"));
    assert!(
        transcript.contains("[assistant]\ntool_call read(c1): {\"path\":\"a.txt\"}"),
        "thinking blocks must be omitted from the summarizer transcript: {transcript}"
    );
    assert!(!transcript.contains("hmm"));
    assert!(transcript.contains("[tool]\ntool_result c1 [error]: contents"));
    assert_eq!(
        render_transcript(&[Message::user("a"), Message::user("b")]),
        "[user]\na\n\n[user]\nb"
    );
}

#[tokio::test]
async fn provider_summarizer_sends_transcript_and_collects_text() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "ignored".to_string(),
        },
        ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("the "),
            ContentBlock::text("summary"),
        ])),
    ]]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer.summarize(&[Message::user("hi")]).await.unwrap();
    assert_eq!(summary, "the summary");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "test-model");
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|system| system.contains("summarize"))
    );
    assert_eq!(requests[0].messages, vec![Message::user("[user]\nhi")]);
    assert!(requests[0].tools.is_empty());
}

fn summarizer_with(responses: Vec<Vec<ModelEvent>>) -> ProviderSummarizer {
    let provider = Arc::new(ScriptedProvider::new(responses));
    ProviderSummarizer::new(provider, "test-model", ModelParams::default())
}

#[tokio::test]
async fn provider_summarizer_errors() {
    let summarizer = summarizer_with(vec![vec![ModelEvent::Error(LoomError::provider("boom"))]]);
    let err = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(err, LoomError::provider("boom"));

    let summarizer = summarizer_with(vec![vec![]]);
    let err = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(
        err,
        LoomError::provider("summarizer stream ended without a message")
    );

    let summarizer = summarizer_with(vec![assistant_text("   ")]);
    let err = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(err, LoomError::provider("summarizer returned no text"));
}

#[tokio::test]
async fn provider_summarizer_includes_custom_instructions() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary")]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer
        .summarize_with_instructions_and_cancel(
            &[Message::user("hi")],
            Some("KEEP_SENTINEL"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(summary, "summary");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(
        system.contains("KEEP_SENTINEL"),
        "custom instructions must reach the summarizer prompt: {system}"
    );
}

#[test]
fn render_transcript_truncates_large_tool_results() {
    let huge = "x".repeat(5000);
    let messages = vec![Message::tool_results(vec![ContentBlock::tool_result(
        "c1",
        Some("read".to_string()),
        vec![ContentBlock::text(huge)],
        false,
    )])];
    let transcript = render_transcript(&messages);
    assert!(
        !transcript.contains(&"x".repeat(2001)),
        "tool result text must be truncated to 2000 chars"
    );
    assert!(transcript.contains("truncated"));
}

#[tokio::test]
async fn provider_summarizer_rejects_truncated_and_tool_call_responses() {
    let mut truncated = Message::assistant(vec![ContentBlock::text("partial summary")]);
    truncated.stop_reason = Some(StopReason::MaxTokens);
    let summarizer = summarizer_with(vec![vec![ModelEvent::Message(truncated)]]);
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(
        error.message.contains("truncated"),
        "max_tokens summary must be rejected: {error:?}"
    );

    let tool_call = Message::assistant(vec![
        ContentBlock::text("summary with call"),
        ContentBlock::tool_call("c1", "read", json!({})),
    ]);
    let summarizer = summarizer_with(vec![vec![ModelEvent::Message(tool_call)]]);
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(
        error.message.contains("tool"),
        "tool-call summary must be rejected: {error:?}"
    );
}

#[tokio::test]
async fn provider_summarizer_turn_prefix_uses_dedicated_prompt() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text(
        "prefix summary",
    )]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer
        .summarize_turn_prefix_with_cancel(
            &[Message::user("hi")],
            Some("FOCUS_SENTINEL"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(summary, "prefix summary");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("Original Request"), "{system}");
    assert!(system.contains("FOCUS_SENTINEL"), "{system}");
    assert_eq!(requests[0].messages, vec![Message::user("[user]\nhi")]);
}

#[tokio::test]
async fn summary_system_prompt_uses_structured_checkpoint_format() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary")]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    summarizer.summarize(&[Message::user("hi")]).await.unwrap();
    let system = provider.requests()[0].system.clone().unwrap_or_default();
    for heading in [
        "## Goal",
        "## Constraints & Preferences",
        "## Progress",
        "## Key Decisions",
        "## Next Steps",
        "## Critical Context",
    ] {
        assert!(system.contains(heading), "missing {heading}: {system}");
    }
}
