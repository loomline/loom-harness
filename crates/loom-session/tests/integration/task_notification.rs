//! Regression tests for `EntryKind::TaskNotification` projection and
//! microcompact exclusion.

use loom_core::{ArtifactRef, ContentBlock, ContextTrust, Message};
use loom_session::{
    EntryKind, MicroCompactionConfig, SessionStore, is_task_notification_message,
    microcompact_messages, project_model, task_notification_message,
};
use loom_testing::MemorySessionStore;

#[test]
fn task_notification_projects_to_s2_and_is_excluded_from_microcompact() {
    let store = MemorySessionStore::new();
    let session_id = store.create().unwrap().id;
    let artifact = ArtifactRef {
        id: "blob-1".to_string(),
        location: "blob:abc123".to_string(),
        bytes: 9_000,
        sha256: Some("abc123".to_string()),
    };

    store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("start task"),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::TaskNotification {
                task_id: "t-1".to_string(),
                kind: "job:exited".to_string(),
                text: "completed cleanly".to_string(),
                summary: Some("exit 0".to_string()),
                artifact_ref: Some(artifact),
            },
        )
        .unwrap();

    let session = store.load(&session_id).unwrap();
    let projection = project_model(&session).unwrap();
    assert_eq!(projection.messages.len(), 2);

    let notif = &projection.messages[1];
    assert!(is_task_notification_message(notif));
    assert!(!is_task_notification_message(&Message::user("hello")));
    assert_eq!(
        notif.content,
        vec![ContentBlock::Text {
            text: task_notification_message("job:exited", "t-1", "completed cleanly"),
        }]
    );
    let prov = notif.provenance.as_ref().expect("provenance set");
    assert_eq!(prov.source, "task:t-1");
    assert_eq!(prov.trust, ContextTrust::Untrusted);
    assert_eq!(prov.kind, "task_notification");

    // Microcompact must not count a TaskNotification as a user-initiated turn
    // boundary, so a bulky tool result in the same turn stays protected when
    // keep_turns == 1.
    let big_tool_result = Message::tool_results(vec![ContentBlock::ToolResult {
        tool_call_id: "call-1".to_string(),
        tool_name: Some("read".to_string()),
        content: vec![ContentBlock::Text {
            text: "a".repeat(500),
        }],
        is_error: false,
        synthetic: false,
        failure: None,
    }]);
    let messages = vec![
        Message::user("user turn 1"),
        big_tool_result.clone(),
        notif.clone(),
    ];
    let compacted = microcompact_messages(
        &messages,
        &MicroCompactionConfig {
            keep_turns: 1,
            max_tool_result_chars: 50,
            ..MicroCompactionConfig::default()
        },
    );
    assert_eq!(compacted, messages);
}
