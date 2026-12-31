use serde_json::json;

use loom_core::{
    AgentEndReason, AgentEvent, CompactionOutcome, CompactionTrigger, ContentBlock, ErrorKind,
    ErrorPhase, LoomError, Message, MessageDelta, ModelEvent, RetryOutcome, ToolResult,
};

fn assert_roundtrip<T>(value: &T, expected: serde_json::Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let encoded = serde_json::to_value(value).unwrap();
    assert_eq!(encoded, expected);
    let decoded: T = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(&decoded, value, "roundtrip failed for {encoded}");
}

#[test]
fn message_deltas_carry_index_and_snake_case_tags() {
    let cases = [
        (
            MessageDelta::TextDelta {
                index: 0,
                delta: "hi".into(),
            },
            json!({"type": "text_delta", "index": 0, "delta": "hi"}),
        ),
        (
            MessageDelta::ThinkingDelta {
                index: 1,
                delta: "hmm".into(),
            },
            json!({"type": "thinking_delta", "index": 1, "delta": "hmm"}),
        ),
        (
            MessageDelta::SignatureDelta {
                index: 2,
                delta: "sig".into(),
            },
            json!({"type": "signature_delta", "index": 2, "delta": "sig"}),
        ),
        (
            MessageDelta::ToolCallStart {
                index: 3,
                id: "c1".into(),
                name: "bash".into(),
            },
            json!({"type": "tool_call_start", "index": 3, "id": "c1", "name": "bash"}),
        ),
        (
            MessageDelta::ToolCallArgsDelta {
                index: 3,
                delta: "{\"a\":".into(),
            },
            json!({"type": "tool_call_args_delta", "index": 3, "delta": "{\"a\":"}),
        ),
        (
            MessageDelta::BlockEnd { index: 3 },
            json!({"type": "block_end", "index": 3}),
        ),
    ];
    for (delta, expected) in cases {
        assert_roundtrip(&delta, expected);
    }
}

#[test]
fn model_event_all_variants_serialize_and_roundtrip() {
    let error = LoomError::provider("overloaded")
        .with_retry_after_ms(250)
        .with_details(json!({"http_status": 529}));
    let message = Message::assistant_text("hello");
    let events = vec![
        (
            ModelEvent::TextDelta {
                index: 0,
                delta: "hi".into(),
            },
            json!({"type": "text_delta", "index": 0, "delta": "hi"}),
        ),
        (
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: "t".into(),
            },
            json!({"type": "thinking_delta", "index": 0, "delta": "t"}),
        ),
        (
            ModelEvent::SignatureDelta {
                index: 0,
                delta: "s".into(),
            },
            json!({"type": "signature_delta", "index": 0, "delta": "s"}),
        ),
        (
            ModelEvent::ToolCallStart {
                index: 1,
                id: "c1".into(),
                name: "read".into(),
            },
            json!({"type": "tool_call_start", "index": 1, "id": "c1", "name": "read"}),
        ),
        (
            ModelEvent::ToolCallArgsDelta {
                index: 1,
                delta: "{}".into(),
            },
            json!({"type": "tool_call_args_delta", "index": 1, "delta": "{}"}),
        ),
        (
            ModelEvent::BlockEnd { index: 1 },
            json!({"type": "block_end", "index": 1}),
        ),
        (
            ModelEvent::RetryStart {
                attempt: 2,
                delay_ms: 500,
                reason: error.clone(),
            },
            json!({
                "type": "retry_start",
                "attempt": 2,
                "delay_ms": 500,
                "reason": {
                    "kind": "upstream",
                    "message": "overloaded",
                    "retryable": true,
                    "retry_after_ms": 250,
                    "details": {"http_status": 529}
                }
            }),
        ),
        (
            ModelEvent::RetryEnd {
                attempt: 2,
                outcome: RetryOutcome::Cancelled,
            },
            json!({"type": "retry_end", "attempt": 2, "outcome": "cancelled"}),
        ),
        (
            ModelEvent::CompactionStart {
                trigger: CompactionTrigger::Manual,
            },
            json!({"type": "compaction_start", "trigger": {"type": "manual"}}),
        ),
        (
            ModelEvent::CompactionEnd {
                trigger: CompactionTrigger::Overflow { attempt: 1 },
                outcome: CompactionOutcome::Failed,
                error: None,
            },
            json!({
                "type": "compaction_end",
                "trigger": {"type": "overflow", "attempt": 1},
                "outcome": "failed"
            }),
        ),
        (
            ModelEvent::CompactionEnd {
                trigger: CompactionTrigger::Threshold {
                    estimated_tokens: 10,
                },
                outcome: CompactionOutcome::Skipped,
                error: Some(error.clone()),
            },
            json!({
                "type": "compaction_end",
                "trigger": {"type": "threshold", "estimated_tokens": 10},
                "outcome": "skipped",
                "error": {
                    "kind": "upstream",
                    "message": "overloaded",
                    "retryable": true,
                    "retry_after_ms": 250,
                    "details": {"http_status": 529}
                }
            }),
        ),
        (
            ModelEvent::ContextReplaced {
                messages: vec![message.clone()],
            },
            json!({
                "type": "context_replaced",
                "messages": [{
                    "role": "assistant",
                    "content": [{"type": "text", "text": "hello"}]
                }]
            }),
        ),
        (
            ModelEvent::Message(message.clone()),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": "hello"}]
            }),
        ),
        (
            ModelEvent::Error(error.clone()),
            json!({
                "type": "error",
                "error": {
                    "kind": "upstream",
                    "message": "overloaded",
                    "retryable": true,
                    "retry_after_ms": 250,
                    "details": {"http_status": 529}
                }
            }),
        ),
    ];
    for (event, expected) in events {
        assert_roundtrip(&event, expected);
    }
    // A compaction_end without an error key decodes with error: None.
    let decoded: ModelEvent = serde_json::from_value(json!({
        "type": "compaction_end",
        "trigger": {"type": "manual"},
        "outcome": "compacted"
    }))
    .unwrap();
    assert_eq!(
        decoded,
        ModelEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Compacted,
            error: None,
        }
    );
}

#[test]
fn to_delta_maps_only_delta_events() {
    assert_eq!(
        ModelEvent::TextDelta {
            index: 0,
            delta: "a".into(),
        }
        .to_delta(),
        Some(MessageDelta::TextDelta {
            index: 0,
            delta: "a".into(),
        })
    );
    assert_eq!(
        ModelEvent::ThinkingDelta {
            index: 1,
            delta: "b".into(),
        }
        .to_delta(),
        Some(MessageDelta::ThinkingDelta {
            index: 1,
            delta: "b".into(),
        })
    );
    assert_eq!(
        ModelEvent::SignatureDelta {
            index: 2,
            delta: "s".into(),
        }
        .to_delta(),
        Some(MessageDelta::SignatureDelta {
            index: 2,
            delta: "s".into(),
        })
    );
    assert_eq!(
        ModelEvent::ToolCallStart {
            index: 3,
            id: "c1".into(),
            name: "bash".into(),
        }
        .to_delta(),
        Some(MessageDelta::ToolCallStart {
            index: 3,
            id: "c1".into(),
            name: "bash".into(),
        })
    );
    assert_eq!(
        ModelEvent::ToolCallArgsDelta {
            index: 3,
            delta: "{}".into(),
        }
        .to_delta(),
        Some(MessageDelta::ToolCallArgsDelta {
            index: 3,
            delta: "{}".into(),
        })
    );
    assert_eq!(
        ModelEvent::BlockEnd { index: 3 }.to_delta(),
        Some(MessageDelta::BlockEnd { index: 3 })
    );

    let non_deltas = [
        ModelEvent::RetryStart {
            attempt: 1,
            delay_ms: 10,
            reason: LoomError::provider("x"),
        },
        ModelEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Exhausted,
        },
        ModelEvent::CompactionStart {
            trigger: CompactionTrigger::Manual,
        },
        ModelEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Compacted,
            error: None,
        },
        ModelEvent::ContextReplaced {
            messages: vec![Message::user("x")],
        },
        ModelEvent::Message(Message::assistant_text("x")),
        ModelEvent::Error(LoomError::provider("x")),
    ];
    for event in non_deltas {
        assert_eq!(event.to_delta(), None, "{event:?}");
    }
}

#[test]
fn agent_event_all_variants_serialize_and_roundtrip() {
    let error = LoomError::new(ErrorKind::RateLimit, "slow").with_phase(ErrorPhase::Transport);
    let result = ToolResult::error_kind(ErrorKind::ToolTimeout, "timed out");
    let message = Message::assistant_text("hi");
    let events = vec![
        (AgentEvent::AgentStart, json!({"type": "agent_start"})),
        (
            AgentEvent::TurnStart { turn: 1 },
            json!({"type": "turn_start", "turn": 1}),
        ),
        (
            AgentEvent::MessageStart {
                message: message.clone(),
            },
            json!({
                "type": "message_start",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "hi"}]
                }
            }),
        ),
        (
            AgentEvent::MessageUpdate {
                delta: MessageDelta::TextDelta {
                    index: 0,
                    delta: "h".into(),
                },
            },
            json!({
                "type": "message_update",
                "delta": {"type": "text_delta", "index": 0, "delta": "h"}
            }),
        ),
        (
            AgentEvent::MessageEnd {
                message: message.clone(),
            },
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "hi"}]
                }
            }),
        ),
        (
            AgentEvent::ToolExecutionStart {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                arguments: json!({"command": "ls"}),
            },
            json!({
                "type": "tool_execution_start",
                "tool_call_id": "c1",
                "tool_name": "bash",
                "arguments": {"command": "ls"}
            }),
        ),
        (
            AgentEvent::ToolExecutionUpdate {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                update: json!({"line": "out"}),
            },
            json!({
                "type": "tool_execution_update",
                "tool_call_id": "c1",
                "tool_name": "bash",
                "update": {"line": "out"}
            }),
        ),
        (
            AgentEvent::ToolExecutionEnd {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                result: result.clone(),
                is_error: true,
            },
            json!({
                "type": "tool_execution_end",
                "tool_call_id": "c1",
                "tool_name": "bash",
                "result": {
                    "content": [{"type": "text", "text": "timed out"}],
                    "is_error": true,
                    "error": {
                        "kind": "tool_timeout",
                        "message": "timed out",
                        "retryable": false
                    }
                },
                "is_error": true
            }),
        ),
        (
            AgentEvent::RetryStart {
                attempt: 1,
                delay_ms: 100,
                reason: error.clone(),
            },
            json!({
                "type": "retry_start",
                "attempt": 1,
                "delay_ms": 100,
                "reason": {
                    "kind": "rate_limit",
                    "message": "slow",
                    "retryable": true,
                    "phase": "transport"
                }
            }),
        ),
        (
            AgentEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Exhausted,
            },
            json!({"type": "retry_end", "attempt": 1, "outcome": "exhausted"}),
        ),
        (
            AgentEvent::CompactionStart {
                trigger: CompactionTrigger::Manual,
            },
            json!({"type": "compaction_start", "trigger": {"type": "manual"}}),
        ),
        (
            AgentEvent::CompactionEnd {
                trigger: CompactionTrigger::Threshold {
                    estimated_tokens: 7,
                },
                outcome: CompactionOutcome::Compacted,
                error: None,
            },
            json!({
                "type": "compaction_end",
                "trigger": {"type": "threshold", "estimated_tokens": 7},
                "outcome": "compacted"
            }),
        ),
        (
            AgentEvent::CompactionEnd {
                trigger: CompactionTrigger::Overflow { attempt: 1 },
                outcome: CompactionOutcome::Failed,
                error: Some(error.clone()),
            },
            json!({
                "type": "compaction_end",
                "trigger": {"type": "overflow", "attempt": 1},
                "outcome": "failed",
                "error": {
                    "kind": "rate_limit",
                    "message": "slow",
                    "retryable": true,
                    "phase": "transport"
                }
            }),
        ),
        (
            AgentEvent::TurnEnd { turn: 1 },
            json!({"type": "turn_end", "turn": 1}),
        ),
        (
            AgentEvent::AgentEnd {
                reason: AgentEndReason::MaxTurns,
            },
            json!({"type": "agent_end", "reason": "max_turns"}),
        ),
        (
            AgentEvent::Error {
                error: error.clone(),
            },
            json!({
                "type": "error",
                "error": {
                    "kind": "rate_limit",
                    "message": "slow",
                    "retryable": true,
                    "phase": "transport"
                }
            }),
        ),
        (
            AgentEvent::Custom(json!({"source": "app", "count": 2})),
            json!({"type": "custom", "value": {"source": "app", "count": 2}}),
        ),
        (
            AgentEvent::Custom(json!("plain")),
            json!({"type": "custom", "value": "plain"}),
        ),
    ];
    for (event, expected) in events {
        assert_roundtrip(&event, expected);
    }
    // AgentEndReason variants all snake_case.
    for (reason, expected) in [
        (AgentEndReason::Completed, "completed"),
        (AgentEndReason::Cancelled, "cancelled"),
        (AgentEndReason::Error, "error"),
        (AgentEndReason::MaxTurns, "max_turns"),
    ] {
        assert_eq!(serde_json::to_value(reason).unwrap(), json!(expected));
    }
    // ContentBlock serialization still works in tool results embedded in events.
    let block = ContentBlock::tool_result(
        "c1",
        Some("bash".to_string()),
        vec![ContentBlock::text("ok")],
        false,
    );
    assert!(serde_json::to_value(&block).unwrap().get("type").is_some());
}

#[test]
fn custom_event_payload_is_wrapped_and_roundtrips_arbitrary_json() {
    let payloads = [
        json!({"value": 1}),
        json!({"type": "kind", "x": 1}),
        json!({"source": "app", "count": 2}),
        json!({}),
        json!([1, "two", {"three": 3}]),
        json!("plain"),
        json!(42),
        json!(true),
        serde_json::Value::Null,
    ];
    for payload in payloads {
        let event = AgentEvent::Custom(payload.clone());
        let encoded = serde_json::to_value(&event).unwrap();
        assert_eq!(encoded["type"], json!("custom"));
        assert_eq!(
            encoded.get("value"),
            Some(&payload),
            "payload must be wrapped under value: {encoded}"
        );
        let decoded: AgentEvent = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, event, "roundtrip failed for payload {payload}");
    }
}
