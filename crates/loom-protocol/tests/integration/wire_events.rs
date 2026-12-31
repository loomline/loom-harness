use loom_core::{
    AgentEndReason, ArtifactRef, CompactionOutcome, CompactionTrigger, ContentBlock, ErrorKind,
    InteractionResolution, LoomError, MediaKind, MediaSource, Message, PendingInteraction,
    RetryOutcome, Role, StopReason, ToolResult, Usage,
};
use loom_protocol::*;
use serde_json::json;

fn artifact_ref() -> ArtifactRef {
    ArtifactRef {
        id: "blob-1".into(),
        location: ".loom/blobs/blob-1".into(),
        bytes: 42,
        sha256: Some("deadbeef".into()),
    }
}

fn assistant_message_with_media() -> Message {
    let mut message = Message::new(
        Role::Assistant,
        vec![
            ContentBlock::thinking("hmm"),
            ContentBlock::text("see image"),
            ContentBlock::media(
                MediaKind::Image,
                "image/png",
                MediaSource::Artifact(artifact_ref()),
            ),
        ],
    );
    message.usage = Some(Usage {
        input_tokens: 10,
        output_tokens: 20,
        cache_read_input_tokens: Some(1),
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    message.stop_reason = Some(StopReason::EndTurn);
    message
}

fn event_params(event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "s1".into(),
        log_epoch: 1,
        seq: 7,
        event_id: "e7".into(),
        timestamp: 1_700_000_000_000,
        execution: None,
        frame: None,
        event,
    }
}

#[test]
fn every_session_event_variant_roundtrips_with_wire_type_name() {
    let err = LoomError::new(ErrorKind::RateLimit, "slow down")
        .with_retryable(true)
        .with_provider_code("rate_limit_error")
        .with_phase(loom_core::ErrorPhase::Stream)
        .with_details(json!({"provider": "anthropic"}));

    let cases: Vec<(SessionEvent, &str)> = vec![
        (SessionEvent::AgentStart, "agent_start"),
        (
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
            "agent_end",
        ),
        (
            SessionEvent::StateChanged {
                info: {
                    let mut info = SessionInfo::default();
                    info.model = Some("claude".into());
                    info
                },
            },
            "state_changed",
        ),
        (
            SessionEvent::TurnStart {
                turn_id: "t1".into(),
                index: 0,
            },
            "turn_start",
        ),
        (
            SessionEvent::TurnEnd {
                turn_id: "t1".into(),
                index: 0,
                usage: Some(Usage::default()),
                stop_reason: Some(StopReason::ToolUse),
                reason: Some(AgentEndReason::Cancelled),
                context: Some(ContextUsage {
                    prompt_tokens: 50,
                    context_window: 200_000,
                    ..Default::default()
                }),
            },
            "turn_end",
        ),
        (
            SessionEvent::MessageStart {
                message_id: "m1".into(),
                role: Role::Assistant,
                turn_id: "t1".into(),
            },
            "message_start",
        ),
        (
            SessionEvent::MessageDelta {
                message_id: "m1".into(),
                delta: MessageDelta::TextDelta {
                    index: 0,
                    delta: "hi".into(),
                },
            },
            "message_delta",
        ),
        (
            SessionEvent::MessageEnd {
                message_id: "m1".into(),
                message: assistant_message_with_media(),
                context: Some(ContextUsage {
                    prompt_tokens: 50,
                    context_window: 200_000,
                    ..Default::default()
                }),
            },
            "message_end",
        ),
        (
            SessionEvent::ToolStart {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                arguments: json!({"command": "ls"}),
            },
            "tool_start",
        ),
        (
            SessionEvent::ToolUpdate {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                update: ToolUpdate::StdoutDelta {
                    delta: "out".into(),
                },
            },
            "tool_update",
        ),
        (
            SessionEvent::ToolEnd {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                result: ToolResult::text("ok"),
                is_error: false,
                error: None,
                duration_ms: Some(12),
                truncated: Some(TruncatedOutput {
                    total_bytes: 4096,
                    artifact_ref: artifact_ref(),
                }),
            },
            "tool_end",
        ),
        (
            SessionEvent::InteractionPending {
                interaction: PendingInteraction::user_input("i1", "which?"),
            },
            "interaction_pending",
        ),
        (
            SessionEvent::InteractionResolved {
                interaction_id: "i1".into(),
                resolution: InteractionResolution::answered("this"),
            },
            "interaction_resolved",
        ),
        (
            SessionEvent::RetryStart {
                attempt: 1,
                delay_ms: 500,
                reason: err.clone(),
                status_code: Some(429),
                provider_code: Some("rate_limit_error".into()),
            },
            "retry_start",
        ),
        (
            SessionEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Succeeded,
            },
            "retry_end",
        ),
        (
            SessionEvent::CompactionStart {
                trigger: CompactionTrigger::Manual,
            },
            "compaction_start",
        ),
        (
            SessionEvent::CompactionEnd {
                trigger: CompactionTrigger::Threshold {
                    estimated_tokens: 1234,
                },
                outcome: CompactionOutcome::Failed,
                error: Some(err.clone()),
                context: None,
                tokens_before: Some(1234),
                summary: None,
            },
            "compaction_end",
        ),
        (
            SessionEvent::Error {
                error: err.clone(),
                turn_id: Some("t1".into()),
            },
            "error",
        ),
        (
            SessionEvent::ContextEpochSwitched {
                epoch_id: 2,
                reason: "microcompact".into(),
                tokens_before_est: 120_000,
                tokens_after_est: 62_000,
                saved_tokens_est: 58_000,
                compacted_batches: 3,
                omitted_media_delta: 2,
                invalidated_prefix_tokens_est: 90_000,
            },
            "context_epoch_switched",
        ),
        (
            SessionEvent::CacheMissDiagnostic {
                context_epoch: 2,
                missed_tokens: 40_640,
                prev_prompt_tokens: 114_539,
                curr_prompt_tokens: 113_088,
                cache_read_tokens: 72_448,
                epoch_switch_reason: Some("microcompact".into()),
                idle_gap_secs: Some(1_076),
                model_changed: false,
            },
            "cache_miss_diagnostic",
        ),
    ];

    for (event, type_name) in cases {
        let params = event_params(event);
        let line = to_line(&params);
        let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(value["event"]["type"], type_name);
        assert_eq!(value["session_id"], "s1");
        assert_eq!(value["seq"], 7);
        assert_eq!(value["event_id"], "e7");
        assert_eq!(value["timestamp"], 1_700_000_000_000u64);
        let decoded: SessionEventParams = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(decoded, params, "roundtrip failed for {type_name}");
    }
}

#[test]
fn optional_event_fields_are_omitted_when_none() {
    let params = event_params(SessionEvent::ToolEnd {
        tool_call_id: "c1".into(),
        tool_name: "bash".into(),
        result: ToolResult::error_kind(ErrorKind::ToolTimeout, "timed out"),
        is_error: true,
        error: None,
        duration_ms: None,
        truncated: None,
    });
    let value = serde_json::to_value(&params).unwrap();
    assert!(value["event"].get("error").is_none());
    assert!(value["event"].get("duration_ms").is_none());
    assert!(value["event"].get("truncated").is_none());
    // The nested ToolResult still carries its own structured error.
    assert_eq!(value["event"]["result"]["error"]["kind"], "tool_timeout");
    let decoded: SessionEventParams = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, params);

    let end = serde_json::to_value(event_params(SessionEvent::TurnEnd {
        turn_id: "t1".into(),
        index: 0,
        usage: None,
        stop_reason: None,
        reason: None,
        context: None,
    }))
    .unwrap();
    assert!(end["event"].get("usage").is_none());
    assert!(end["event"].get("stop_reason").is_none());
    assert!(end["event"].get("reason").is_none());
    assert!(end["event"].get("context").is_none());

    // TurnEnd deserializes without `reason` (older servers) and keeps it when set.
    let legacy_end: SessionEvent = serde_json::from_value(json!({
        "type": "turn_end",
        "turn_id": "t1",
        "index": 0
    }))
    .unwrap();
    assert_eq!(
        legacy_end,
        SessionEvent::TurnEnd {
            turn_id: "t1".into(),
            index: 0,
            usage: None,
            stop_reason: None,
            reason: None,
            context: None,
        }
    );
    let cancelled_end = serde_json::to_value(event_params(SessionEvent::TurnEnd {
        turn_id: "t1".into(),
        index: 0,
        usage: None,
        stop_reason: None,
        reason: Some(AgentEndReason::Cancelled),
        context: None,
    }))
    .unwrap();
    assert_eq!(cancelled_end["event"]["reason"], "cancelled");

    let legacy_ctx: ContextUsage = serde_json::from_value(json!({
        "prompt_tokens": 1000,
        "context_window": 200000
    }))
    .unwrap();
    assert_eq!(legacy_ctx.session_cache_read_tokens, None);
    assert_eq!(legacy_ctx.session_prompt_tokens, None);
    assert_eq!(legacy_ctx.prev_prompt_tokens, None);
    assert_eq!(legacy_ctx.missed_cache_tokens, None);
    assert_eq!(legacy_ctx.session_missed_cache_tokens, None);

    let enriched_ctx = ContextUsage {
        prompt_tokens: 113_088,
        context_window: 200_000,
        cache_read_input_tokens: Some(72_448),
        cache_creation_input_tokens: Some(0),
        session_cache_read_tokens: Some(2_712_629),
        session_prompt_tokens: Some(3_064_728),
        prev_prompt_tokens: Some(114_539),
        missed_cache_tokens: Some(40_640),
        session_missed_cache_tokens: Some(147_623),
    };
    let enriched_json = serde_json::to_value(&enriched_ctx).unwrap();
    assert_eq!(
        serde_json::from_value::<ContextUsage>(enriched_json).unwrap(),
        enriched_ctx
    );

    let end_compaction = serde_json::to_value(event_params(SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Overflow { attempt: 1 },
        outcome: CompactionOutcome::Skipped,
        error: None,
        context: None,
        tokens_before: None,
        summary: None,
    }))
    .unwrap();
    assert!(end_compaction["event"].get("error").is_none());
    assert!(end_compaction["event"].get("tokens_before").is_none());
    assert!(end_compaction["event"].get("summary").is_none());
    assert_eq!(end_compaction["event"]["trigger"]["type"], "overflow");
    assert_eq!(end_compaction["event"]["trigger"]["attempt"], 1);

    let retry = serde_json::to_value(event_params(SessionEvent::RetryStart {
        attempt: 2,
        delay_ms: 1000,
        reason: LoomError::provider("upstream"),
        status_code: None,
        provider_code: None,
    }))
    .unwrap();
    assert!(retry["event"].get("status_code").is_none());
    assert!(retry["event"].get("provider_code").is_none());

    let err = serde_json::to_value(event_params(SessionEvent::Error {
        error: LoomError::cancel(),
        turn_id: None,
    }))
    .unwrap();
    assert!(err["event"].get("turn_id").is_none());
}

#[test]
fn message_start_serializes_unit_variant_minimal() {
    let value = serde_json::to_value(event_params(SessionEvent::AgentStart)).unwrap();
    assert_eq!(value["event"], json!({"type": "agent_start"}));
    let value = serde_json::to_value(event_params(SessionEvent::AgentEnd {
        reason: AgentEndReason::Cancelled,
    }))
    .unwrap();
    assert_eq!(value["event"]["reason"], "cancelled");
}

#[test]
fn message_delta_wire_names_and_core_conversion() {
    use loom_core::event::MessageDelta as Core;

    let cases = [
        (
            Core::TextDelta {
                index: 0,
                delta: "a".into(),
            },
            json!({"type": "text_delta", "index": 0, "delta": "a"}),
        ),
        (
            Core::ThinkingDelta {
                index: 1,
                delta: "b".into(),
            },
            json!({"type": "thinking_delta", "index": 1, "delta": "b"}),
        ),
        (
            Core::SignatureDelta {
                index: 2,
                delta: "sig".into(),
            },
            json!({"type": "thinking_signature_delta", "index": 2, "delta": "sig"}),
        ),
        (
            Core::ToolCallStart {
                index: 3,
                id: "c1".into(),
                name: "bash".into(),
            },
            json!({"type": "tool_call_start", "index": 3, "id": "c1", "name": "bash"}),
        ),
        (
            Core::ToolCallArgsDelta {
                index: 3,
                delta: "{}".into(),
            },
            json!({"type": "tool_call_args_delta", "index": 3, "delta": "{}"}),
        ),
        (
            Core::BlockEnd { index: 4 },
            json!({"type": "block_end", "index": 4}),
        ),
    ];
    for (core, expected) in cases {
        let wire: MessageDelta = core.into();
        assert_eq!(serde_json::to_value(&wire).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<MessageDelta>(expected).unwrap(),
            wire
        );
    }

    // Protocol-owned delta rejects the core `signature_delta` name.
    assert!(
        serde_json::from_value::<MessageDelta>(
            json!({"type": "signature_delta", "index": 0, "delta": "x"})
        )
        .is_err()
    );
}

#[test]
fn tool_update_wire_names() {
    let cases = [
        (
            ToolUpdate::StdoutDelta {
                delta: "line\n".into(),
            },
            json!({"kind": "stdout_delta", "delta": "line\n"}),
        ),
        (
            ToolUpdate::StderrDelta {
                delta: "err".into(),
            },
            json!({"kind": "stderr_delta", "delta": "err"}),
        ),
        (
            ToolUpdate::Progress {
                data: json!({"current": 1, "total": 3}),
            },
            json!({"kind": "progress", "data": {"current": 1, "total": 3}}),
        ),
    ];
    for (update, expected) in cases {
        assert_eq!(serde_json::to_value(&update).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<ToolUpdate>(expected).unwrap(),
            update
        );
    }
}

#[test]
fn session_event_notification_wraps_params() {
    let params = event_params(SessionEvent::AgentStart);
    let notification = Notification::new(methods::SESSION_EVENT)
        .with_params(serde_json::to_value(&params).unwrap());
    let line = to_line(&notification);
    let incoming = parse_incoming(line.trim_end());
    match incoming {
        Incoming::Notification(parsed) => {
            assert_eq!(parsed.method, "session/event");
            let params: SessionEventParams =
                serde_json::from_value(parsed.params.unwrap()).unwrap();
            assert_eq!(params, self::event_params(SessionEvent::AgentStart));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn media_message_end_roundtrip_preserves_media() {
    let params = event_params(SessionEvent::MessageEnd {
        message_id: "m2".into(),
        message: Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: "c1".into(),
                tool_name: Some("read".into()),
                content: vec![
                    ContentBlock::text("file"),
                    ContentBlock::Media {
                        kind: MediaKind::Image,
                        media_type: "image/png".into(),
                        source: MediaSource::Base64 {
                            data: "iVBORw0KGgo=".into(),
                        },
                        name: Some("cat.png".into()),
                    },
                ],
                is_error: false,
                synthetic: false,
                failure: None,
            }],
        ),
        context: None,
    });
    let line = to_line(&params);
    assert_eq!(line.matches('\n').count(), 1);
    let decoded: SessionEventParams = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(decoded, params);
}
