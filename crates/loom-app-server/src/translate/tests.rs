use super::*;

use loom_core::{AgentEvent, MediaKind, MediaSource, Message, Role, ToolResult};
use loom_protocol::{MessageDelta as ProtocolDelta, ToolUpdate};

fn translator() -> Translator {
    Translator::new("turn-1".into(), Arc::new(AtomicUsize::new(0)))
}

#[test]
fn truncation_note_parses_artifact_reference() {
    let result = ToolResult::text(
        "head\n\n[output truncated: showing 10 of 99 chars; full output stored as artifact abc123 at /tmp/blobs/abc123 (42 bytes)]",
    );
    let truncated = find_truncation(&result).expect("parsed");
    assert_eq!(truncated.total_bytes, 42);
    assert_eq!(truncated.artifact_ref.id, "abc123");
    assert_eq!(truncated.artifact_ref.location, "/tmp/blobs/abc123");
    assert_eq!(truncated.artifact_ref.bytes, 42);

    let plain = ToolResult::text("no truncation here");
    assert!(find_truncation(&plain).is_none());
}

#[test]
fn oversized_tool_result_is_previewed_head_and_tail() {
    let huge = "a".repeat(TOOL_PREVIEW_BYTES * 3);
    let result = ToolResult::text(huge.clone());
    let preview = preview_result(&result);
    let ContentBlock::Text { text } = &preview.content[0] else {
        panic!("expected text block");
    };
    assert!(text.len() < huge.len());
    assert!(text.starts_with(&"a".repeat(TOOL_PREVIEW_BYTES)));
    assert!(text.ends_with(&"a".repeat(TOOL_PREVIEW_BYTES)));
    assert!(text.contains("output preview truncated"));

    let small = ToolResult::text("small");
    assert_eq!(preview_result(&small), small);
}

#[test]
fn oversized_multibyte_tool_result_preview_is_byte_bounded() {
    // Four-byte code points: character-counting truncation would keep
    // 128 KiB per side and blow past the 32 KiB byte budget.
    let huge = "\u{1F600}".repeat(TOOL_PREVIEW_BYTES);
    assert!(huge.len() > TOOL_PREVIEW_BYTES * 2);
    let result = ToolResult::text(huge);
    let preview = preview_result(&result);
    let ContentBlock::Text { text } = &preview.content[0] else {
        panic!("expected text block");
    };
    assert!(
        text.len() <= TOOL_PREVIEW_BYTES * 2 + 256,
        "preview byte length {} exceeds head+tail budget",
        text.len()
    );
    assert!(text.starts_with('\u{1F600}'));
    assert!(text.ends_with('\u{1F600}'));
    assert!(text.contains("output preview truncated"));
    assert!(std::str::from_utf8(text.as_bytes()).is_ok());
}

fn serialize_wire_len(event: &SessionEvent) -> usize {
    let params = loom_protocol::SessionEventParams {
        session_id: "session-1".into(),
        log_epoch: 1,
        seq: 1,
        event_id: "event-1".into(),
        timestamp: 1,
        execution: None,
        frame: None,
        event: event.clone(),
    };
    serde_json::to_vec(&params).expect("serialize event").len()
}

#[test]
fn oversized_tool_result_message_end_is_wire_bounded() {
    let huge = "a".repeat(5 * 1024 * 1024);
    let mut translator = translator();
    translator.translate(&AgentEvent::TurnStart { turn: 0 });
    let events = translator.translate(&AgentEvent::MessageEnd {
        message: Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("read".to_string()),
            vec![ContentBlock::text(huge)],
            false,
        )]),
    });
    let [SessionEvent::MessageEnd { message, .. }] = events.as_slice() else {
        panic!("expected message_end, got {events:?}");
    };
    let ContentBlock::ToolResult { content, .. } = &message.content[0] else {
        panic!("expected tool result block");
    };
    let ContentBlock::Text { text } = &content[0] else {
        panic!("expected text preview");
    };
    assert!(text.len() <= TOOL_PREVIEW_BYTES * 2 + 256);
    assert!(text.contains("output preview truncated"));
    assert!(
        serialize_wire_len(&events[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
        "serialized message_end exceeds frame limit"
    );

    let media_len = 5 * 1024 * 1024;
    let media = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Base64 {
            data: "A".repeat(media_len),
        },
        name: Some("large.png".to_string()),
    };
    let tool_end = translator.translate(&AgentEvent::ToolExecutionEnd {
        tool_call_id: "c2".to_string(),
        tool_name: "read".to_string(),
        result: ToolResult {
            content: vec![media.clone()],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        },
        is_error: false,
    });
    assert!(
        serialize_wire_len(&tool_end[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
        "serialized tool_end exceeds frame limit"
    );
    let SessionEvent::ToolEnd { result, .. } = &tool_end[0] else {
        panic!("expected tool_end");
    };
    assert!(matches!(
        &result.content[0],
        ContentBlock::Text { text }
            if text.contains("image/png") && text.contains(&media_len.to_string())
    ));

    let tool_message_end = translator.translate(&AgentEvent::MessageEnd {
        message: Message::tool_results(vec![ContentBlock::tool_result(
            "c2",
            Some("read".to_string()),
            vec![media],
            false,
        )]),
    });
    assert!(
        serialize_wire_len(&tool_message_end[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
        "serialized tool message_end exceeds frame limit"
    );
    let SessionEvent::MessageEnd { message, .. } = &tool_message_end[0] else {
        panic!("expected message_end");
    };
    let ContentBlock::ToolResult { content, .. } = &message.content[0] else {
        panic!("expected tool result block");
    };
    assert!(matches!(
        &content[0],
        ContentBlock::Text { text }
            if text.contains("image/png") && text.contains(&media_len.to_string())
    ));

    // Small media stays untouched on the wire.
    let small = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Base64 {
            data: "AAAA".to_string(),
        },
        name: Some("small.png".to_string()),
    };
    let small_result = preview_result(&ToolResult {
        content: vec![small.clone()],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    });
    assert_eq!(small_result.content, vec![small]);
}

#[test]
fn unknown_tool_update_falls_back_to_progress() {
    let update = serde_json::json!({"kind": "custom", "x": 1});
    assert_eq!(
        parse_tool_update(&update),
        ToolUpdate::Progress {
            data: update.clone()
        }
    );
    let stdout = serde_json::json!({"kind": "stdout_delta", "delta": "hi"});
    assert_eq!(
        parse_tool_update(&stdout),
        ToolUpdate::StdoutDelta { delta: "hi".into() }
    );
}

#[test]
fn message_deltas_share_assistant_message_id() {
    let mut translator = translator();
    assert!(translator.translate(&AgentEvent::AgentStart).len() == 1);
    assert_eq!(
        translator.translate(&AgentEvent::TurnStart { turn: 0 }),
        vec![SessionEvent::TurnStart {
            turn_id: "turn-1".into(),
            index: 0
        }]
    );
    let start = translator.translate(&AgentEvent::MessageStart {
        message: Message::new(Role::Assistant, vec![]),
    });
    let message_id = match &start[0] {
        SessionEvent::MessageStart { message_id, .. } => message_id.clone(),
        other => panic!("unexpected: {other:?}"),
    };
    let delta = translator.translate(&AgentEvent::MessageUpdate {
        delta: loom_core::MessageDelta::TextDelta {
            index: 0,
            delta: "hi".into(),
        },
    });
    assert_eq!(
        delta,
        vec![SessionEvent::MessageDelta {
            message_id: message_id.clone(),
            delta: ProtocolDelta::TextDelta {
                index: 0,
                delta: "hi".into()
            }
        }]
    );
    let end = translator.translate(&AgentEvent::MessageEnd {
        message: Message::assistant_text("hi"),
    });
    assert!(
        matches!(&end[0], SessionEvent::MessageEnd { message_id: id, .. } if *id == message_id)
    );
    // A second message gets a fresh id.
    let second = translator.translate(&AgentEvent::MessageStart {
        message: Message::new(Role::Assistant, vec![]),
    });
    assert!(
        matches!(&second[0], SessionEvent::MessageStart { message_id: id, .. } if *id != message_id)
    );
}

#[test]
fn turn_end_before_abnormal_agent_end_carries_terminal_reason() {
    for reason in [
        AgentEndReason::Cancelled,
        AgentEndReason::Error,
        AgentEndReason::Completed,
        AgentEndReason::MaxTurns,
    ] {
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 0 })
                .is_empty(),
            "turn_end waits for the following event to determine terminal reason"
        );
        let events = translator.translate(&AgentEvent::AgentEnd {
            reason: reason.clone(),
        });
        assert_eq!(events.len(), 2, "turn_end + agent_end for {reason:?}");
        let expected = match reason {
            AgentEndReason::Cancelled | AgentEndReason::Error => Some(reason.clone()),
            AgentEndReason::Completed | AgentEndReason::MaxTurns | AgentEndReason::Suspended => {
                None
            }
        };
        assert!(
            matches!(
                &events[0],
                SessionEvent::TurnEnd {
                    reason: actual,
                    ..
                } if *actual == expected
            ),
            "unexpected reason for {reason:?}: {:?}",
            events[0]
        );
        assert_eq!(events[1], SessionEvent::AgentEnd { reason });
    }
}

#[test]
fn intermediate_turn_end_flushes_on_next_turn_start() {
    let mut translator = translator();
    translator.translate(&AgentEvent::TurnStart { turn: 0 });
    assert!(
        translator
            .translate(&AgentEvent::TurnEnd { turn: 0 })
            .is_empty()
    );
    let events = translator.translate(&AgentEvent::TurnStart { turn: 1 });
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        SessionEvent::TurnEnd {
            index: 0,
            reason: None,
            ..
        }
    ));
    assert_eq!(
        events[1],
        SessionEvent::TurnStart {
            turn_id: "turn-1".into(),
            index: 1
        }
    );
    assert!(
        translator
            .translate(&AgentEvent::TurnEnd { turn: 1 })
            .is_empty()
    );
    let events = translator.translate(&AgentEvent::AgentEnd {
        reason: AgentEndReason::Error,
    });
    assert!(matches!(
        &events[0],
        SessionEvent::TurnEnd {
            index: 1,
            reason: Some(AgentEndReason::Error),
            ..
        }
    ));
}

#[test]
fn agent_end_closes_open_turn_with_reason() {
    let mut translator = translator();
    translator.translate(&AgentEvent::TurnStart { turn: 2 });
    let events = translator.translate(&AgentEvent::AgentEnd {
        reason: AgentEndReason::Cancelled,
    });
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        SessionEvent::TurnEnd {
            index: 2,
            reason: Some(AgentEndReason::Cancelled),
            ..
        }
    ));
    assert_eq!(
        events[1],
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    );
    // A turn that was already closed is not closed twice.
    let events = translator.translate(&AgentEvent::AgentEnd {
        reason: AgentEndReason::Completed,
    });
    assert_eq!(events.len(), 1);
}

#[test]
fn agent_end_closes_open_turn_without_reason_on_normal_completion() {
    for reason in [AgentEndReason::Completed, AgentEndReason::MaxTurns] {
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let events = translator.translate(&AgentEvent::AgentEnd {
            reason: reason.clone(),
        });
        assert_eq!(events.len(), 2, "turn_end + agent_end for {reason:?}");
        assert!(
            matches!(&events[0], SessionEvent::TurnEnd { reason: None, .. }),
            "normal agent end must not synthesize a terminal turn reason: {:?}",
            events[0]
        );
    }
    // Error is also a terminal reason attributed to the synthesized turn end.
    let mut translator = translator();
    translator.translate(&AgentEvent::TurnStart { turn: 0 });
    let events = translator.translate(&AgentEvent::AgentEnd {
        reason: AgentEndReason::Error,
    });
    assert!(matches!(
        &events[0],
        SessionEvent::TurnEnd {
            reason: Some(AgentEndReason::Error),
            ..
        }
    ));
}

#[test]
fn fail_closes_open_turn_and_emits_agent_end_error() {
    let mut translator = translator();
    translator.translate(&AgentEvent::TurnStart { turn: 0 });
    let events = translator.fail(LoomError::session("boom"));
    assert_eq!(events.len(), 3);
    assert!(matches!(&events[0], SessionEvent::Error { turn_id: Some(id), .. } if id == "turn-1"));
    assert!(matches!(
        &events[1],
        SessionEvent::TurnEnd {
            reason: Some(AgentEndReason::Error),
            ..
        }
    ));
    assert_eq!(
        events[2],
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    );
}

#[test]
fn fail_after_agent_end_suppresses_duplicate_agent_end() {
    let mut translator = translator();
    translator.translate(&AgentEvent::TurnStart { turn: 0 });
    let terminal = translator.translate(&AgentEvent::AgentEnd {
        reason: AgentEndReason::Completed,
    });
    assert!(
        terminal
            .iter()
            .any(|event| matches!(event, SessionEvent::AgentEnd { .. }))
    );
    let events = translator.fail(LoomError::session("late store append failure"));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::Error { .. })),
        "fail must still report the error: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::AgentEnd { .. })),
        "fail must not emit a second agent_end after a terminal one: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::TurnEnd { .. })),
        "the turn was already closed by agent_end: {events:?}"
    );
}

mod context_usage_tests {
    use super::*;
    use loom_core::{Message, StopReason, Usage};

    fn translator_with_window() -> Translator {
        Translator::new("turn-1".into(), Arc::new(AtomicUsize::new(0)))
            .with_context_window(Some(1000))
    }

    fn usage() -> Usage {
        Usage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_input_tokens: Some(10),
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
        }
    }

    #[test]
    fn message_and_turn_end_carry_context_from_usage_and_window() {
        let mut translator = translator_with_window();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let mut assistant = Message::assistant_text("hi");
        assistant.usage = Some(usage());
        assistant.stop_reason = Some(StopReason::EndTurn);
        let events = translator.translate(&AgentEvent::MessageEnd { message: assistant });
        let context = match &events[0] {
            SessionEvent::MessageEnd { context, .. } => context.clone(),
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            context,
            Some(ContextUsage {
                prompt_tokens: 110,
                context_window: 1000,
                cache_read_input_tokens: Some(10),
                cache_creation_input_tokens: None,
                session_cache_read_tokens: Some(10),
                session_prompt_tokens: Some(110),
                prev_prompt_tokens: None,
                missed_cache_tokens: None,
                session_missed_cache_tokens: Some(0),
            })
        );
        translator.translate(&AgentEvent::TurnEnd { turn: 0 });
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        let context = match &terminal[0] {
            SessionEvent::TurnEnd { context, .. } => context.clone(),
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            context,
            Some(ContextUsage {
                prompt_tokens: 110,
                context_window: 1000,
                cache_read_input_tokens: Some(10),
                cache_creation_input_tokens: None,
                session_cache_read_tokens: Some(10),
                session_prompt_tokens: Some(110),
                prev_prompt_tokens: None,
                missed_cache_tokens: None,
                session_missed_cache_tokens: Some(0),
            })
        );
    }

    #[test]
    fn unknown_window_leaves_context_absent() {
        let mut translator = Translator::new("turn-1".into(), Arc::new(AtomicUsize::new(0)));
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let mut assistant = Message::assistant_text("hi");
        assistant.usage = Some(usage());
        let events = translator.translate(&AgentEvent::MessageEnd { message: assistant });
        assert!(matches!(
            &events[0],
            SessionEvent::MessageEnd { context: None, .. }
        ));
        translator.translate(&AgentEvent::TurnEnd { turn: 0 });
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled,
        });
        assert!(matches!(
            &terminal[0],
            SessionEvent::TurnEnd { context: None, .. }
        ));
    }
}

mod user_message_tests {
    use super::*;
    use loom_core::{Message, Role, StopReason, Usage};

    fn sample_usage() -> Usage {
        Usage {
            input_tokens: 12,
            output_tokens: 3,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
        }
    }

    #[test]
    fn user_messages_are_filtered_and_tool_messages_keep_turn_usage() {
        let mut translator = Translator::new("t1".into(), Arc::new(AtomicUsize::new(0)));
        let started = translator.translate(&AgentEvent::TurnStart { turn: 1 });
        assert!(matches!(
            started.as_slice(),
            [SessionEvent::TurnStart { .. }]
        ));

        let user = Message::user("hello");
        translator.translate(&AgentEvent::MessageStart {
            message: user.clone(),
        });
        let user_end = translator.translate(&AgentEvent::MessageEnd { message: user });
        assert!(
            user_end.is_empty(),
            "backend user echoes must not duplicate synthesized messages: {user_end:?}"
        );

        let mut assistant = Message::assistant_text("hi");
        assistant.usage = Some(sample_usage());
        assistant.stop_reason = Some(StopReason::ToolUse);
        translator.translate(&AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        });
        let assistant_end = translator.translate(&AgentEvent::MessageEnd {
            message: assistant.clone(),
        });
        assert!(assistant_end.iter().any(|event| matches!(
            event,
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant
        )));

        let tool_end = translator.translate(&AgentEvent::MessageEnd {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".to_string()),
                vec![ContentBlock::text("ok")],
                false,
            )]),
        });
        assert!(matches!(
            tool_end.as_slice(),
            [SessionEvent::MessageEnd { .. }]
        ));

        translator.translate(&AgentEvent::TurnEnd { turn: 1 });
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        let (usage, stop_reason) = terminal
            .iter()
            .find_map(|event| match event {
                SessionEvent::TurnEnd {
                    usage, stop_reason, ..
                } => Some((*usage, stop_reason.clone())),
                _ => None,
            })
            .expect("turn_end event");
        assert_eq!(usage, Some(sample_usage()));
        assert_eq!(stop_reason, Some(StopReason::ToolUse));
    }

    #[test]
    fn child_translator_forwards_user_prompts_and_steers() {
        let mut translator = Translator::for_child("child-1".into(), Arc::new(AtomicUsize::new(0)));
        translator.translate(&AgentEvent::AgentStart);
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let user = Message::user("initial prompt");
        let started = translator.translate(&AgentEvent::MessageStart {
            message: user.clone(),
        });
        let end = translator.translate(&AgentEvent::MessageEnd { message: user });
        let start_id = match started.as_slice() {
            [
                SessionEvent::MessageStart {
                    message_id,
                    role: Role::User,
                    turn_id,
                },
            ] => {
                assert_eq!(turn_id, "child-1");
                message_id.clone()
            }
            other => panic!("expected user message_start, got {other:?}"),
        };
        let (end_id, text) = match end.as_slice() {
            [
                SessionEvent::MessageEnd {
                    message_id,
                    message,
                    ..
                },
            ] => {
                assert_eq!(message.role, Role::User);
                let text = message
                    .content
                    .iter()
                    .find_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .expect("text block");
                (message_id.clone(), text)
            }
            other => panic!("expected user message_end, got {other:?}"),
        };
        assert_eq!(start_id, end_id);
        assert_eq!(text, "initial prompt");

        let steer = Message::user("steered prompt");
        let started = translator.translate(&AgentEvent::MessageStart {
            message: steer.clone(),
        });
        let end = translator.translate(&AgentEvent::MessageEnd { message: steer });
        let steer_start_id = match started.as_slice() {
            [
                SessionEvent::MessageStart {
                    message_id,
                    role: Role::User,
                    ..
                },
            ] => message_id.clone(),
            other => panic!("expected steered user message_start, got {other:?}"),
        };
        match end.as_slice() {
            [SessionEvent::MessageEnd { message_id, .. }] => {
                assert_eq!(message_id, &steer_start_id);
            }
            other => panic!("expected steered user message_end, got {other:?}"),
        }
    }
}

mod turn_reset_tests {
    use super::*;
    use loom_core::Message;

    #[test]
    fn turn_start_resets_usage_and_stop_reason_for_the_next_turn() {
        let mut translator = Translator::new("t1".into(), Arc::new(AtomicUsize::new(0)));
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        translator.translate(&AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        });
        let mut assistant = Message::assistant_text("hi");
        assistant.usage = Some(Usage {
            input_tokens: 12,
            output_tokens: 3,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
        });
        assistant.stop_reason = Some(StopReason::ToolUse);
        translator.translate(&AgentEvent::MessageEnd { message: assistant });
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 0 })
                .is_empty()
        );

        let events = translator.translate(&AgentEvent::TurnStart { turn: 1 });
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            SessionEvent::TurnEnd {
                index: 0,
                usage: Some(Usage {
                    input_tokens: 12,
                    output_tokens: 3,
                    ..
                }),
                stop_reason: Some(StopReason::ToolUse),
                ..
            }
        ));

        // Turn 1 produces no assistant message; its turn_end must not inherit
        // turn 0's usage or stop reason.
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 1 })
                .is_empty()
        );
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        assert_eq!(terminal.len(), 2);
        assert!(matches!(
            &terminal[0],
            SessionEvent::TurnEnd {
                index: 1,
                usage: None,
                stop_reason: None,
                ..
            }
        ));
    }
}

mod custom_and_structured_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_agent_events_map_to_generic_protocol_events() {
        let mut translator = translator();
        let payload = json!({"kind": "host_progress", "step": 2});
        let events = translator.translate(&AgentEvent::Custom(payload.clone()));
        assert_eq!(events, vec![SessionEvent::Custom { data: payload }]);
    }

    #[test]
    fn tool_preview_preserves_structured_output() {
        let mut result = ToolResult::text("x".repeat(TOOL_PREVIEW_BYTES * 3));
        result.structured_output = Some(json!({"rows": [1, 2, 3]}));
        let preview = preview_result(&result);
        assert_eq!(preview.structured_output, result.structured_output);

        let mut translator = translator();
        let events = translator.translate(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "c1".to_string(),
            tool_name: "read".to_string(),
            result,
            is_error: false,
        });
        let SessionEvent::ToolEnd { result, .. } = &events[0] else {
            panic!("expected tool_end");
        };
        assert_eq!(result.structured_output, Some(json!({"rows": [1, 2, 3]})));
    }

    #[test]
    fn oversized_structured_output_is_dropped_from_wire_preview() {
        let huge_payload = "s".repeat(5 * 1024 * 1024);
        let mut result = ToolResult::text("summary");
        result.structured_output = Some(json!({ "data": huge_payload }));
        let mut translator = translator();
        let events = translator.translate(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "c-big-so".to_string(),
            tool_name: "query".to_string(),
            result,
            is_error: false,
        });
        let SessionEvent::ToolEnd { result, .. } = &events[0] else {
            panic!("expected tool_end");
        };
        assert!(
            result.structured_output.is_none(),
            "oversized structured_output must be omitted from wire preview"
        );
        assert!(
            serialize_wire_len(&events[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
            "serialized tool_end with huge structured_output exceeded frame limit: {}",
            serialize_wire_len(&events[0])
        );
        assert!(result.content.iter().any(|block| matches!(
            block,
            ContentBlock::Text { text } if text.contains("structured_output omitted")
        )));
    }

    #[test]
    fn many_large_tool_blocks_respect_aggregate_wire_budget() {
        let blocks: Vec<ContentBlock> = (0..100)
            .map(|i| ContentBlock::text(format!("block-{i}:{}", "z".repeat(60 * 1024))))
            .collect();
        let result = ToolResult {
            content: blocks.clone(),
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        };
        let mut translator = translator();
        let tool_end = translator.translate(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "c-many".to_string(),
            tool_name: "read".to_string(),
            result,
            is_error: false,
        });
        let tool_end_len = serialize_wire_len(&tool_end[0]);
        assert!(
            tool_end_len < loom_protocol::DEFAULT_MAX_FRAME_BYTES / 2,
            "tool_end with 100 large blocks exceeded safe budget: {tool_end_len}"
        );

        let message_end = translator.translate(&AgentEvent::MessageEnd {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                "c-many",
                Some("read".to_string()),
                blocks,
                false,
            )]),
        });
        let msg_end_len = serialize_wire_len(&message_end[0]);
        assert!(
            msg_end_len < loom_protocol::DEFAULT_MAX_FRAME_BYTES / 2,
            "message_end with 100 large blocks exceeded safe budget: {msg_end_len}"
        );
    }

    #[test]
    fn hook_injected_user_messages_are_emitted_without_duplicating_prompt_or_steer() {
        let prov = loom_core::MessageProvenance {
            source: "hook:guard".to_string(),
            trust: loom_core::ContextTrust::Trusted,
            kind: "reminder".to_string(),
        };
        let mut translator = Translator::new("t1".into(), Arc::new(AtomicUsize::new(0)));
        translator.translate(&AgentEvent::TurnStart { turn: 1 });

        let initial = Message::user("initial user prompt");
        assert!(
            translator
                .translate(&AgentEvent::MessageStart {
                    message: initial.clone(),
                })
                .is_empty()
        );
        assert!(
            translator
                .translate(&AgentEvent::MessageEnd { message: initial })
                .is_empty(),
            "turn 1 initial prompt must stay filtered"
        );

        translator.translate(&AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        });
        translator.translate(&AgentEvent::MessageEnd {
            message: Message::assistant_text("first answer"),
        });

        let turn_end_injected = Message::user("check constraints").with_provenance(prov.clone());
        let start = translator.translate(&AgentEvent::MessageStart {
            message: turn_end_injected.clone(),
        });
        let end = translator.translate(&AgentEvent::MessageEnd {
            message: turn_end_injected,
        });
        assert!(
            matches!(
                start.as_slice(),
                [SessionEvent::MessageStart {
                    role: Role::User,
                    ..
                }]
            ),
            "on_turn_end user message_start must be emitted: {start:?}"
        );
        assert!(
            matches!(
                end.as_slice(),
                [SessionEvent::MessageEnd { message, .. }]
                    if message.role == Role::User && message.provenance.as_ref() == Some(&prov)
            ),
            "on_turn_end user message_end must be emitted: {end:?}"
        );

        translator.translate(&AgentEvent::TurnEnd { turn: 1 });
        let before_settle_injected =
            Message::user("before settle check").with_provenance(prov.clone());
        let settle_start = translator.translate(&AgentEvent::MessageStart {
            message: before_settle_injected.clone(),
        });
        let settle_end = translator.translate(&AgentEvent::MessageEnd {
            message: before_settle_injected,
        });
        assert!(
            settle_start.iter().any(|e| matches!(
                e,
                SessionEvent::MessageStart {
                    role: Role::User,
                    ..
                }
            )),
            "before_settle user message_start must be emitted: {settle_start:?}"
        );
        assert!(
            settle_end.iter().any(|e| matches!(
                e,
                SessionEvent::MessageEnd { message, .. } if message.role == Role::User
            )),
            "before_settle user message_end must be emitted: {settle_end:?}"
        );

        // Turn 2 pre-assistant steer is emitted live once consumed by the loop.
        translator.translate(&AgentEvent::TurnStart { turn: 2 });
        let steer = Message::user("user steer");
        assert!(matches!(
            translator
                .translate(&AgentEvent::MessageStart {
                    message: steer.clone(),
                })
                .as_slice(),
            [SessionEvent::MessageStart {
                role: Role::User,
                ..
            }]
        ));
        assert!(matches!(
            translator
                .translate(&AgentEvent::MessageEnd { message: steer })
                .as_slice(),
            [SessionEvent::MessageEnd { message, .. }] if message.role == Role::User
        ));

        // Turn 2 post-assistant hook injection must be emitted.
        translator.translate(&AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        });
        translator.translate(&AgentEvent::MessageEnd {
            message: Message::assistant_text("second answer"),
        });
        let turn2_injected = Message::user("turn 2 note").with_provenance(prov);
        assert!(matches!(
            translator
                .translate(&AgentEvent::MessageStart {
                    message: turn2_injected.clone(),
                })
                .as_slice(),
            [SessionEvent::MessageStart {
                role: Role::User,
                ..
            }]
        ));
        assert!(matches!(
            translator
                .translate(&AgentEvent::MessageEnd {
                    message: turn2_injected,
                })
                .as_slice(),
            [SessionEvent::MessageEnd { message, .. }] if message.role == Role::User
        ));
    }

    #[test]
    fn wire_preview_bounds_tool_result_metadata_media_fields_and_json_escaping() {
        let huge_id = "i".repeat(5 * 1024 * 1024);
        let huge_name = "n".repeat(5 * 1024 * 1024);
        let huge_media_type = format!("image/{}", "m".repeat(5 * 1024 * 1024));
        let huge_filename = format!("{}.png", "f".repeat(5 * 1024 * 1024));
        let escaped_text = "\u{0000}".repeat(200 * 1024);

        let mut translator = translator();
        let meta_event = translator.translate(&AgentEvent::MessageEnd {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                huge_id,
                Some(huge_name),
                vec![ContentBlock::text("ok")],
                false,
            )]),
        });
        let meta_len = serialize_wire_len(&meta_event[0]);
        assert!(
            meta_len < loom_protocol::DEFAULT_MAX_FRAME_BYTES / 2,
            "oversized tool_result metadata bypassed wire budget: {meta_len}"
        );

        let media_event = translator.translate(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "c-media-meta".to_string(),
            tool_name: "read".to_string(),
            result: ToolResult {
                content: vec![ContentBlock::Media {
                    kind: MediaKind::Image,
                    media_type: huge_media_type,
                    source: MediaSource::Base64 {
                        data: "AAAA".to_string(),
                    },
                    name: Some(huge_filename),
                }],
                is_error: false,
                synthetic: false,
                error: None,
                failure: None,
                structured_output: None,
            },
            is_error: false,
        });
        let media_len = serialize_wire_len(&media_event[0]);
        assert!(
            media_len < loom_protocol::DEFAULT_MAX_FRAME_BYTES / 2,
            "oversized media metadata bypassed wire budget: {media_len}"
        );

        let escaped_event = translator.translate(&AgentEvent::MessageEnd {
            message: Message::assistant_text(escaped_text),
        });
        let escaped_len = serialize_wire_len(&escaped_event[0]);
        assert!(
            escaped_len <= MESSAGE_PREVIEW_TOTAL_BYTES + 1024,
            "JSON escaping expansion bypassed message preview budget: {escaped_len}"
        );
    }
}
