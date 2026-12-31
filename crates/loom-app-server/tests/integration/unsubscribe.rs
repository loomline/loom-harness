use std::sync::Arc;
use std::time::Duration;

use crate::common::extension_ui::{ExtensionUiCommand, ExtensionUiOutcome};
use crate::common::{
    RunBehavior, TestClient, TestEnv, assert_no_pending_events, assistant_with_usage,
    create_session, prompt_params, spawn_server,
};
use loom_core::{AgentEndReason, AgentEvent, ErrorKind};
use loom_protocol::{SessionEvent, UiDocument, UiNode};
use serde_json::{Value, json};
use tokio::sync::Notify;

fn short_script() -> Vec<AgentEvent> {
    vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd {
            message: assistant_with_usage("one", None),
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ]
}

/// Total events for one prompt with [`short_script`]: 2 user events + 5.
const TOTAL_EVENTS: usize = 7;

async fn next_notification(client: &mut TestClient, method: &str) -> Value {
    if let Some(position) = client
        .inbox
        .iter()
        .position(|message| message.get("method").and_then(Value::as_str) == Some(method))
    {
        return client.inbox.remove(position);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = client.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some(method) {
                return message;
            }
            if message.get("method").is_some() {
                client.inbox.push(message);
            } else {
                client.responses.push(message);
            }
        }
    })
    .await
    .expect("notification before timeout")
}

#[tokio::test]
async fn unsubscribe_stops_events_and_load_restarts_fresh_runtime() {
    let env = TestEnv::new(vec![
        RunBehavior::Script(short_script()),
        RunBehavior::Script(short_script()),
    ]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert_eq!(events.len(), TOTAL_EVENTS);
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let old_epoch = loaded["snapshot"]["log_epoch"].as_u64().expect("epoch");
    assert_eq!(loaded["snapshot"]["seq"], TOTAL_EVENTS as u64);

    let result = client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        result,
        json!({"session_id": session_id, "unsubscribed": true})
    );

    // The runtime is no longer registered on this connection.
    let error = client
        .call_err(
            "session/prompt",
            prompt_params(&session_id, "again", "follow_up"),
        )
        .await;
    assert_eq!(error["code"], -32002);
    assert_no_pending_events(&mut client, &session_id).await;

    // Loading after unsubscribe registers a fresh runtime; the old runtime's
    // epoch and seq are gone and events start over from seq 1.
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let new_epoch = loaded["snapshot"]["log_epoch"].as_u64().expect("epoch");
    assert_ne!(new_epoch, old_epoch);
    assert_eq!(loaded["snapshot"]["seq"], 0);
    assert_eq!(loaded["snapshot"]["messages"].as_array().unwrap().len(), 2);

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "again", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert_eq!(events.len(), TOTAL_EVENTS);
    assert_eq!(events.first().unwrap().seq, 1);
    assert_eq!(events.last().unwrap().seq, TOTAL_EVENTS as u64);
    assert!(events.iter().all(|event| event.session_id == session_id));
}

#[tokio::test]
async fn unsubscribe_is_idempotent_connection_scoped_and_leaves_other_sessions() {
    let env = TestEnv::new(vec![
        RunBehavior::Script(short_script()),
        RunBehavior::Script(short_script()),
    ]);
    let (mut first, _first_handle) = spawn_server(&env);
    let (mut second, _second_handle) = spawn_server(&env);
    first.initialize().await;
    second.initialize().await;
    let session_a = create_session(&mut first).await;
    let session_b = create_session(&mut first).await;

    // Unregistering a session registered on another connection reports false
    // and must not detach that connection's runtime.
    let foreign = second
        .call("session/unsubscribe", json!({"session_id": session_a}))
        .await;
    assert_eq!(
        foreign,
        json!({"session_id": session_a, "unsubscribed": false})
    );

    // Nonexistent ids are not errors: the call is connection-scoped and
    // idempotent.
    let unknown = first
        .call("session/unsubscribe", json!({"session_id": "missing"}))
        .await;
    assert_eq!(
        unknown,
        json!({"session_id": "missing", "unsubscribed": false})
    );

    let detached = first
        .call("session/unsubscribe", json!({"session_id": session_a}))
        .await;
    assert_eq!(
        detached,
        json!({"session_id": session_a, "unsubscribed": true})
    );
    let repeated = first
        .call("session/unsubscribe", json!({"session_id": session_a}))
        .await;
    assert_eq!(
        repeated,
        json!({"session_id": session_a, "unsubscribed": false})
    );

    // Session A is unregistered while session B on the same connection still
    // receives events normally.
    let error = first
        .call_err(
            "session/prompt",
            prompt_params(&session_a, "hello", "follow_up"),
        )
        .await;
    assert_eq!(error["code"], -32002);
    first
        .call(
            "session/prompt",
            prompt_params(&session_b, "hello", "follow_up"),
        )
        .await;
    let events = first.until_agent_end().await;
    assert_eq!(events.len(), TOTAL_EVENTS);
    assert!(events.iter().all(|event| event.session_id == session_b));

    // The second connection observing B does not own its registration, and
    // unsubscribing B only affects the first connection.
    let foreign_b = second
        .call("session/unsubscribe", json!({"session_id": session_b}))
        .await;
    assert_eq!(
        foreign_b,
        json!({"session_id": session_b, "unsubscribed": false})
    );
    let detached_b = first
        .call("session/unsubscribe", json!({"session_id": session_b}))
        .await;
    assert_eq!(
        detached_b,
        json!({"session_id": session_b, "unsubscribed": true})
    );
}

#[tokio::test]
async fn unsubscribe_rejects_active_turn_until_it_finishes() {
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
    client
        .events_until(|params| matches!(params.event, SessionEvent::MessageDelta { .. }))
        .await;

    let error = client
        .call_err("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(error["code"], -32003);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("while a turn is running")
    );

    // The session stays registered and active until the caller cancels and
    // the turn ends; only then does unsubscribe succeed.
    let cancelled = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancelled["status"], "cancelling");
    client.until_agent_end().await;

    let result = client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        result,
        json!({"session_id": session_id, "unsubscribed": true})
    );
    let error = client
        .call_err(
            "session/prompt",
            prompt_params(&session_id, "after", "follow_up"),
        )
        .await;
    assert_eq!(error["code"], -32002);
}

#[tokio::test]
async fn unsubscribe_rejects_active_compaction_until_it_finishes() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.set_compact_gate(started.clone(), release.clone());

    let compact_id = client
        .request_id("session/compact", json!({"session_id": session_id}))
        .await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("compaction started");

    let error = client
        .call_err("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(error["code"], -32003);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("while compaction is in progress")
    );

    release.notify_one();
    let compacted = client.wait_response(compact_id).await.unwrap();
    assert_eq!(compacted["status"], "compacted");
    client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;

    let result = client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        result,
        json!({"session_id": session_id, "unsubscribed": true})
    );
    let error = client
        .call_err("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(error["code"], -32002);
}

#[tokio::test]
async fn unsubscribe_closes_pending_extension_ui_and_fails_waiter() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: UiDocument {
            title: Some("Deploy".into()),
            body: vec![UiNode::Text {
                text: "Confirm".into(),
                link: None,
            }],
            actions: Vec::new(),
        },
        update: None,
    });
    let (mut client, _handle) = spawn_server(&env);
    let initialized = client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": {"extension_ui": true}
            }),
        )
        .await;
    assert_eq!(initialized["protocol_version"], 1);
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"]
        .as_str()
        .expect("request id")
        .to_string();

    let result = client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        result,
        json!({"session_id": session_id, "unsubscribed": true})
    );

    let close = next_notification(&mut client, "extension/ui/close").await;
    assert_eq!(close["params"]["request_id"], request_id);
    assert_eq!(close["params"]["reason"], "unsubscribed");

    let command_error = client
        .wait_response(command_id)
        .await
        .expect_err("closing pending UI must fail the waiting command");
    assert_eq!(command_error["code"], -32004);
    assert_eq!(command_error["data"]["kind"], "cancelled");
    assert_eq!(command_error["data"]["details"]["reason"], "unsubscribed");

    let outcomes = env.extension_ui_outcomes();
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(
        &outcomes[0],
        ExtensionUiOutcome::Error {
            kind: ErrorKind::Cancelled,
            details: Some(details),
            ..
        } if details["reason"] == "unsubscribed"
    ));

    let resolved = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(
        resolved,
        json!({"request_id": request_id, "resolved": false})
    );
}
