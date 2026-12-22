use std::sync::Arc;

use loom_coding_agent::config::{CompactionSettings, Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEvent, CompactionOutcome, CompactionTrigger, ContentBlock, Message, ModelEvent, Role,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn threshold_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(4),
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    config
}

fn seed_two_turns(session: &CodingSession, workspace: &std::path::Path) {
    let store = FileSessionStore::new(sessions_dir(workspace));
    let id = session.session_id().to_string();
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store.append(&id, EntryKind::Message { message }).unwrap();
    }
}

#[tokio::test]
async fn preturn_threshold_compaction_emits_compacted_events_before_assistant() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("summary"))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("done"),
        ]))],
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, threshold_config(), provider).unwrap();
    seed_two_turns(&session, &workspace);

    let mut events: Vec<AgentEvent> = Vec::new();
    session
        .run_turn("u3", loom_core::CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();

    let start_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::CompactionStart {
                    trigger: CompactionTrigger::Threshold { .. }
                }
            )
        })
        .expect("pre-turn threshold compaction_start event");
    let end_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    ..
                }
            )
        })
        .expect("pre-turn compaction_end compacted event");
    let assistant_end_pos = events
        .iter()
        .position(|event| match event {
            AgentEvent::MessageEnd { message } => message.role == Role::Assistant,
            _ => false,
        })
        .expect("assistant message_end");
    assert!(
        start_pos < end_pos && end_pos < assistant_end_pos,
        "compaction events must precede the assistant message completion: {events:?}"
    );
}
