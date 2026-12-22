mod session_support;

use std::sync::Arc;

use loom_core::{AgentEndReason, ModelEvent, Role};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, bypass_config};

#[tokio::test]
async fn resume_loads_persisted_transcript_without_writing_initial_entries() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("first reply"),
    )]]));
    let mut session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(provider),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    let session_id = session.session_id().to_string();
    session
        .run_turn(
            "first prompt",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let before_entries = env.store.entries(&session_id).unwrap();
    let before_len = before_entries.len();
    drop(session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("second reply"),
    )]]));
    let mut resumed = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        session_id.clone(),
        Some(provider2.clone()),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(resumed.session_id(), session_id);
    assert_eq!(resumed.workspace(), env.workspace.as_path());
    assert_eq!(env.store.entries(&session_id).unwrap().len(), before_len);
    let projected = resumed.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(roles, vec![Role::User, Role::Assistant]);

    let reason = resumed
        .run_turn(
            "second prompt",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    let request_roles: Vec<Role> = requests[0]
        .messages
        .iter()
        .map(|message| message.role)
        .collect();
    assert_eq!(request_roles, vec![Role::User, Role::Assistant, Role::User]);
    let projected = resumed.project().unwrap();
    let total_user_text: String = projected
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("|");
    assert_eq!(total_user_text, "first prompt|second prompt");

    let after_entries = env.store.entries(&session_id).unwrap();
    assert_eq!(
        after_entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::ModelChange { .. }))
            .count(),
        1
    );
    assert!(after_entries.len() >= before_len + 2);
}

#[tokio::test]
async fn resume_unknown_session_id_errors_without_creating_session() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let error = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        "missing-session",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    )
    .err()
    .expect("unknown session must fail");
    assert!(!error.to_string().is_empty());
    assert!(env.store.sessions().is_empty());
}

#[tokio::test]
async fn resume_keeps_raw_interrupted_entries_in_store_and_normalizes_provider_request() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "partial".into(),
        },
        ModelEvent::Error(loom_core::LoomError::provider("upstream broke")),
    ]]));
    let mut session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(provider),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    let session_id = session.session_id().to_string();
    let reason = session
        .run_turn(
            "first prompt",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    drop(session);

    // Persisted JSONL audit log retains the interrupted assistant message verbatim.
    let entries = env.store.entries(&session_id).unwrap();
    assert!(
        entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Message { message }
                if message.role == Role::Assistant
                    && message.stop_reason == Some(loom_core::StopReason::Error)
        )),
        "expected interrupted assistant audit entry in store: {entries:?}"
    );

    let provider2 = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("recovered"),
    )]]));
    let mut resumed = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        session_id.clone(),
        Some(provider2.clone()),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(
        resumed.project().unwrap().iter().any(|message| {
            message.role == Role::Assistant
                && message.stop_reason == Some(loom_core::StopReason::Error)
        }),
        "session projection must remain untouched for audit/UI consumers"
    );

    let reason2 = resumed
        .run_turn(
            "second prompt",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason2, AgentEndReason::Completed);

    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].messages.iter().all(|message| {
            !(message.role == Role::Assistant
                && matches!(
                    message.stop_reason,
                    Some(loom_core::StopReason::Error | loom_core::StopReason::Cancelled)
                ))
        }),
        "provider request must strip interrupted assistant turn: {:?}",
        requests[0].messages
    );
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>(),
        vec![Role::User, Role::User]
    );
}
