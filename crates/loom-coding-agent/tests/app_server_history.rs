mod app_server_support;

use std::sync::Arc;

use app_server_support::{create_session, spawn_server, test_config, text_prompt, text_response};
use loom_coding_agent::session::sessions_dir;
use loom_core::Message;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

#[tokio::test]
async fn coding_agent_serves_bounded_history_through_app_server_factory() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("one"),
        text_response("two"),
    ]));
    let (mut client, _handle) = spawn_server(&workspace, test_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let snapshot = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert!(snapshot["snapshot"].get("history_cursor").is_none());

    for prompt in ["hello", "again"] {
        client
            .call(
                "session/prompt",
                text_prompt(&session_id, prompt, "follow_up"),
            )
            .await;
        client.until_agent_end().await;
    }
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let ids: Vec<String> = loaded["snapshot"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["entry_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 4);
    let stored = FileSessionStore::new(sessions_dir(&workspace))
        .load(&session_id)
        .unwrap();
    let leaf = stored.leaf.clone().expect("session leaf");
    assert!(matches!(
        stored.get(&leaf).unwrap().kind,
        EntryKind::InvocationEnded { .. }
    ));

    let page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 2}),
        )
        .await;
    assert_eq!(page["session_id"], session_id);
    assert_eq!(page["leaf"], leaf);
    assert_eq!(page["messages"][0]["entry_id"], ids[2]);
    assert_eq!(page["messages"][1]["entry_id"], ids[3]);
    assert_eq!(page["messages"][0]["message"]["role"], "user");
    assert_eq!(page["messages"][1]["message"]["role"], "assistant");
    assert_eq!(page["next_cursor"], ids[2]);

    let older = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": page["next_cursor"],
                "limit": 2
            }),
        )
        .await;
    assert_eq!(older["messages"][0]["entry_id"], ids[0]);
    assert_eq!(older["messages"][1]["entry_id"], ids[1]);
    assert!(older.get("next_cursor").is_none());
    assert_eq!(
        older["messages"][0]["message"],
        json!({"role": "user", "content": [{"type": "text", "text": "hello"}]}),
        "history returns projected transcript messages: {:?}",
        Message::user("hello")
    );
}
