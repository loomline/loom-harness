use std::sync::Arc;

use crate::app_server_support::{
    create_session, spawn_server, test_config, text_prompt, text_response,
};
use loom_core::Role;
use loom_protocol::SessionEvent;
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

#[tokio::test]
async fn real_backend_prompt_emits_one_user_message_pair() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_response("hello")]));
    let (mut client, _handle) = spawn_server(&workspace, test_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hi there", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;

    let user_starts: Vec<String> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageStart {
                role: Role::User,
                message_id,
                ..
            } => Some(message_id.clone()),
            _ => None,
        })
        .collect();
    let user_ends: Vec<String> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } if message.role == Role::User => Some(message_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_starts.len(),
        1,
        "exactly one synthesized user message_start per prompt: {events:?}"
    );
    assert_eq!(
        user_ends.len(),
        1,
        "exactly one user message_end per prompt: {events:?}"
    );
    assert_eq!(user_starts[0], user_ends[0]);
}
