use super::*;
use loom_core::{ContentBlock, MediaKind, MediaSource, Message, Role, ToolResult};

fn translator() -> Translator {
    Translator::new("turn-1".into(), Arc::new(AtomicUsize::new(0)))
}

fn serialize_wire_len(event: &SessionEvent) -> usize {
    serde_json::to_string(event).expect("serialize event").len()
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
    assert!(matches!(
        translator
            .translate(&AgentEvent::MessageStart {
                message: initial.clone(),
            })
            .as_slice(),
        [SessionEvent::MessageStart {
            role: Role::User,
            ..
        }]
    ));
    assert!(
        matches!(
            translator
                .translate(&AgentEvent::MessageEnd { message: initial })
                .as_slice(),
            [SessionEvent::MessageEnd { message, .. }] if message.role == Role::User
        ),
        "turn 1 post-commit initial prompt must be emitted"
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
    let before_settle_injected = Message::user("before settle check").with_provenance(prov.clone());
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
