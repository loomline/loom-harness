mod common;

use std::time::Duration;

use common::{RunBehavior, TestEnv, create_session, prompt_params, spawn_server};
use loom_core::Message;
use loom_protocol::{
    DEFAULT_SESSION_HISTORY_LIMIT, MAX_SESSION_HISTORY_LIMIT, SNAPSHOT_MESSAGE_LIMIT,
};
use loom_session::{EntryKind, SessionStore};
use serde_json::{Value, json};

fn message_ids(result: &Value) -> Vec<String> {
    result["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["entry_id"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn append_messages(env: &TestEnv, session_id: &str, start: usize, count: usize) -> Vec<String> {
    let store = env.store();
    (start..start + count)
        .map(|index| {
            let text = format!("msg-{index}");
            let message = if index % 2 == 0 {
                Message::user(text)
            } else {
                Message::assistant_text(text)
            };
            store
                .append(session_id, EntryKind::Message { message })
                .unwrap()
                .id
        })
        .collect()
}

#[tokio::test]
async fn session_history_pages_backwards_in_chronological_order() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let ids = append_messages(&env, &session_id, 0, 5);

    let page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 2}),
        )
        .await;
    assert_eq!(page["session_id"], session_id);
    assert_eq!(page["leaf"], ids[4]);
    assert_eq!(message_ids(&page), vec![ids[3].clone(), ids[4].clone()]);
    assert_eq!(page["next_cursor"], ids[3]);
    assert_eq!(
        page["messages"][0]["message"]["content"][0]["text"],
        "msg-3"
    );
    assert_eq!(
        page["messages"][1]["message"]["content"][0]["text"],
        "msg-4"
    );

    let page = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[3],
                "limit": 2
            }),
        )
        .await;
    assert_eq!(message_ids(&page), vec![ids[1].clone(), ids[2].clone()]);
    assert_eq!(page["next_cursor"], ids[1]);

    let page = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[1],
                "limit": 2
            }),
        )
        .await;
    assert_eq!(message_ids(&page), vec![ids[0].clone()]);
    assert!(page.get("next_cursor").is_none());

    let empty = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[0],
                "limit": 2
            }),
        )
        .await;
    assert!(empty["messages"].as_array().unwrap().is_empty());
    assert!(empty.get("next_cursor").is_none());

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert!(loaded["snapshot"].get("history_cursor").is_none());
}

#[tokio::test]
async fn session_history_validates_limits_cursors_and_compaction_summary() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let unknown_session = client
        .call_err("session/history", json!({"session_id": "missing-session"}))
        .await;
    assert_eq!(unknown_session["code"], -32002);

    let session_id = create_session(&mut client).await;
    let ids = append_messages(&env, &session_id, 0, 4);
    let store = env.store();
    let compaction = store
        .append(
            &session_id,
            EntryKind::Compaction {
                summary: "compacted".into(),
                replaces_up_to: ids[1].clone(),
                tokens_before: None,
                first_kept_entry_id: Some(ids[2].clone()),
            },
        )
        .unwrap();
    let tail = append_messages(&env, &session_id, 4, 1);

    let page = client
        .call("session/history", json!({"session_id": session_id}))
        .await;
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert!(messages[0].get("entry_id").is_none());
    assert_eq!(
        messages[0]["message"]["content"][0]["text"],
        "[compaction summary]\ncompacted"
    );
    assert_eq!(
        message_ids(&page),
        vec![
            String::new(),
            ids[2].clone(),
            ids[3].clone(),
            tail[0].clone()
        ]
    );
    assert!(page.get("next_cursor").is_none());

    let page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 2}),
        )
        .await;
    assert_eq!(message_ids(&page), vec![ids[3].clone(), tail[0].clone()]);
    assert_eq!(page["next_cursor"], ids[3]);

    let page = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[3],
                "limit": 2
            }),
        )
        .await;
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages[0].get("entry_id").is_none());
    assert_eq!(messages[1]["entry_id"], ids[2]);
    assert!(page.get("next_cursor").is_none());

    for cursor in [
        ids[0].clone(),
        compaction.id.clone(),
        "missing-entry".into(),
    ] {
        let error = client
            .call_err(
                "session/history",
                json!({"session_id": session_id, "before_entry_id": cursor}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        assert_eq!(error["data"]["kind"], "invalid_request");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("unknown history cursor")
        );
    }

    for limit in [0, MAX_SESSION_HISTORY_LIMIT + 1] {
        let error = client
            .call_err(
                "session/history",
                json!({"session_id": session_id, "limit": limit}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        assert_eq!(error["data"]["kind"], "invalid_request");
    }
    let missing = client.call_err("session/history", json!({})).await;
    assert_eq!(missing["code"], -32602);
}

#[tokio::test]
async fn snapshot_is_bounded_and_history_backfills_older_messages() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let total = SNAPSHOT_MESSAGE_LIMIT + 5;
    let ids = append_messages(&env, &session_id, 0, total);

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot = &loaded["snapshot"];
    let messages = snapshot["messages"].as_array().unwrap();
    assert_eq!(messages.len(), SNAPSHOT_MESSAGE_LIMIT);
    assert_eq!(messages[0]["entry_id"], ids[5]);
    assert_eq!(
        messages[SNAPSHOT_MESSAGE_LIMIT - 1]["entry_id"],
        ids[total - 1]
    );
    assert_eq!(snapshot["history_cursor"], ids[5]);

    let backfill = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": snapshot["history_cursor"],
                "limit": DEFAULT_SESSION_HISTORY_LIMIT
            }),
        )
        .await;
    assert_eq!(message_ids(&backfill), ids[..5].to_vec());
    assert!(backfill.get("next_cursor").is_none());

    let default_page = client
        .call("session/history", json!({"session_id": session_id}))
        .await;
    let default_messages = default_page["messages"].as_array().unwrap();
    assert_eq!(
        default_messages.len(),
        DEFAULT_SESSION_HISTORY_LIMIT as usize
    );
    assert_eq!(
        default_messages[0]["entry_id"],
        ids[total - DEFAULT_SESSION_HISTORY_LIMIT as usize]
    );
    assert_eq!(
        default_page["next_cursor"],
        ids[total - DEFAULT_SESSION_HISTORY_LIMIT as usize]
    );

    let max_page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": MAX_SESSION_HISTORY_LIMIT}),
        )
        .await;
    assert_eq!(max_page["messages"].as_array().unwrap().len(), total);
    assert_eq!(message_ids(&max_page), ids);
    assert!(max_page.get("next_cursor").is_none());
}

#[tokio::test]
async fn session_history_reads_during_active_turn_without_emitting_events() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "waiting", "follow_up"),
        )
        .await;
    client
        .events_until(|params| {
            matches!(
                params.event,
                loom_protocol::SessionEvent::MessageDelta { .. }
            )
        })
        .await;

    let page = tokio::time::timeout(
        Duration::from_secs(1),
        client.call("session/history", json!({"session_id": session_id})),
    )
    .await
    .expect("session/history must not wait on the active turn");
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        page["messages"][0]["message"]["content"][0]["text"],
        "waiting"
    );
    let stray: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .collect();
    assert!(stray.is_empty(), "unexpected events: {stray:?}");

    tokio::time::timeout(
        Duration::from_secs(2),
        client.call("session/cancel", json!({"session_id": session_id})),
    )
    .await
    .expect("cancel response");
    tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("turn ends");
}

#[tokio::test]
async fn snapshot_and_history_budget_large_messages_under_frame_limit_and_paginate() {
    use loom_core::ContentBlock;
    use loom_protocol::DEFAULT_MAX_FRAME_BYTES;

    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let store = env.store();

    // 8 messages of 700 KiB each (~5.6 MiB raw, exceeding DEFAULT_MAX_FRAME_BYTES).
    let huge_text = "x".repeat(700 * 1024);
    let mut ids = Vec::new();
    for index in 0..8 {
        let message = match index % 3 {
            0 => Message::user(format!("u{index}-{huge_text}")),
            1 => Message::assistant_text(format!("a{index}-{huge_text}")),
            _ => Message::new(
                loom_core::Role::Tool,
                vec![ContentBlock::tool_result(
                    format!("call-{index}"),
                    Some("read".to_string()),
                    vec![ContentBlock::text(format!("t{index}-{huge_text}"))],
                    false,
                )],
            ),
        };
        ids.push(
            store
                .append(&session_id, EntryKind::Message { message })
                .unwrap()
                .id,
        );
    }

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let load_bytes = serde_json::to_vec(&loaded).unwrap().len();
    assert!(
        load_bytes < DEFAULT_MAX_FRAME_BYTES,
        "session/load response ({load_bytes} bytes) exceeded frame limit"
    );
    let snapshot = &loaded["snapshot"];
    let mut collected = message_ids(snapshot);
    assert!(!collected.is_empty());
    assert!(
        collected.len() < ids.len(),
        "large transcript must paginate instead of sending all 8 messages at once"
    );
    let mut cursor = snapshot["history_cursor"]
        .as_str()
        .expect("history_cursor must be set when older entries are omitted")
        .to_string();

    // Cold read must apply the same preview truncation and byte budgeting.
    let cold = loom_app_server::ownership::cold_read_snapshot(&store, &session_id).unwrap();
    let cold_bytes = serde_json::to_vec(&cold).unwrap().len();
    assert!(
        cold_bytes < DEFAULT_MAX_FRAME_BYTES,
        "cold snapshot ({cold_bytes} bytes) exceeded frame limit"
    );
    assert_eq!(cold.history_cursor.as_deref(), Some(cursor.as_str()));

    // Walk backwards through session/history until all 8 entries are collected.
    let mut pages = 0usize;
    loop {
        let page = client
            .call(
                "session/history",
                json!({
                    "session_id": session_id,
                    "before_entry_id": cursor,
                    "limit": MAX_SESSION_HISTORY_LIMIT
                }),
            )
            .await;
        let page_bytes = serde_json::to_vec(&page).unwrap().len();
        assert!(
            page_bytes < DEFAULT_MAX_FRAME_BYTES,
            "session/history page ({page_bytes} bytes) exceeded frame limit"
        );
        let mut page_ids = message_ids(&page);
        assert!(
            !page_ids.is_empty(),
            "pagination must make forward progress"
        );
        page_ids.append(&mut collected);
        collected = page_ids;
        pages += 1;
        assert!(pages <= ids.len(), "pagination failed to terminate");
        match page.get("next_cursor").and_then(Value::as_str) {
            Some(next) => cursor = next.to_string(),
            None => break,
        }
    }

    assert_eq!(collected, ids);
}
