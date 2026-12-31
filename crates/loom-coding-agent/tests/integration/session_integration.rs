use std::sync::Arc;

use loom_artifacts::BlobStore;
use loom_coding_agent::artifacts::{FileBlobStore, sha256_hex};
use loom_coding_agent::compaction::{CodingCompactionHandler, latest_relevant_usage};
use loom_coding_agent::config::{CompactionSettings, Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, ProviderSummarizer};
use loom_compaction::{CompactionHandler, CompactionRequest};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, CompactionTrigger, ContentBlock, LoomError,
    Message, ModelEvent, ModelParams, Role, Usage,
};
use loom_session::{CompactionConfig, EntryKind, FileSessionStore, SessionStore, latest_usage};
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

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_with_usage(text: &str, usage: Usage) -> Vec<ModelEvent> {
    let mut message = Message::assistant_text(text);
    message.usage = Some(usage);
    vec![ModelEvent::Message(message)]
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    let mut message = Message::assistant(vec![ContentBlock::tool_call(id, name, arguments)]);
    message.stop_reason = Some(loom_core::StopReason::ToolUse);
    vec![ModelEvent::Message(message)]
}

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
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

fn text_of(message: &Message) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => parts.push(text.as_str()),
            ContentBlock::ToolResult { content, .. } => {
                for inner in content {
                    if let ContentBlock::Text { text } = inner {
                        parts.push(text.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn seed(store: &dyn SessionStore, id: &str, messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            store
                .append(
                    id,
                    EntryKind::Message {
                        message: message.clone(),
                    },
                )
                .unwrap()
                .id
        })
        .collect()
}

fn sample_usage(input_tokens: u64) -> Usage {
    Usage {
        input_tokens,
        output_tokens: 7,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

fn expected_tool_names() -> Vec<String> {
    let mut names: Vec<String> = [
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
        "enter_plan_mode",
        "exit_plan_mode",
        "write_plan",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    #[cfg(feature = "scripting")]
    names.extend(
        [
            "get_goal",
            "create_goal",
            "update_goal",
            "swarm",
            "teamwork",
        ]
        .map(String::from),
    );
    names.push("tool_search".to_string());
    names
}

#[tokio::test]
async fn turn_records_usage_entry_after_assistant_message() {
    let (_dir, workspace) = make_workspace();
    let usage = sample_usage(123);
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_with_usage(
        "hello", usage,
    )]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(run(&mut session, "hi").await, AgentEndReason::Completed);

    let loaded = session.load_session().unwrap();
    let usage_entries: Vec<_> = loaded
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Usage {
                usage: observed,
                model,
                ..
            } => Some((*observed, model.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(usage_entries, vec![(usage, Some("test-model".to_string()))]);
    assert_eq!(latest_usage(&loaded).unwrap(), Some(usage));
    assert_eq!(latest_relevant_usage(&loaded).unwrap(), Some(usage));

    let path = loaded.current_path().unwrap();
    let usage_index = path
        .iter()
        .position(|entry| matches!(entry.kind, EntryKind::Usage { .. }))
        .unwrap();
    assert!(matches!(
        &path[usage_index - 1].kind,
        EntryKind::Message { message } if message.role == Role::Assistant
    ));
}

#[tokio::test]
async fn project_skill_requires_trust_and_loads_when_trusted() {
    let (_dir, workspace) = make_workspace();
    let skill_dir = workspace.join(".loom/skills/m1-demo-trust-gate");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: m1-demo-trust-gate\ndescription: Demo skill for integration tests\n---\n\nFollow the demo skill body.\n",
    )
    .unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_skill", "skill", json!({"name": "m1-demo-trust-gate"})),
        assistant_text("used skill"),
    ]));
    let mut trusted_config = test_config();
    trusted_config.trust_project = true;
    let mut session = CodingSession::builder(&workspace)
        .config(trusted_config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert!(session.resources().skill("m1-demo-trust-gate").is_some());
    assert!(session.resource_errors().is_empty());
    let active_names: Vec<String> = session
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(
        active_names.contains(&"skill".to_string()),
        "{active_names:?}"
    );
    assert!(active_names.contains(&"tool_search".to_string()));

    assert_eq!(
        run(&mut session, "use the skill").await,
        AgentEndReason::Completed
    );
    let loaded = session.load_session().unwrap();
    let snapshot = loom_session::latest_prompt_snapshot(&loaded)
        .unwrap()
        .expect("turn 1 snapshot");
    assert!(
        snapshot
            .sections
            .iter()
            .any(|section| section.id == "skills" && section.title == "Skills")
    );
    assert!(snapshot.tools.contains(&"skill".to_string()));
    assert!(
        snapshot
            .prompt
            .contains("- m1-demo-trust-gate: Demo skill for integration tests")
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let request_tools: Vec<&str> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(request_tools.contains(&"skill"), "{request_tools:?}");
    let projected = session.project().unwrap();
    let tool_message = projected
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("tool result message");
    assert!(text_of(tool_message).contains("Follow the demo skill body."));

    let mut untrusted = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(Arc::new(ScriptedProvider::new(vec![assistant_text("ok")])))
        .build()
        .unwrap();
    assert!(untrusted.resources().skill("m1-demo-trust-gate").is_none());
    assert!(untrusted.resource_errors().is_empty());
    let untrusted_tools: Vec<String> = untrusted
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(!untrusted_tools.contains(&"skill".to_string()));
    assert_eq!(
        run(&mut untrusted, "hello").await,
        AgentEndReason::Completed
    );
    let untrusted_loaded = untrusted.load_session().unwrap();
    let untrusted_snapshot = loom_session::latest_prompt_snapshot(&untrusted_loaded)
        .unwrap()
        .expect("turn 1 snapshot");
    assert!(
        !untrusted_snapshot
            .sections
            .iter()
            .any(|section| section.id == "skills")
    );
    assert!(!untrusted_snapshot.prompt.contains("# Skills"));
}

#[tokio::test]
async fn toolkit_exposes_builtin_groups_and_tool_search() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let groups = session.toolkit().groups();
    let described: Vec<(String, bool, Vec<String>)> = groups
        .iter()
        .map(|group| {
            (
                group.name.clone(),
                group.default_active,
                group.tools.clone(),
            )
        })
        .collect();
    assert_eq!(
        described,
        vec![
            (
                "files".to_string(),
                true,
                vec!["read".to_string(), "write".to_string(), "edit".to_string()]
            ),
            (
                "search".to_string(),
                true,
                vec!["glob".to_string(), "grep".to_string()]
            ),
            ("shell".to_string(), true, vec!["bash".to_string()]),
            (
                "planning".to_string(),
                true,
                vec![
                    "enter_plan_mode".to_string(),
                    "exit_plan_mode".to_string(),
                    "write_plan".to_string(),
                ]
            ),
        ]
    );
    assert_eq!(
        groups
            .iter()
            .map(|group| group.description.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Read, write, and edit files in the workspace.",
            "Find files and search file contents.",
            "Run shell commands in the workspace.",
            "Enter or exit read-only planning mode.",
        ]
    );

    let names: Vec<String> = session
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert_eq!(names, expected_tool_names());

    assert_eq!(run(&mut session, "hi").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request_names: Vec<String> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert_eq!(request_names, expected_tool_names());
    assert!(
        !requests[0]
            .system
            .as_deref()
            .unwrap()
            .contains("- tool_search: ")
    );
    let loaded = session.load_session().unwrap();
    let snapshot = loom_session::latest_prompt_snapshot(&loaded)
        .unwrap()
        .expect("snapshot");
    assert_eq!(snapshot.tools, expected_tool_names());
}

#[tokio::test]
async fn file_blob_store_is_content_addressed_and_roundtrips() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("nested/.loom/blobs");
    let store = FileBlobStore::for_dir(&root);
    assert_eq!(store.root(), root.as_path());

    let payload = b"artifact payload".to_vec();
    let stored = store.put(payload.clone()).await.unwrap();
    assert!(root.is_dir(), "store must lazily create its root");
    assert_eq!(stored.id, sha256_hex(&payload));
    assert_eq!(stored.id.len(), 64);
    assert!(stored.id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(stored.bytes, payload.len());
    assert_eq!(stored.sha256.as_deref(), Some(stored.id.as_str()));
    let expected_path = root.join(&stored.id);
    assert_eq!(stored.location, expected_path.display().to_string());
    assert_eq!(std::fs::read(&expected_path).unwrap(), payload);

    let second = store.put(payload.clone()).await.unwrap();
    assert_eq!(second.id, stored.id, "identical content deduplicates");
    let files: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");

    assert_eq!(store.read(&stored, 0, 4).await.unwrap(), b"arti");
    assert_eq!(
        store.read(&stored, 9, usize::MAX).await.unwrap(),
        b"payload"
    );
    assert!(store.read(&stored, 100, 4).await.unwrap().is_empty());

    let mut invalid = stored.clone();
    invalid.id = "not-a-digest".to_string();
    let error = store.read(&invalid, 0, 4).await.unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::NotFound);

    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let failing = FileBlobStore::for_dir(blocker.join("blobs"));
    let error = failing.put(b"x".to_vec()).await.unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Internal, "{error:?}");
}

#[tokio::test]
async fn output_budget_truncates_tool_output_and_stores_artifact() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.output_budget_chars = Some(420);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call(
            "call_bash",
            "bash",
            json!({"command": "printf '%0600d' 0", "timeout": 5}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "print zeros").await,
        AgentEndReason::Completed
    );

    let projected = session.project().unwrap();
    let tool_message = projected
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("tool result message");
    let text = text_of(tool_message);
    assert!(text.contains("[output truncated:"), "{text}");
    assert!(text.contains("full output stored as artifact"), "{text}");
    let blobs_dir = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("blobs");
    assert!(text.contains(&blobs_dir.display().to_string()), "{text}");
    assert!(
        !text.contains(&"0".repeat(200)),
        "budgeted transcript still contains the full output"
    );

    let files: Vec<_> = std::fs::read_dir(&blobs_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(name.len(), 64, "{name}");
    let json_text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(json_text.contains(&"0".repeat(200)));
}

#[tokio::test]
async fn compaction_handler_records_first_kept_and_propagates_summarizer_error() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let session = store.create().unwrap();
    let id = session.id.clone();
    let entries = seed(
        store.as_ref(),
        &id,
        &[
            Message::user("u1"),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ],
    );
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };

    let failing_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("summarizer down"),
    )]]));
    let failing_summarizer: Arc<dyn loom_session::Summarizer> = Arc::new(
        ProviderSummarizer::new(failing_provider, "test-model", ModelParams::default()).with_retry(
            loom_core::RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
        ),
    );
    let failing_handler = CodingCompactionHandler::new(
        store.clone(),
        id.clone(),
        config.clone(),
        failing_summarizer,
    );
    let error = failing_handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Overflow { attempt: 1 },
            &CancellationToken::new(),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Upstream);
    assert_eq!(error.message, "summarizer down");
    assert!(error.retryable);
    assert!(
        error
            .details
            .as_ref()
            .and_then(|d| d.get("compaction_error"))
            .is_some()
    );
    assert!(
        !store
            .load(&id)
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
    );

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary text")]));
    let summarizer: Arc<dyn loom_session::Summarizer> = Arc::new(ProviderSummarizer::new(
        provider,
        "test-model",
        ModelParams::default(),
    ));
    let handler = CodingCompactionHandler::new(store.clone(), id.clone(), config, summarizer);
    assert_eq!(handler.config().keep_turns, 1);
    let replacement = handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Overflow { attempt: 1 },
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("compaction occurred");
    assert_eq!(
        replacement,
        vec![
            Message::user("[compaction summary]\nsummary text"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ]
    );

    let loaded = store.load(&id).unwrap();
    let compaction = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Compaction {
                summary,
                replaces_up_to,
                tokens_before,
                first_kept_entry_id,
            } => Some((
                summary.clone(),
                replaces_up_to.clone(),
                *tokens_before,
                first_kept_entry_id.clone(),
            )),
            _ => None,
        })
        .expect("compaction entry");
    assert_eq!(compaction.0, "summary text");
    assert_eq!(compaction.1, entries[1]);
    assert!(compaction.2.is_some());
    assert_eq!(compaction.3, Some(entries[2].clone()));
}

#[tokio::test]
async fn usage_above_threshold_triggers_pre_turn_compaction() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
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
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    seed(
        store.as_ref(),
        &id,
        &[
            Message::user("u1"),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ],
    );
    store
        .append(
            &id,
            EntryKind::Usage {
                usage: sample_usage(7_000),
                model: Some("test-model".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        )
        .unwrap();

    assert_eq!(run(&mut session, "u3").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|system| system.contains("summarize"))
    );
    assert_eq!(
        requests[1].messages[0],
        Message::user("[compaction summary]\nsummary text")
    );
    let loaded = session.load_session().unwrap();
    let compactions: Vec<_> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
        .collect();
    assert_eq!(compactions.len(), 1);
}

#[tokio::test]
async fn stale_usage_before_last_compaction_is_ignored() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("summary text"),
        assistant_text("final answer"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    seed(
        store.as_ref(),
        &id,
        &[
            Message::user("u1"),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ],
    );
    store
        .append(
            &id,
            EntryKind::Usage {
                usage: sample_usage(999_999),
                model: Some("test-model".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        )
        .unwrap();

    assert!(session.compact(true).await.unwrap().is_some());
    assert_eq!(
        session
            .load_session()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .count(),
        1
    );
    assert!(
        latest_relevant_usage(&session.load_session().unwrap())
            .unwrap()
            .is_none()
    );

    assert_eq!(run(&mut session, "u3").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "stale usage must not trigger a second compaction"
    );
    assert_eq!(
        requests[1].messages[0],
        Message::user("[compaction summary]\nsummary text")
    );
    let loaded = session.load_session().unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .count(),
        1
    );
    assert_eq!(
        session.project().unwrap().last().unwrap(),
        &Message::assistant_text("final answer")
    );
}

#[tokio::test]
async fn overflow_error_recovers_by_compacting_and_retrying() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow(
            "context window exceeded",
        ))],
        assistant_text("overflow summary"),
        assistant_text("recovered answer"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    seed(
        store.as_ref(),
        &id,
        &[
            Message::user("u1"),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ],
    );

    assert_eq!(run(&mut session, "u3").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1]
            .system
            .as_deref()
            .is_some_and(|system| system.contains("summarize"))
    );
    assert_eq!(
        requests[2].messages,
        vec![
            Message::user("[compaction summary]\noverflow summary"),
            Message::user("u2"),
            Message::assistant_text("a2"),
            Message::user("u3"),
        ]
    );

    let loaded = session.load_session().unwrap();
    let u2_id = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message }
                if message.role == Role::User && text_of(message) == "u2" =>
            {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .expect("u2 entry");
    let compaction = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Compaction {
                summary,
                first_kept_entry_id,
                ..
            } => Some((summary.clone(), first_kept_entry_id.clone())),
            _ => None,
        })
        .expect("compaction entry");
    assert_eq!(compaction.0, "overflow summary");
    assert_eq!(compaction.1, Some(u2_id));
    assert_eq!(
        session.project().unwrap(),
        vec![
            Message::user("[compaction summary]\noverflow summary"),
            Message::user("u2"),
            Message::assistant_text("a2"),
            Message::user("u3"),
            Message::assistant_text("recovered answer"),
        ]
    );
    assert_eq!(session.session_id(), id);
    assert!(loom_coding_agent::session::sessions_dir(&workspace).is_dir());
}
