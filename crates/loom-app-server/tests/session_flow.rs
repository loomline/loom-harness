mod common;

use common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_params, spawn_server,
    spawn_server_with,
};
use loom_core::{
    AgentEndReason, AgentEvent, CompactionOutcome, CompactionTrigger, ContentBlock, LoomError,
    MessageDelta, RetryOutcome, StopReason, ToolResult, Usage,
};
use loom_protocol::results::{CancelStatus, CompactStatus, SessionStatus};
use loom_protocol::{SessionEvent, ToolUpdate, TruncatedOutput};
use serde_json::json;
use std::time::Duration;

fn sample_usage() -> Usage {
    Usage {
        input_tokens: 10,
        output_tokens: 5,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        budget_units: None,
    }
}

fn rich_script() -> Vec<AgentEvent> {
    let assistant = assistant_with_usage("final", Some(sample_usage()));
    let reason = LoomError::provider("slow down")
        .with_retryable(true)
        .with_details(json!({"http_status": 429}))
        .with_provider_code("rate_limit");
    vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageStart {
            message: loom_core::Message::assistant(vec![]),
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::ThinkingDelta {
                index: 0,
                delta: "hmm".to_string(),
            },
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "hel".to_string(),
            },
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "lo".to_string(),
            },
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::ToolCallStart {
                index: 1,
                id: "call-1".to_string(),
                name: "read".to_string(),
            },
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::ToolCallArgsDelta {
                index: 1,
                delta: r#"{"path":"a"}"#.to_string(),
            },
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::BlockEnd { index: 1 },
        },
        AgentEvent::MessageEnd {
            message: assistant.clone(),
        },
        AgentEvent::ToolExecutionStart {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            arguments: json!({"path": "a"}),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            update: json!({"kind": "stdout_delta", "delta": "out"}),
        },
        AgentEvent::ToolExecutionEnd {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            result: ToolResult::text("out"),
            is_error: false,
        },
        AgentEvent::RetryStart {
            attempt: 1,
            delay_ms: 250,
            reason,
        },
        AgentEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Succeeded,
        },
        AgentEvent::CompactionStart {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 1000,
            },
        },
        AgentEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 1000,
            },
            outcome: CompactionOutcome::Compacted,
            error: None,
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ]
}

#[tokio::test]
async fn prompt_streams_translated_events_with_monotonic_seq_and_persists() {
    let env = TestEnv::new(vec![RunBehavior::Script(rich_script())]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    assert_eq!(result["queued"], false);
    let turn_id = result["turn_id"].as_str().expect("turn id").to_string();

    let events = client.until_agent_end().await;
    assert_eq!(events.len(), 21);
    let mut durable_seq = 0u64;
    for params in &events {
        assert_eq!(params.session_id, session_id);
        if params.event.is_transient() {
            assert_eq!(
                params.seq, durable_seq,
                "transient events carry the current durable seq"
            );
        } else {
            durable_seq += 1;
            assert_eq!(params.seq, durable_seq, "durable seq must be contiguous");
        }
        assert!(!params.event_id.is_empty());
        assert!(params.timestamp > 0);
    }
    assert_eq!(durable_seq, 20);
    let mut ids: Vec<&str> = events.iter().map(|p| p.event_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), events.len(), "event ids are unique");

    // User message pair.
    let SessionEvent::MessageStart {
        message_id: user_message_id,
        role,
        turn_id: user_turn,
    } = &events[0].event
    else {
        panic!("expected user message_start, got {:?}", events[0].event);
    };
    assert_eq!(*role, loom_core::Role::User);
    assert_eq!(user_turn, &turn_id);
    let SessionEvent::MessageEnd {
        message_id: end_user_id,
        message: user_message,
        ..
    } = &events[1].event
    else {
        panic!("expected user message_end");
    };
    assert_eq!(user_message_id, end_user_id);
    assert_eq!(user_message.content, vec![ContentBlock::text("hello")]);

    assert_eq!(events[2].event, SessionEvent::AgentStart);
    let SessionEvent::TurnStart {
        turn_id: started_turn,
        index,
    } = &events[3].event
    else {
        panic!("expected turn_start");
    };
    assert_eq!(started_turn, &turn_id);
    assert_eq!(*index, 0);

    // Assistant message start / deltas / end share one message id.
    let SessionEvent::MessageStart {
        message_id: assistant_id,
        role,
        ..
    } = &events[4].event
    else {
        panic!("expected assistant message_start");
    };
    assert_eq!(*role, loom_core::Role::Assistant);
    for event in &events[5..11] {
        let SessionEvent::MessageDelta { message_id, delta } = &event.event else {
            panic!("expected message_delta");
        };
        assert_eq!(message_id, assistant_id);
        match delta {
            loom_protocol::MessageDelta::ThinkingDelta { index, delta } => {
                assert_eq!((*index, delta.as_str()), (0, "hmm"));
            }
            loom_protocol::MessageDelta::ThinkingSignatureDelta { .. } => {
                panic!("unexpected signature delta");
            }
            _ => {}
        }
    }
    let expected_deltas = [
        loom_protocol::MessageDelta::TextDelta {
            index: 0,
            delta: "hel".to_string(),
        },
        loom_protocol::MessageDelta::TextDelta {
            index: 0,
            delta: "lo".to_string(),
        },
        loom_protocol::MessageDelta::ToolCallStart {
            index: 1,
            id: "call-1".to_string(),
            name: "read".to_string(),
        },
        loom_protocol::MessageDelta::ToolCallArgsDelta {
            index: 1,
            delta: r#"{"path":"a"}"#.to_string(),
        },
        loom_protocol::MessageDelta::BlockEnd { index: 1 },
    ];
    for (offset, expected) in expected_deltas.iter().enumerate() {
        let SessionEvent::MessageDelta { delta, .. } = &events[6 + offset].event else {
            panic!("expected message_delta");
        };
        assert_eq!(delta, expected);
    }
    let SessionEvent::MessageEnd {
        message_id: assistant_end_id,
        message: assistant_message,
        ..
    } = &events[11].event
    else {
        panic!("expected assistant message_end");
    };
    assert_eq!(assistant_end_id, assistant_id);
    assert_eq!(assistant_message.usage, Some(sample_usage()));
    assert_eq!(assistant_message.stop_reason, Some(StopReason::EndTurn));

    // Tool lifecycle.
    assert_eq!(
        events[12].event,
        SessionEvent::ToolStart {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            arguments: json!({"path": "a"}),
        }
    );
    assert_eq!(
        events[13].event,
        SessionEvent::ToolUpdate {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            update: ToolUpdate::StdoutDelta {
                delta: "out".to_string(),
            },
        }
    );
    let SessionEvent::ToolEnd {
        tool_call_id,
        tool_name,
        result,
        is_error,
        error,
        duration_ms,
        truncated,
    } = &events[14].event
    else {
        panic!("expected tool_end");
    };
    assert_eq!(tool_call_id, "call-1");
    assert_eq!(tool_name, "read");
    assert_eq!(result.content, vec![ContentBlock::text("out")]);
    assert!(!*is_error);
    assert!(error.is_none());
    assert!(duration_ms.is_some());
    assert!(truncated.is_none());

    // Retry lifecycle carries classified error metadata.
    let SessionEvent::RetryStart {
        attempt,
        delay_ms,
        reason,
        status_code,
        provider_code,
    } = &events[15].event
    else {
        panic!("expected retry_start");
    };
    assert_eq!(*attempt, 1);
    assert_eq!(*delay_ms, 250);
    assert_eq!(reason.details, Some(json!({"http_status": 429})));
    assert_eq!(*status_code, Some(429));
    assert_eq!(provider_code.as_deref(), Some("rate_limit"));
    assert_eq!(
        events[16].event,
        SessionEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Succeeded,
        }
    );

    // Compaction lifecycle.
    assert_eq!(
        events[17].event,
        SessionEvent::CompactionStart {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 1000
            },
        }
    );
    assert_eq!(
        events[18].event,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 1000
            },
            outcome: CompactionOutcome::Compacted,
            error: None,
            context: None,
        }
    );

    let SessionEvent::TurnEnd {
        turn_id: end_turn,
        index,
        usage,
        stop_reason,
        reason,
        ..
    } = &events[19].event
    else {
        panic!("expected turn_end");
    };
    assert_eq!(end_turn, &turn_id);
    assert_eq!(*index, 0);
    assert_eq!(*usage, Some(sample_usage()));
    assert_eq!(*stop_reason, Some(StopReason::EndTurn));
    assert!(reason.is_none());
    assert_eq!(
        events[20].event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );

    // Snapshot reflects persisted transcript and idle state.
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot = &load["snapshot"];
    assert_eq!(snapshot["session_id"], session_id);
    assert_eq!(snapshot["seq"], 20);
    assert_eq!(snapshot["status"], "idle");
    assert!(snapshot.get("active_turn").is_none() || snapshot["active_turn"].is_null());
    assert_eq!(snapshot["info"]["model"], "test-model");
    let messages = snapshot["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(messages[0]["message"]["content"][0]["text"], "hello");
    assert_eq!(messages[1]["message"]["role"], "assistant");
    assert_eq!(messages[1]["message"]["content"][0]["text"], "final");
}

#[tokio::test]
async fn tool_end_maps_progress_fallback_errors_and_truncation() {
    let truncation_text = "head\n[output truncated: showing 10 of 100 chars; full output stored as artifact art-1 at file:///tmp/out.txt (100 bytes)]\ntail";
    let error = LoomError::tool("boom");
    let script = vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::ToolExecutionStart {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            arguments: json!({}),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            update: json!({"kind": "stderr_delta", "delta": "err"}),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            update: json!({"kind": "progress", "data": {"step": 2}}),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            update: json!({"kind": "mystery", "value": 7}),
        },
        AgentEvent::ToolExecutionEnd {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            result: ToolResult::text(truncation_text),
            is_error: false,
        },
        AgentEvent::ToolExecutionStart {
            tool_call_id: "c2".to_string(),
            tool_name: "bash".to_string(),
            arguments: json!({}),
        },
        AgentEvent::ToolExecutionEnd {
            tool_call_id: "c2".to_string(),
            tool_name: "bash".to_string(),
            result: ToolResult::with_error(error.clone(), "boom"),
            is_error: true,
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ];
    let env = TestEnv::new(vec![RunBehavior::Script(script)]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "run", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    let updates: Vec<_> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ToolUpdate { update, .. } => Some(update.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        vec![
            ToolUpdate::StderrDelta {
                delta: "err".to_string()
            },
            ToolUpdate::Progress {
                data: json!({"step": 2})
            },
            ToolUpdate::Progress {
                data: json!({"kind": "mystery", "value": 7})
            },
        ]
    );
    let ends: Vec<_> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_call_id,
                is_error,
                error,
                truncated,
                ..
            } => Some((
                tool_call_id.clone(),
                *is_error,
                error.clone(),
                truncated.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(ends.len(), 2);
    assert_eq!(
        ends[0].3,
        Some(TruncatedOutput {
            total_bytes: 100,
            artifact_ref: loom_core::ArtifactRef {
                id: "art-1".to_string(),
                location: "file:///tmp/out.txt".to_string(),
                bytes: 100,
                sha256: None,
            },
        })
    );
    assert!(!ends[0].1);
    assert!(ends[1].1);
    assert_eq!(ends[1].2, Some(error));
}

#[tokio::test]
async fn run_turn_failure_emits_error_and_agent_end_error() {
    let failure = LoomError::new(loom_core::ErrorKind::Internal, "backend exploded");
    let env = TestEnv::new(vec![RunBehavior::Fail(failure.clone())]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let result = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "go", "follow_up"),
        )
        .await;
    let turn_id = result["turn_id"].as_str().unwrap().to_string();
    let events = client.until_agent_end().await;
    assert_eq!(events.len(), 4);
    assert!(matches!(events[0].event, SessionEvent::MessageStart { .. }));
    assert!(matches!(events[1].event, SessionEvent::MessageEnd { .. }));
    assert_eq!(
        events[2].event,
        SessionEvent::Error {
            error: failure.clone(),
            turn_id: Some(turn_id),
        }
    );
    assert_eq!(
        events[3].event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    );
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["status"], "idle");
}

#[tokio::test]
async fn backend_error_after_agent_end_emits_single_agent_end() {
    let failure = LoomError::new(loom_core::ErrorKind::Internal, "append failed after end");
    let env = TestEnv::new(vec![RunBehavior::EndThenFail(failure.clone())]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "go", "follow_up"),
        )
        .await;
    let mut events = client
        .events_until(|params| matches!(params.event, SessionEvent::Error { .. }))
        .await;
    if let Ok(extra) = tokio::time::timeout(Duration::from_millis(200), client.next_event()).await {
        events.push(extra);
    }
    let agent_ends: Vec<_> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::AgentEnd { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        agent_ends,
        vec![AgentEndReason::Completed],
        "backend error after agent_end must not synthesize a second agent_end"
    );
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::Error { error, .. } if error == &failure
    )));
}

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

#[allow(dead_code)]
fn _statuses(status: SessionStatus, cancel: CancelStatus, compact: CompactStatus) {
    let _ = (status, cancel, compact);
}

#[tokio::test]
async fn backend_returning_without_agent_end_emits_terminal_turn_and_agent_end() {
    let events = vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageStart {
            message: loom_core::Message::assistant(vec![]),
        },
        AgentEvent::MessageEnd {
            message: assistant_with_usage("hi", Some(sample_usage())),
        },
        AgentEvent::TurnEnd { turn: 0 },
    ];
    let env = TestEnv::new(vec![RunBehavior::Script(events)]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    let events = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("backend without AgentEnd must still terminate the turn");
    let tail = &events[events.len() - 2..];
    assert!(
        matches!(
            &tail[0].event,
            SessionEvent::TurnEnd {
                index: 0,
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..
                }),
                ..
            }
        ),
        "expected closing turn_end before agent_end: {events:?}"
    );
    assert_eq!(
        tail[1].event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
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

    // The durable log restores only persisted seqs: the transient update left
    // no gap, so replay from zero succeeds without it and the next session
    // event continues from the durable head.
    env.push_behavior(RunBehavior::Script(tool_update_script()));
    let (mut second, handle) = spawn_server_with(&env, config, 64 * 1024);
    second.initialize().await;
    let load = second
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["seq"], 10);
    let response = second
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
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
