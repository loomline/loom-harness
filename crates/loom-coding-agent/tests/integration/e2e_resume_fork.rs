use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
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

fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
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

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    let mut events: Vec<AgentEvent> = Vec::new();
    session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap()
}

#[tokio::test]
async fn resume_sees_full_transcript_and_fork_branches_in_same_file() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    // Initial session: one turn with a tool call plus a final answer.
    let provider1 = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call(
            "call_write",
            "write",
            json!({"path": "src/data.txt", "content": "hello\nworld\n"}),
        ),
        assistant_text("created"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider1.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    assert_eq!(
        run(&mut session, "create file").await,
        AgentEndReason::Completed
    );
    let prior_transcript = session.project().unwrap();
    assert_eq!(prior_transcript.len(), 4);
    assert_eq!(prior_transcript[0], Message::user("create file"));
    assert_eq!(prior_transcript[1].role, Role::Assistant);
    assert_eq!(prior_transcript[2].role, Role::Tool);
    assert_eq!(prior_transcript[3], Message::assistant_text("created"));
    drop(session);

    // Resume with a fresh scripted provider and run another turn.
    let provider2 = Arc::new(ScriptedProvider::new(vec![
        assistant_text("after resume"),
        assistant_text("resume branch summary"),
        assistant_text("branch answer"),
    ]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider2.clone())
        .resume(&session_id)
        .build()
        .unwrap();
    assert_eq!(resumed.session_id(), session_id);
    assert_eq!(resumed.project().unwrap(), prior_transcript);

    assert_eq!(
        run(&mut resumed, "follow up").await,
        AgentEndReason::Completed
    );

    // The resumed provider's first request carried the full prior transcript
    // at request time (`system` field, no System messages) and ended with the
    // new user message.
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("# Role"))
    );
    let first_request_messages = &requests[0].messages;
    assert_eq!(first_request_messages.len(), prior_transcript.len() + 1);
    assert_eq!(
        first_request_messages[..prior_transcript.len()],
        prior_transcript[..]
    );
    assert_eq!(first_request_messages[0], Message::user("create file"));
    assert_eq!(first_request_messages[2].role, Role::Tool);
    assert_eq!(
        first_request_messages.last().unwrap(),
        &Message::user("follow up")
    );

    let full_transcript = resumed.project().unwrap();
    assert_eq!(full_transcript.len(), 6);
    assert_eq!(full_transcript[4], Message::user("follow up"));
    assert_eq!(full_transcript[5], Message::assistant_text("after resume"));

    let loaded = resumed.load_session().unwrap();
    let old_leaf = loaded.leaf.clone().expect("session has a leaf");
    let first_user_entry_id = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(entry.id.clone()),
            _ => None,
        })
        .expect("expected a user message entry");

    // Fork at the first user message; the abandoned tail is summarized and the
    // summary entry becomes the new leaf.
    let summary = resumed.fork(&first_user_entry_id).await.unwrap();
    assert_eq!(summary.as_deref(), Some("resume branch summary"));
    let forked_projection = resumed.project().unwrap();
    assert_eq!(
        forked_projection,
        vec![
            Message::user("create file"),
            Message::user("[branch summary]\nresume branch summary")
        ]
    );
    let forked_leaf = resumed.load_session().unwrap().leaf.clone().unwrap();
    assert_ne!(forked_leaf, first_user_entry_id);

    // Run a new turn on the branch.
    assert_eq!(
        run(&mut resumed, "branch input").await,
        AgentEndReason::Completed
    );
    let branch_projection = resumed.project().unwrap();
    assert_eq!(
        branch_projection,
        vec![
            Message::user("create file"),
            Message::user("[branch summary]\nresume branch summary"),
            Message::user("branch input"),
            Message::assistant_text("branch answer"),
        ]
    );

    // The original leaf still projects the old full transcript.
    let reloaded = resumed.load_session().unwrap();
    let original_projection = reloaded.project_at(&old_leaf).unwrap();
    assert_eq!(original_projection, full_transcript);

    // Still a single session file containing both branches' entries.
    let store = FileSessionStore::new(sessions_dir(&workspace));
    let sessions = store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, session_id);
    assert_eq!(
        sessions[0].leaf.as_deref(),
        reloaded.leaf.as_deref(),
        "session summary leaf matches the reloaded session leaf"
    );
    let has_branch_answer = reloaded.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::Message { message }
                if *message == Message::assistant_text("branch answer")
        )
    });
    let has_original_answer = reloaded.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::Message { message }
                if *message == Message::assistant_text("after resume")
        )
    });
    assert!(has_branch_answer, "missing branch assistant entry");
    assert!(has_original_answer, "missing original assistant entry");
    assert!(reloaded.entries.iter().any(|entry| entry.id == old_leaf));
    // Both branch leaves are reachable in the same entry set.
    // Path lengths include ModelChange, PromptSnapshot, invocation boundaries,
    // and operation intent/outcome entries.
    assert_eq!(reloaded.path(&old_leaf).unwrap().len(), 14);
    let branch_leaf = reloaded.leaf.clone().unwrap();
    assert_eq!(reloaded.path(&branch_leaf).unwrap().len(), 9);
}
