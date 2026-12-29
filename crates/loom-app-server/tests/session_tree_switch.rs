mod common;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_and_run, prompt_params,
    spawn_server,
};
use loom_core::{AgentEndReason, AgentEvent, StopReason, Usage};
use loom_session::{EntryKind, SessionStore};
use serde_json::{Value, json};
use tokio::sync::Notify;

fn scripted_turn(text: &str) -> RunBehavior {
    let mut message = assistant_with_usage(text, Some(usage()));
    message.stop_reason = Some(StopReason::EndTurn);
    RunBehavior::Script(vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd { message },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ])
}

fn usage() -> Usage {
    Usage {
        input_tokens: 10,
        output_tokens: 5,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

fn message_ids(tree: &Value) -> Vec<String> {
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn tree_and_switch_leaf_without_summary_projects_target_branch() {
    let env = TestEnv::new(vec![scripted_turn("one"), scripted_turn("two")]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    prompt_and_run(&mut client, &session_id, "hello").await;
    prompt_and_run(&mut client, &session_id, "again").await;

    let tree = client
        .call("session/tree", json!({"session_id": session_id}))
        .await;
    assert_eq!(tree["session_id"], session_id);
    let ids = message_ids(&tree);
    assert_eq!(ids.len(), 4);
    let nodes = tree["nodes"].as_array().unwrap();
    let kinds: Vec<&str> = nodes
        .iter()
        .map(|node| node["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["message", "message", "message", "message"]);
    let roles: Vec<&str> = nodes
        .iter()
        .map(|node| node["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);
    let labels: Vec<&str> = nodes
        .iter()
        .map(|node| node["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, vec!["hello", "one", "again", "two"]);
    assert!(nodes[0].get("parent_id").is_none());
    assert_eq!(nodes[1]["parent_id"], ids[0]);
    assert_eq!(nodes[2]["parent_id"], ids[1]);
    assert_eq!(nodes[3]["parent_id"], ids[2]);
    for node in nodes {
        assert_eq!(node["on_path"], true);
    }
    assert_eq!(tree["leaf"], ids[3]);
    assert_eq!(tree["active_path"], json!(ids));

    let lines_before = fs::read_to_string(env.store().session_path(&session_id))
        .unwrap()
        .lines()
        .count();
    let switched = client
        .call(
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": ids[2]}),
        )
        .await;
    assert_eq!(switched["session_id"], session_id);
    assert_eq!(switched["leaf"], ids[2]);
    assert!(switched.get("summary").is_none());
    assert_eq!(env.switch_leaf_calls(), vec![(ids[2].clone(), false)]);
    let lines_after = fs::read_to_string(env.store().session_path(&session_id))
        .unwrap()
        .lines()
        .count();
    assert_eq!(lines_after, lines_before + 1);

    let tree = client
        .call("session/tree", json!({"session_id": session_id}))
        .await;
    assert_eq!(tree["leaf"], ids[2]);
    assert_eq!(tree["active_path"], json!([ids[0], ids[1], ids[2]]));
    assert_eq!(tree["nodes"][3]["on_path"], false);
    assert_eq!(message_ids(&tree), ids);

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = loaded["snapshot"]["messages"].as_array().unwrap();
    let texts: Vec<(&str, &str)> = messages
        .iter()
        .map(|entry| {
            (
                entry["message"]["role"].as_str().unwrap(),
                entry["message"]["content"][0]["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        texts,
        vec![("user", "hello"), ("assistant", "one"), ("user", "again")]
    );
    let session = env.store().load(&session_id).unwrap();
    assert_eq!(session.entries.len(), 4);
    assert_eq!(
        session.project_at(&ids[3]).unwrap().len(),
        4,
        "abandoned branch remains addressable"
    );
}

#[tokio::test]
async fn switch_leaf_with_summary_appends_branch_summary_and_updates_context() {
    let env = TestEnv::new(vec![scripted_turn("one"), scripted_turn("two")]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    prompt_and_run(&mut client, &session_id, "hello").await;
    prompt_and_run(&mut client, &session_id, "again").await;
    let before = env.store().load(&session_id).unwrap();
    let ids: Vec<String> = before
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    let old_leaf = before.leaf.clone().unwrap();

    let switched = client
        .call(
            "session/switch_leaf",
            json!({
                "session_id": session_id,
                "entry_id": ids[2],
                "summarize": true
            }),
        )
        .await;
    assert_eq!(switched["session_id"], session_id);
    assert_eq!(switched["summary"], "test branch summary");
    let summary_leaf = switched["leaf"].as_str().unwrap().to_string();
    assert_ne!(summary_leaf, ids[2]);
    assert_eq!(env.switch_leaf_calls(), vec![(ids[2].clone(), true)]);

    let loaded = env.store().load(&session_id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(summary_leaf.as_str()));
    assert_eq!(loaded.entries.len(), 5);
    let summary_entry = loaded.get(&summary_leaf).unwrap();
    assert_eq!(summary_entry.parent_id.as_deref(), Some(ids[2].as_str()));
    assert_eq!(
        summary_entry.kind,
        EntryKind::BranchSummary {
            summary: "test branch summary".into(),
            from_leaf: Some(old_leaf.clone()),
        }
    );
    assert_eq!(
        loaded.project_at(&old_leaf).unwrap().len(),
        4,
        "abandoned branch history stays intact"
    );

    let snapshot = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = snapshot["snapshot"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["message"]["content"][0]["text"], "hello");
    assert_eq!(messages[1]["message"]["content"][0]["text"], "one");
    assert_eq!(messages[2]["message"]["content"][0]["text"], "again");
    assert_eq!(
        messages[3]["message"]["content"][0]["text"],
        "[branch summary]\ntest branch summary"
    );
    assert_eq!(messages[3]["entry_id"], summary_leaf);
}

#[tokio::test]
async fn switch_leaf_rejects_unknown_targets_and_malformed_params() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let unknown = client
        .call_err(
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": "missing-entry"}),
        )
        .await;
    assert_eq!(unknown["code"], -32602);
    assert_eq!(unknown["data"]["kind"], "invalid_request");
    assert!(
        unknown["message"]
            .as_str()
            .unwrap()
            .contains("unknown session entry")
    );
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert!(loaded["snapshot"].get("status").is_some());
    assert!(env.store().load(&session_id).unwrap().leaf.is_none());

    let empty = client
        .call_err(
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": "   "}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    assert!(
        empty["message"]
            .as_str()
            .unwrap()
            .contains("entry_id must not be empty")
    );

    let missing = client
        .call_err("session/switch_leaf", json!({"session_id": session_id}))
        .await;
    assert_eq!(missing["code"], -32602);
    let malformed_tree = client.call_err("session/tree", json!({})).await;
    assert_eq!(malformed_tree["code"], -32602);

    let unknown_session_switch = client
        .call_err(
            "session/switch_leaf",
            json!({"session_id": "missing-session", "entry_id": "x"}),
        )
        .await;
    assert_eq!(unknown_session_switch["code"], -32002);
    let unknown_session_tree = client
        .call_err("session/tree", json!({"session_id": "missing-session"}))
        .await;
    assert_eq!(unknown_session_tree["code"], -32002);
}

#[tokio::test]
async fn switch_leaf_refuses_while_turn_or_compaction_is_running() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "wait", "follow_up"),
        )
        .await;
    let _ = client.next_event().await;

    // Tree reads stay available during a turn; switching does not.
    let tree = tokio::time::timeout(
        Duration::from_secs(1),
        client.call("session/tree", json!({"session_id": session_id})),
    )
    .await
    .expect("session/tree must not wait on the active turn");
    let target = message_ids(&tree)[0].clone();

    let busy_turn = tokio::time::timeout(
        Duration::from_secs(1),
        client.call_err(
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": target}),
        ),
    )
    .await
    .expect("session/switch_leaf must reject while a turn is active");
    assert_eq!(busy_turn["code"], -32003);
    assert!(env.switch_leaf_calls().is_empty());

    client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    client.until_agent_end().await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.set_compact_gate(started.clone(), release.clone());
    let compact_id = client
        .request_id("session/compact", json!({"session_id": session_id}))
        .await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("compaction started");

    let busy_compact = tokio::time::timeout(
        Duration::from_secs(1),
        client.call_err(
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": target}),
        ),
    )
    .await
    .expect("session/switch_leaf must reject while compaction is running");
    assert_eq!(busy_compact["code"], -32003);
    assert!(env.switch_leaf_calls().is_empty());

    release.notify_one();
    let compacted = client.wait_response(compact_id).await;
    assert!(compacted.is_ok(), "compaction failed: {compacted:?}");

    let switched = client
        .call(
            "session/switch_leaf",
            json!({"session_id": session_id, "entry_id": target}),
        )
        .await;
    assert_eq!(switched["leaf"], target);
    assert_eq!(env.switch_leaf_calls(), vec![(target, false)]);
}
