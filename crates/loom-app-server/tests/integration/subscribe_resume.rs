use crate::common::{
    RunBehavior, TestClient, TestEnv, assistant_with_usage, create_session, prompt_params,
    spawn_server, spawn_server_with,
};
use loom_core::{AgentEndReason, AgentEvent};
use serde_json::{Value, json};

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
const TOTAL_EVENTS: u64 = 7;

async fn setup_done_session(env: &TestEnv) -> (TestClient, String, u64) {
    let (mut client, _handle) = spawn_server(env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let prompt = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    assert!(prompt["turn_id"].is_string());
    let events = client.until_agent_end().await;
    assert_eq!(events.len() as u64, TOTAL_EVENTS);
    let snapshot = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = snapshot["snapshot"]["log_epoch"].as_u64().expect("epoch");
    (client, session_id, epoch)
}

async fn assert_no_events_pending(client: &mut TestClient, session_id: &str) {
    client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    let stray: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .collect();
    assert!(stray.is_empty(), "unexpected events: {stray:?}");
}

async fn read_replay(client: &mut TestClient, count: usize) -> Vec<u64> {
    let mut seqs = Vec::with_capacity(count);
    for _ in 0..count {
        let params = client.next_event().await;
        seqs.push(params.seq);
    }
    seqs
}

#[tokio::test]
async fn subscribe_without_cursor_returns_snapshot_only() {
    let env = TestEnv::new(vec![RunBehavior::Script(short_script())]);
    let (mut client, session_id, epoch) = setup_done_session(&env).await;

    let response = client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(response["replayed"], false);
    assert_eq!(response["snapshot"]["seq"], TOTAL_EVENTS);
    assert_eq!(response["snapshot"]["log_epoch"], epoch);
    assert_eq!(response["snapshot"]["status"], "idle");
    assert_eq!(
        response["snapshot"]["messages"].as_array().unwrap().len(),
        2
    );
    assert_no_events_pending(&mut client, &session_id).await;

    // Only one cursor field present: not enough to replay.
    let only_after = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0}),
        )
        .await;
    assert_eq!(only_after["replayed"], false);
    let only_epoch = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(only_epoch["replayed"], false);
    assert_no_events_pending(&mut client, &session_id).await;
}

#[tokio::test]
async fn subscribe_replays_events_after_cursor_in_order_after_response() {
    let env = TestEnv::new(vec![RunBehavior::Script(short_script())]);
    let (mut client, session_id, epoch) = setup_done_session(&env).await;

    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert_eq!(response["snapshot"]["seq"], TOTAL_EVENTS);
    // The response must be written before any replayed notification.
    assert!(client.inbox.is_empty());
    let seqs = read_replay(&mut client, TOTAL_EVENTS as usize).await;
    assert_eq!(seqs, (1..=TOTAL_EVENTS).collect::<Vec<_>>());

    // A mid-stream cursor replays only the remaining events.
    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 4, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert!(client.inbox.is_empty());
    let seqs = read_replay(&mut client, 3).await;
    assert_eq!(seqs, vec![5, 6, 7]);

    // Cursor at the current head: valid cursor, nothing to replay.
    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": TOTAL_EVENTS, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert_no_events_pending(&mut client, &session_id).await;

    // Stale epoch falls back to a fresh snapshot without replay.
    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch + 1}),
        )
        .await;
    assert_eq!(response["replayed"], false);
    assert_eq!(response["snapshot"]["seq"], TOTAL_EVENTS);
    assert_no_events_pending(&mut client, &session_id).await;

    // Cursor beyond head is rejected as non-replayable.
    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 99, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], false);
    assert_no_events_pending(&mut client, &session_id).await;
}

#[tokio::test]
async fn repeated_subscribes_have_independent_cursors() {
    let env = TestEnv::new(vec![RunBehavior::Script(short_script())]);
    let (mut client, session_id, epoch) = setup_done_session(&env).await;

    let first = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(first["replayed"], true);
    let seqs = read_replay(&mut client, TOTAL_EVENTS as usize).await;
    assert_eq!(seqs, (1..=TOTAL_EVENTS).collect::<Vec<_>>());

    let second = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 4, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(second["replayed"], true);
    let seqs = read_replay(&mut client, 3).await;
    assert_eq!(seqs, vec![5, 6, 7]);

    // A later snapshot-only subscribe still works on the same connection.
    let third = client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(third["replayed"], false);
    assert_eq!(third["snapshot"]["seq"], TOTAL_EVENTS);
    assert_no_events_pending(&mut client, &session_id).await;
}

#[tokio::test]
async fn subscribe_journal_eviction_falls_back_to_snapshot() {
    let env = TestEnv::new(vec![RunBehavior::Script(short_script())]);
    let (mut client, session_id, epoch) = setup_done_session(&env).await;

    // A second server with a tiny journal: only the last two events survive.
    let mut config = env.server_config();
    config.max_journal_events = 2;
    let (mut small, _handle) = spawn_server_with(&env, config, 64 * 1024);
    small.initialize().await;
    // The session is already known to this env's store, so subscribe auto-loads.
    let response = small
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    // Epoch differs from the first server's runtime, so no replay either way.
    assert_eq!(response["replayed"], false);
    let _ = &mut client;

    // Create a session on this server so the epoch matches its journal.
    let second_id = create_session(&mut small).await;
    // A follow-up prompt needs another scripted behavior.
    env.push_behavior(RunBehavior::Script(short_script()));
    small
        .call(
            "session/prompt",
            prompt_params(&second_id, "hello", "follow_up"),
        )
        .await;
    small.until_agent_end().await;
    let load = small
        .call("session/load", json!({"session_id": second_id}))
        .await;
    let epoch = load["snapshot"]["log_epoch"].as_u64().expect("epoch");
    let seq = load["snapshot"]["seq"].as_u64().expect("seq");
    assert_eq!(seq, TOTAL_EVENTS);

    // Journal covers only [seq-1, seq]; cursor 0 is outside coverage.
    let response = small
        .call(
            "session/subscribe",
            json!({"session_id": second_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], false);
    assert_no_events_pending(&mut small, &second_id).await;

    // Cursor right before the retained window replays contiguously.
    let response = small
        .call(
            "session/subscribe",
            json!({"session_id": second_id, "after_seq": seq - 2, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert!(small.inbox.is_empty());
    let seqs = read_replay(&mut small, 2).await;
    assert_eq!(seqs, vec![seq - 1, seq]);

    // Within the window.
    let response = small
        .call(
            "session/subscribe",
            json!({"session_id": second_id, "after_seq": seq - 1, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    let seqs = read_replay(&mut small, 1).await;
    assert_eq!(seqs, vec![seq]);
}

#[tokio::test]
async fn resume_replays_or_falls_back_and_is_actually_monotonic_after_events() {
    let env = TestEnv::new(vec![RunBehavior::Script(short_script())]);
    let (mut client, session_id, epoch) = setup_done_session(&env).await;

    let response = client
        .call(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 2, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    assert!(client.inbox.is_empty());
    let seqs = read_replay(&mut client, 5).await;
    assert_eq!(seqs, vec![3, 4, 5, 6, 7]);

    // Stale epoch: snapshot fallback.
    let response = client
        .call(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 2, "log_epoch": epoch + 7}),
        )
        .await;
    assert_eq!(response["replayed"], false);
    assert_no_events_pending(&mut client, &session_id).await;

    // Missing required fields are invalid params.
    let missing_epoch = client
        .call_err(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 2}),
        )
        .await;
    assert_eq!(missing_epoch["code"], -32602);
    let missing_after = client
        .call_err(
            "session/resume",
            json!({"session_id": session_id, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(missing_after["code"], -32602);

    // Unknown session.
    let unknown = client
        .call_err(
            "session/resume",
            json!({"session_id": "missing", "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);
}

#[tokio::test]
async fn resume_in_new_server_autoloads_with_fresh_epoch_snapshot() {
    let env = TestEnv::new(vec![RunBehavior::Script(short_script())]);
    let (first_client, session_id, old_epoch) = {
        let mut client = {
            let (c, _h) = spawn_server(&env);
            c
        };
        client.initialize().await;
        let session_id = create_session(&mut client).await;
        client
            .call(
                "session/prompt",
                prompt_params(&session_id, "hello", "follow_up"),
            )
            .await;
        client.until_agent_end().await;
        let load = client
            .call("session/load", json!({"session_id": session_id}))
            .await;
        let epoch = load["snapshot"]["log_epoch"].as_u64().unwrap();
        (client, session_id, epoch)
    };
    drop(first_client);

    let (mut second, _handle) = spawn_server(&env);
    second.initialize().await;
    let response = second
        .call(
            "session/resume",
            json!({"session_id": session_id, "after_seq": 7, "log_epoch": old_epoch}),
        )
        .await;
    assert_eq!(response["replayed"], false);
    let snapshot = &response["snapshot"];
    assert_ne!(snapshot["log_epoch"].as_u64().unwrap(), old_epoch);
    assert_eq!(snapshot["seq"], 0);
    assert_eq!(snapshot["status"], "idle");
    assert_eq!(snapshot["messages"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["info"]["model"], "test-model");

    let requests = env.requests.lock().unwrap().clone();
    let last = requests.last().expect("factory request");
    assert_eq!(last.session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(last.model, None);
}
