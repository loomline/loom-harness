use loom_core::{
    AgentEndReason, AgentEvent, CompactionOutcome, CompactionTrigger, LoomError, ToolResult,
};
use loom_protocol::SessionEvent;
use serde_json::json;

use super::sample_usage;
use crate::common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_params, spawn_server,
    spawn_server_with,
};

#[tokio::test]
async fn cancel_ends_waiting_turn_with_synthesized_turn_end_reason() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    // Cancel with no active turn.
    let idle_cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(idle_cancel["status"], "no_active_turn");
    let unknown_cancel = client
        .call_err("session/cancel", json!({"session_id": "missing"}))
        .await;
    assert_eq!(unknown_cancel["code"], -32002);

    let result = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "start", "follow_up"),
        )
        .await;
    let turn_id = result["turn_id"].as_str().unwrap().to_string();

    // Wait until the partial delta is out, then cancel.
    client
        .events_until(|params| matches!(params.event, SessionEvent::MessageDelta { .. }))
        .await;
    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    let events = client.until_agent_end().await;
    let turn_end_index = events
        .iter()
        .position(|params| matches!(params.event, SessionEvent::TurnEnd { .. }))
        .expect("synthesized turn_end");
    let SessionEvent::TurnEnd {
        turn_id: end_turn,
        index,
        reason,
        ..
    } = &events[turn_end_index].event
    else {
        unreachable!();
    };
    assert_eq!(end_turn, &turn_id);
    assert_eq!(*index, 0);
    assert_eq!(*reason, Some(AgentEndReason::Cancelled));
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    );
    // The synthesized turn_end immediately precedes agent_end.
    assert_eq!(turn_end_index, events.len() - 2);

    let after = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(after["status"], "no_active_turn");
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["status"], "idle");
}

#[tokio::test]
async fn manual_compaction_events_and_failure_mapping() {
    let env = TestEnv::new(vec![]);
    env.push_compact(Ok(true));
    env.push_compact(Ok(false));
    env.push_compact(Err(LoomError::provider("summary failed")));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let compacted = client
        .call("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(compacted["status"], "compacted");
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;
    assert_eq!(
        events[0].event,
        SessionEvent::CompactionStart {
            trigger: CompactionTrigger::Manual
        }
    );
    assert_eq!(
        events[1].event,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Compacted,
            error: None,
            context: None,
            tokens_before: None,
            summary: None,
        }
    );

    let skipped = client
        .call("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(skipped["status"], "skipped");
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;
    assert_eq!(
        events[1].event,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Skipped,
            error: None,
            context: None,
            tokens_before: None,
            summary: None,
        }
    );

    let failed = client
        .call_err("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(failed["code"], -32603);
    assert_eq!(failed["data"]["kind"], "upstream");
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;
    let SessionEvent::CompactionEnd {
        outcome,
        error: Some(error),
        ..
    } = &events[1].event
    else {
        panic!("expected failed compaction_end");
    };
    assert_eq!(*outcome, CompactionOutcome::Failed);
    assert_eq!(error.message, "summary failed");
    assert_eq!(*env.hooks.compact_calls.lock().unwrap(), 3);

    // Compacting an unknown session is session_not_found.
    let unknown = client
        .call_err("session/compact", json!({"session_id": "missing"}))
        .await;
    assert_eq!(unknown["code"], -32002);
}

#[tokio::test]
async fn compact_during_active_turn_is_invalid_state() {
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hi", "follow_up"),
        )
        .await;
    started.notified().await;

    let error = client
        .call_err("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(error["code"], -32003);

    release.notify_one();
    client.until_agent_end().await;
    let compacted = client
        .call("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(compacted["status"], "compacted");
}

#[tokio::test]
async fn prompt_validation_and_unknown_session_errors() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let empty = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(empty["code"], -32602);

    let bad_behavior = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "x"}],
                "streaming_behavior": "later"
            }),
        )
        .await;
    assert_eq!(bad_behavior["code"], -32602);

    let missing_behavior = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "x"}]
            }),
        )
        .await;
    assert_eq!(missing_behavior["code"], -32602);

    let unknown = client
        .call_err(
            "session/prompt",
            prompt_params("nope", "hello", "follow_up"),
        )
        .await;
    assert_eq!(unknown["code"], -32002);
}

#[tokio::test]
async fn session_load_and_create_model_selection() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;

    let created = client
        .call("session/create", json!({"model": "other-model"}))
        .await;
    let session_id = created["session_id"].as_str().unwrap().to_string();
    let requests = env.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].session_id, None);
    assert_eq!(requests[0].model.as_deref(), Some("other-model"));

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["model"], "other-model");
    assert_eq!(loaded["snapshot"]["status"], "idle");
    assert_eq!(loaded["snapshot"]["seq"], 0);
    assert_eq!(loaded["snapshot"]["messages"], json!([]));
    assert_eq!(loaded["snapshot"]["pending_interactions"], json!([]));
    // Already registered: no new factory call.
    assert_eq!(env.requests.lock().unwrap().len(), 1);

    let unknown = client
        .call_err("session/load", json!({"session_id": "missing"}))
        .await;
    assert_eq!(unknown["code"], -32002);
    assert_eq!(unknown["data"]["kind"], "session");
}

fn tool_update_script() -> Vec<AgentEvent> {
    vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageStart {
            message: loom_core::Message::assistant(vec![]),
        },
        AgentEvent::MessageEnd {
            message: assistant_with_usage("hi", Some(sample_usage())),
        },
        AgentEvent::ToolExecutionStart {
            tool_call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            arguments: json!({}),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            update: json!({"kind": "stdout_delta", "delta": "streamed"}),
        },
        AgentEvent::ToolExecutionEnd {
            tool_call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            result: ToolResult::text("done"),
            is_error: false,
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ]
}

#[tokio::test]
async fn replay_omits_transient_tool_updates_but_accepts_their_cursor() {
    let env = TestEnv::new(vec![RunBehavior::Script(tool_update_script())]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "run", "follow_up"),
        )
        .await;
    let live = client.until_agent_end().await;
    assert_eq!(live.len(), 11);
    let update_seq = live
        .iter()
        .find(|params| matches!(params.event, SessionEvent::ToolUpdate { .. }))
        .expect("live tool_update")
        .seq;
    assert_eq!(
        update_seq, 7,
        "transient update carries the last durable seq"
    );
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = load["snapshot"]["log_epoch"].as_u64().unwrap();

    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    let replayed = client.until_agent_end().await;
    assert_eq!(replayed.len(), 10);
    assert!(
        replayed
            .iter()
            .all(|params| !matches!(params.event, SessionEvent::ToolUpdate { .. })),
        "tool_update must not be replayed: {replayed:?}"
    );
    let seqs: Vec<u64> = replayed.iter().map(|params| params.seq).collect();
    assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
    assert_eq!(response["snapshot"]["seq"], 10);

    // A cursor carrying the transient event's seq is the same durable position
    // as the preceding persisted event and replays the remaining durable tail.
    let response = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": update_seq, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    let after_update = client.until_agent_end().await;
    let seqs: Vec<u64> = after_update.iter().map(|params| params.seq).collect();
    assert_eq!(seqs, vec![8, 9, 10]);
}

#[tokio::test]
async fn durable_journal_does_not_persist_tool_updates() {
    let journal_dir = tempfile::tempdir().unwrap();
    let env = TestEnv::new(vec![RunBehavior::Script(tool_update_script())]);
    let config = env
        .server_config()
        .with_journal_dir(journal_dir.path().to_path_buf());
    let (mut client, handle) = spawn_server_with(&env, config.clone(), 64 * 1024);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "run", "follow_up"),
        )
        .await;
    client.until_agent_end().await;
    let journal_path = journal_dir.path().join(format!("{session_id}.jsonl"));
    let contents = std::fs::read_to_string(&journal_path).unwrap();
    assert!(
        !contents.contains("\"tool_update\""),
        "transient tool_update must not be persisted: {contents}"
    );
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = load["snapshot"]["log_epoch"].as_u64().unwrap();
    drop(client);
    let _ = handle.await;

    // The durable log restores only persisted seqs and rotates log_epoch on
    // restart so a client with a stale pre-crash epoch receives a fresh
    // snapshot, while subscribing with the current epoch replays 1..=10 without
    // transient tool_update events and continues from the durable head.
    env.push_behavior(RunBehavior::Script(tool_update_script()));
    let (mut second, handle) = spawn_server_with(&env, config, 64 * 1024);
    second.initialize().await;
    let load = second
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["seq"], 10);
    let new_epoch = load["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(
        new_epoch > epoch,
        "durable journal reopen must advance log_epoch: old={epoch}, new={new_epoch}"
    );
    let stale_response = second
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(stale_response["replayed"], false);
    let response = second
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": new_epoch}),
        )
        .await;
    assert_eq!(response["replayed"], true);
    let replayed = second.until_agent_end().await;
    assert_eq!(
        replayed.iter().map(|params| params.seq).collect::<Vec<_>>(),
        (1..=10).collect::<Vec<_>>()
    );
    assert!(
        replayed
            .iter()
            .all(|params| !matches!(params.event, SessionEvent::ToolUpdate { .. }))
    );
    second
        .call(
            "session/prompt",
            prompt_params(&session_id, "run again", "follow_up"),
        )
        .await;
    let events = second.until_agent_end().await;
    assert_eq!(events.first().unwrap().seq, 11);
    drop(handle);
}

#[tokio::test]
async fn cancel_clears_queued_follow_up_without_starting_second_turn() {
    let env = TestEnv::new(vec![
        RunBehavior::WaitCancel,
        RunBehavior::Script(vec![
            AgentEvent::AgentStart,
            AgentEvent::TurnStart { turn: 0 },
            AgentEvent::TurnEnd { turn: 0 },
            AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        ]),
    ]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    client
        .events_until(|params| matches!(params.event, SessionEvent::MessageDelta { .. }))
        .await;

    let queued = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "dropped follow-up", "follow_up"),
        )
        .await;
    assert_eq!(queued["queued"], true);

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    let events = client.until_agent_end().await;
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    );

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        env.inputs().len(),
        1,
        "cancelled session must not start queued follow-up turn"
    );
    let after = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(after["status"], "no_active_turn");
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["status"], "idle");
}

#[tokio::test]
async fn cancel_aborts_in_flight_manual_compaction() {
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let env = TestEnv::new(vec![]);
    env.set_compact_gate(started.clone(), release);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let compact_req_id = client
        .request_id("session/compact", json!({"session_id": session_id}))
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("compaction started");

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.wait_response(compact_req_id),
    )
    .await
    .expect("compact responded after cancel")
    .expect_err("cancelled compact must return error");
    assert_eq!(err["data"]["kind"], "cancelled");

    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;
    let SessionEvent::CompactionEnd {
        trigger,
        outcome,
        error: Some(error),
        ..
    } = events
        .iter()
        .find(|p| matches!(p.event, SessionEvent::CompactionEnd { .. }))
        .unwrap()
        .event
        .clone()
    else {
        panic!("expected failed compaction_end with error: {events:?}");
    };
    assert_eq!(trigger, CompactionTrigger::Manual);
    assert_eq!(outcome, CompactionOutcome::Failed);
    assert_eq!(error.kind, loom_core::ErrorKind::Cancelled);

    let after = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(after["status"], "no_active_turn");
}
