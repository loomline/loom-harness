use loom_testing::ScriptedProvider;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{
    CodingSession, ProviderSummarizer, build_system_prompt, build_system_prompt_sections,
    render_transcript, sessions_dir,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, ModelParams,
    Role, SystemPrompt, ToolDefinition,
};
use loom_session::{EntryKind, Summarizer, latest_prompt_snapshot};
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

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

fn canonical(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn tool_definitions(session: &CodingSession) -> Vec<ToolDefinition> {
    session.active_tool_definitions()
}

#[test]
fn system_prompt_sections_render_v1_equivalent_text() {
    let definitions = vec![
        ToolDefinition {
            name: "read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({}),
        },
        ToolDefinition {
            name: "write".to_string(),
            description: "Write a file".to_string(),
            parameters: json!({}),
        },
    ];
    let workspace = Path::new("/tmp/loom-sections-ws");
    let resources = loom_resources::ResourceSet::default();
    let sections = build_system_prompt_sections(workspace, &definitions, &resources);
    let ids: Vec<&str> = sections.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["role", "workspace", "guidelines"]);
    let titles: Vec<&str> = sections.sections.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, vec!["Role", "Workspace", "Guidelines"]);
    assert_eq!(
        sections.sections[0].body,
        "You are loom, a coding agent working in the user's workspace."
    );
    assert!(
        sections.sections[1]
            .body
            .contains(&canonical(workspace).display().to_string())
    );
    assert_eq!(
        sections.sections[2].body,
        "- Use tools to inspect and modify files in the workspace.\n\
         - Prefer read and edit over bash for file edits.\n\
         - Paths are resolved relative to the workspace.\n\
         - For non-trivial tasks, use enter_plan_mode to plan and exit_plan_mode to submit the plan for approval.\n\
         - Keep answers concise.\n\
         - Report what changed."
    );

    let rendered = sections.render();
    assert_eq!(
        build_system_prompt(workspace, &definitions, &resources),
        rendered
    );
    assert!(rendered.starts_with("# Role\n"));
    assert!(rendered.contains("\n\n# Workspace\n"));
    assert!(!rendered.contains("# Tools"));
    assert!(!rendered.contains("- read: Read a file"));
    assert!(rendered.contains("\n\n# Guidelines\n- Use tools"));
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
async fn new_session_records_prompt_snapshot_and_v2_entries() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    let initial = session.load_session().unwrap();
    assert_eq!(initial.entries.len(), 1);
    assert!(matches!(
        initial.entries[0].kind,
        EntryKind::ModelChange { .. }
    ));
    assert!(latest_prompt_snapshot(&initial).unwrap().is_none());

    assert_eq!(run(&mut session, "hello").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded)
        .unwrap()
        .expect("turn 1 records the single effective prompt snapshot");
    assert_eq!(
        snapshot
            .sections
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["role", "workspace", "guidelines"]
    );
    assert_eq!(snapshot.tools, expected_tool_names());
    let expected =
        build_system_prompt(&workspace, &tool_definitions(&session), session.resources());
    assert_eq!(snapshot.prompt, expected);
    assert_eq!(
        snapshot.prompt,
        SystemPrompt {
            sections: snapshot.sections.clone()
        }
        .render()
    );
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Message { message } if message.role == loom_core::Role::System
        )),
        "no System Message entry is persisted"
    );
    assert_eq!(session.project().unwrap().len(), 2);

    // Every entry line in the JSONL file advertises schema version 2.
    let raw = std::fs::read_to_string(
        sessions_dir(&workspace).join(format!("{}.jsonl", session.session_id())),
    )
    .unwrap();
    let mut entry_lines = 0;
    for line in raw.lines() {
        let value: Value = serde_json::from_str(line).unwrap();
        let line_type = value.get("type").and_then(Value::as_str);
        if matches!(line_type, Some("leaf" | "commit")) {
            continue;
        }
        assert_eq!(value.get("v").and_then(Value::as_u64), Some(2), "{line}");
        entry_lines += 1;
    }
    assert_eq!(entry_lines, 6);
}

#[tokio::test]
async fn request_system_equals_rendered_sections_for_a_turn() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(run(&mut session, "hello").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let expected =
        build_system_prompt(&workspace, &tool_definitions(&session), session.resources());
    assert_eq!(requests[0].system.as_deref(), Some(expected.as_str()));
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|message| message.role != Role::System)
    );
    assert_eq!(requests[0].messages[0], Message::user("hello"));
}

#[tokio::test]
async fn unchanged_turn_does_not_append_extra_prompt_snapshot() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);

    let loaded = session.load_session().unwrap();
    let snapshots: Vec<_> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::PromptSnapshot { .. }))
        .collect();
    assert_eq!(
        snapshots.len(),
        1,
        "unchanged prompt must not append snapshots"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].system, requests[1].system);
}

#[tokio::test]
async fn resume_legacy_v1_session_reassembles_prompt_at_request_time() {
    let (_dir, workspace) = make_workspace();
    let sessions_root = loom_coding_agent::sessions_dir(&workspace);
    std::fs::create_dir_all(&sessions_root).unwrap();
    let legacy_id = "legacy-session";
    let legacy = [
        json!({
            "id": "legacy-system",
            "type": "message",
            "message": {
                "role": "system",
                "content": [{"type": "text", "text": "# Role\nlegacy prompt"}]
            }
        })
        .to_string(),
        json!({"type": "leaf", "leafId": "legacy-system"}).to_string(),
    ]
    .join("\n");
    let converted =
        loom_session::convert_bare_jsonl_to_committed(legacy_id, &format!("{legacy}\n")).unwrap();
    std::fs::write(sessions_root.join(format!("{legacy_id}.jsonl")), converted).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("resumed")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .resume(legacy_id)
        .build()
        .unwrap();

    // The v1 System message migrates to a PromptSnapshot and never projects.
    let loaded = resumed.load_session().unwrap();
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(loaded.entries[0].schema_version, 2);
    match &loaded.entries[0].kind {
        EntryKind::PromptSnapshot {
            prompt,
            sections,
            tools,
            ..
        } => {
            assert!(prompt.contains("legacy prompt"));
            assert_eq!(sections.len(), 1);
            assert_eq!(sections[0].id, "legacy-system");
            assert!(tools.is_empty());
        }
        other => panic!("expected migrated PromptSnapshot, got {other:?}"),
    }
    assert!(resumed.project().unwrap().is_empty());

    assert_eq!(run(&mut resumed, "hello").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let expected =
        build_system_prompt(&workspace, &tool_definitions(&resumed), resumed.resources());
    assert_eq!(requests[0].system.as_deref(), Some(expected.as_str()));
    assert!(expected.contains("You are loom"));
    assert_eq!(requests[0].messages, vec![Message::user("hello")]);

    let after = resumed.load_session().unwrap();
    let snapshots: Vec<_> = after
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::PromptSnapshot { .. }))
        .collect();
    assert_eq!(
        snapshots.len(),
        2,
        "current prompt snapshot appends after legacy migration"
    );
    let snapshot = latest_prompt_snapshot(&after).unwrap().unwrap();
    assert_eq!(snapshot.prompt, expected);
    assert_eq!(
        after.project().unwrap(),
        vec![Message::user("hello"), Message::assistant_text("resumed")]
    );
}

#[tokio::test]
async fn summary_request_uses_system_field() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary")]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer
        .summarize(&[Message::user("hi"), Message::assistant_text("yo")])
        .await
        .unwrap();
    assert_eq!(summary, "summary");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0]
        .system
        .as_deref()
        .expect("summarizer sets request.system");
    assert!(system.contains("summarize"));
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0].role, Role::User);
    let transcript = match &requests[0].messages[0].content[0] {
        ContentBlock::Text { text } => text.as_str(),
        other => panic!("expected text block, got {other:?}"),
    };
    assert!(transcript.contains("[user]\nhi"));
    assert!(transcript.contains("[assistant]\nyo"));
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|message| message.role != Role::System)
    );
}

#[test]
fn render_transcript_handles_hint_and_custom_blocks() {
    let message = Message::new(
        Role::Assistant,
        vec![
            ContentBlock::hint("be careful"),
            ContentBlock::custom("ui", json!({"x": 1})),
        ],
    );
    let transcript = render_transcript(&[message]);
    assert!(transcript.contains("[hint] be careful"));
    assert!(transcript.contains("[custom ui]"));
}
