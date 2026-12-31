use crate::common;
use crate::common::{TestEnv, create_session, spawn_server};
use loom_session::{EntryKind, SessionStore, SubagentNotificationKind};
use serde_json::json;

#[tokio::test]
async fn session_list_uses_host_decorator_for_parent_session_id() {
    let env = TestEnv::new(vec![]);
    let decorator: loom_app_server::SessionListDecorator = std::sync::Arc::new(|session, entry| {
        entry.relationship = session.entries.iter().find_map(|entry| {
            let EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } = &entry.kind
            else {
                return None;
            };
            if namespace != "host-relationship" {
                return None;
            }
            let parent = data.get("parent_session_id")?.as_str()?;
            (parent != session.id).then(|| loom_protocol::SessionRelationship {
                parent_session_id: Some(parent.to_string()),
                kind: None,
            })
        });
    });
    let config = env.server_config().with_session_list_decorator(decorator);
    let (mut client, _handle) = common::spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    let parent = create_session(&mut client).await;
    let child = create_session(&mut client).await;
    let ordinary = create_session(&mut client).await;
    let store = env.store();
    store
        .append(
            &child,
            EntryKind::Custom {
                namespace: Some("host-relationship".to_string()),
                data: json!({"parent_session_id": parent}),
            },
        )
        .unwrap();

    let listed = client.call("session/list", json!({})).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3);
    let child_entry = sessions
        .iter()
        .find(|entry| entry["session_id"] == child)
        .unwrap();
    assert_eq!(child_entry["relationship"]["parent_session_id"], parent);
    for id in [&parent, &ordinary] {
        let entry = sessions
            .iter()
            .find(|entry| entry["session_id"] == *id)
            .unwrap();
        assert!(
            entry.get("relationship").is_none(),
            "ordinary session must omit relationship: {entry}"
        );
    }
}

#[tokio::test]
async fn session_list_does_not_hardcode_subagent_relationship_records() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let parent = create_session(&mut client).await;
    let child = create_session(&mut client).await;
    env.store()
        .append(
            &child,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({"parent_session_id": parent, "mode": "fresh"}),
            },
        )
        .unwrap();
    let listed = client.call("session/list", json!({})).await;
    let child_entry = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == child)
        .unwrap();
    assert!(
        child_entry.get("relationship").is_none(),
        "host relationship derivation belongs to the host decorator: {child_entry}"
    );
}

#[tokio::test]
async fn session_load_snapshot_includes_subagent_notification_projection() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    env.store()
        .append(
            &session_id,
            EntryKind::SubagentNotification {
                child_session_id: "child-1".to_string(),
                kind: SubagentNotificationKind::Completed,
                text: "finished".to_string(),
                definition: Some("reviewer".to_string()),
                tool_use_id: None,
                usage: None,
            },
        )
        .unwrap();
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = loaded["snapshot"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(
        messages[0]["message"]["content"][0]["text"],
        "[subagent notification: completed]\nchild: child-1\ndefinition: reviewer\n\nfinished"
    );
}
