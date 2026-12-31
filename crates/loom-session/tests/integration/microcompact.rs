use loom_core::{ContentBlock, Message};
use loom_session::{MicroCompactionConfig, microcompact_messages, microcompact_tool_batches};

fn tool_result(call_id: &str, text: &str) -> ContentBlock {
    ContentBlock::tool_result(
        call_id,
        Some("bash".to_string()),
        vec![ContentBlock::text(text)],
        false,
    )
}

fn tool_message(block: ContentBlock) -> Message {
    Message::tool_results(vec![block])
}

#[test]
fn default_config_uses_elevated_savings_floor_and_disabled_auto_pressure() {
    let config = MicroCompactionConfig::default();
    assert_eq!(config.keep_turns, 2);
    assert_eq!(config.keep_batches, 5);
    assert_eq!(config.max_tool_result_chars, 2000);
    assert_eq!(config.min_savings_tokens, 8_000);
    assert!(config.protect_errors);
    assert!(!config.auto_pressure_enabled);
    assert_eq!(config.cache_payoff_turns, 3);
    assert_eq!(config.emergency_pressure_ratio, 0.92);
    assert_eq!(config.min_new_batches_since_microcompact, 4);

    let parsed: MicroCompactionConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(parsed, config);

    let built = config
        .clone()
        .with_auto_pressure_enabled(true)
        .with_cache_payoff_turns(5)
        .with_emergency_pressure_ratio(0.95)
        .with_min_new_batches_since_microcompact(6);
    assert!(built.auto_pressure_enabled);
    assert_eq!(built.cache_payoff_turns, 5);
    assert_eq!(built.emergency_pressure_ratio, 0.95);
    assert_eq!(built.min_new_batches_since_microcompact, 6);
}

#[test]
fn recent_turns_are_intact_and_old_large_tool_results_are_truncated() {
    let large = "a".repeat(300);
    let recent_large = "b".repeat(300);
    let messages = vec![
        Message::user("turn 1"),
        Message::assistant_text("calling"),
        tool_message(tool_result("call-old", &large)),
        Message::user("turn 2"),
        Message::assistant_text("calling"),
        tool_message(tool_result("call-recent", &recent_large)),
        Message::user("turn 3"),
        Message::assistant_text("done"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 2,
        max_tool_result_chars: 100,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);

    assert_eq!(out.len(), messages.len());
    // Older message: truncated with the marker and preserving metadata.
    assert_eq!(out[0], messages[0]);
    assert_eq!(out[1], messages[1]);
    assert_eq!(
        out[2],
        tool_message(ContentBlock::tool_result(
            "call-old",
            Some("bash".to_string()),
            vec![ContentBlock::text(format!(
                "{}\n[truncated]",
                "a".repeat(100)
            ))],
            false,
        ))
    );
    // The last two user-initiated turns are untouched even when large.
    assert_eq!(&out[3..], &messages[3..]);
}

#[test]
fn small_tool_results_and_other_blocks_are_unchanged() {
    let text = "a".repeat(100);
    let messages = vec![
        Message::user("turn 1"),
        tool_message(ContentBlock::tool_result(
            "call-small",
            None,
            vec![
                ContentBlock::text(text.clone()),
                ContentBlock::image("image/png", "AAAA"),
            ],
            true,
        )),
        Message::user("turn 2"),
        Message::assistant_text("ok"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 1,
        max_tool_result_chars: 100,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    // Exactly at the limit is not greater than the limit: unchanged.
    assert_eq!(out, messages);
}

#[test]
fn fewer_turns_than_keep_turns_changes_nothing() {
    let messages = vec![
        Message::user("turn 1"),
        tool_message(tool_result("call-1", &"z".repeat(500))),
        Message::user("turn 2"),
        Message::assistant_text("ok"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 3,
        max_tool_result_chars: 10,
        ..MicroCompactionConfig::default()
    };
    assert_eq!(microcompact_messages(&messages, &config), messages);
}

#[test]
fn truncation_counts_chars_not_bytes_and_preserves_error_fields() {
    let multibyte = "é".repeat(10);
    assert_eq!(multibyte.len(), 20);
    let messages = vec![
        Message::user("old"),
        tool_message(ContentBlock::tool_result(
            "call-1",
            Some("read".to_string()),
            vec![ContentBlock::text(multibyte)],
            true,
        )),
        Message::user("new"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 1,
        max_tool_result_chars: 5,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    let expected = ContentBlock::tool_result(
        "call-1",
        Some("read".to_string()),
        vec![ContentBlock::text("ééééé\n[truncated]".to_string())],
        true,
    );
    assert_eq!(out[1].content, vec![expected]);
}

#[test]
fn oversized_tool_result_truncates_text_but_keeps_media_blocks() {
    use loom_core::{MediaKind, MediaSource};

    let image = ContentBlock::image("image/png", "AAAA");
    let audio = ContentBlock::media(
        MediaKind::Audio,
        "audio/wav",
        MediaSource::Base64 {
            data: "BBBB".to_string(),
        },
    );
    let nested = ContentBlock::tool_result(
        "inner",
        None,
        vec![ContentBlock::text("nested text"), audio.clone()],
        false,
    );
    let messages = vec![
        Message::user("old"),
        tool_message(ContentBlock::tool_result(
            "call-1",
            Some("read".to_string()),
            vec![ContentBlock::text("abcdefghij"), image.clone(), nested],
            false,
        )),
        Message::user("new"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 1,
        max_tool_result_chars: 4,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    assert_eq!(
        out[1].content,
        vec![ContentBlock::tool_result(
            "call-1",
            Some("read".to_string()),
            vec![
                ContentBlock::text("abcd\n[truncated]".to_string()),
                image,
                audio,
            ],
            false,
        )]
    );
}

#[test]
fn nested_tool_result_content_counts_and_truncates() {
    let nested = ContentBlock::tool_result("inner", None, vec![ContentBlock::text("defgh")], false);
    let outer = ContentBlock::tool_result(
        "outer",
        Some("tool".to_string()),
        vec![ContentBlock::text("abc"), nested],
        false,
    );
    let messages = vec![
        Message::user("old"),
        Message::tool_results(vec![outer]),
        Message::user("new"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 1,
        max_tool_result_chars: 4,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    // Nested text is walked: "abc" + "defgh" = 8 chars > 4 -> first 4 chars.
    assert_eq!(
        out[1].content,
        vec![ContentBlock::tool_result(
            "outer",
            Some("tool".to_string()),
            vec![ContentBlock::text("abcd\n[truncated]".to_string())],
            false,
        )]
    );
}

#[test]
fn branch_summary_does_not_protect_or_break_recent_turns() {
    let large = "a".repeat(300);
    let summary = Message::user("[branch summary]\nold branch");
    let messages = vec![
        Message::user("turn 1"),
        Message::assistant_text("calling"),
        tool_message(tool_result("call-old", &large)),
        summary.clone(),
        Message::user("turn 2"),
        Message::assistant_text("done"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 2,
        max_tool_result_chars: 100,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    assert_eq!(
        out, messages,
        "two real user turns must both be protected despite the branch summary"
    );
}

#[test]
fn subagent_notification_burst_does_not_evict_real_user_turns() {
    use loom_session::{SubagentNotificationKind, subagent_notification_message};

    let large_turn1 = "a".repeat(300);
    let large_turn2 = "b".repeat(300);
    let messages = vec![
        Message::user("real turn 1"),
        Message::assistant_text("calling tool 1"),
        tool_message(tool_result("call-1", &large_turn1)),
        Message::user("real turn 2"),
        Message::assistant_text("calling tool 2"),
        tool_message(tool_result("call-2", &large_turn2)),
        Message::user(subagent_notification_message(
            SubagentNotificationKind::Completed,
            "child-1",
            Some("worker"),
            "subagent 1 finished",
        )),
        Message::user(subagent_notification_message(
            SubagentNotificationKind::Completed,
            "child-2",
            Some("worker"),
            "subagent 2 finished",
        )),
        Message::user(subagent_notification_message(
            SubagentNotificationKind::Failed,
            "child-3",
            None,
            "subagent 3 failed",
        )),
        Message::user(subagent_notification_message(
            SubagentNotificationKind::Message,
            "child-4",
            None,
            "progress update",
        )),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 2,
        max_tool_result_chars: 100,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    assert_eq!(
        out, messages,
        "a burst of subagent notifications must not evict real user turns from the protection window"
    );

    // Adding a third real user turn only evicts turn 1, keeping turns 2 and 3 intact
    // regardless of the intervening notification burst.
    let mut with_turn3 = messages;
    with_turn3.push(Message::user("real turn 3"));
    with_turn3.push(Message::assistant_text("done"));
    let out3 = microcompact_messages(&with_turn3, &config);
    assert_eq!(
        out3[2],
        tool_message(ContentBlock::tool_result(
            "call-1",
            Some("bash".to_string()),
            vec![ContentBlock::text(format!(
                "{}\n[truncated]",
                "a".repeat(100)
            ))],
            false,
        )),
        "turn 1 is evicted once a third real user turn arrives"
    );
    assert_eq!(
        &out3[3..],
        &with_turn3[3..],
        "turn 2 and turn 3 remain fully protected despite subagent notifications"
    );
}

#[test]
fn legacy_microcompact_messages_never_drops_blob_handle_receipt() {
    let sha = "ab".repeat(32);
    let body = format!(
        "{}\n[output truncated: showing 500 of 9000 chars; handle blob:{sha}; full output stored as artifact {sha} at /tmp/blobs/{sha} (9000 bytes)]",
        "x".repeat(500)
    );
    let messages = vec![
        Message::user("turn 1"),
        tool_message(tool_result("call-blob", &body)),
        Message::user("turn 2"),
    ];
    let config = MicroCompactionConfig {
        keep_turns: 1,
        max_tool_result_chars: 40,
        ..MicroCompactionConfig::default()
    };
    let out = microcompact_messages(&messages, &config);
    let text = match &out[1].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ContentBlock::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        },
        other => panic!("expected tool result, got {other:?}"),
    };
    assert!(
        text.contains(&format!("blob:{sha}")),
        "legacy microcompact must retain blob receipt: {text}"
    );
}

#[test]
fn microcompact_tool_batches_keeps_last_five_batches_and_ignores_notifications() {
    use loom_session::{SubagentNotificationKind, subagent_notification_message};

    let mut messages = vec![Message::user("start")];
    for batch_idx in 0..6 {
        let call_id = format!("call-{batch_idx}");
        let payload = format!("HEAD_{batch_idx}_{}_TAIL_{batch_idx}", "a".repeat(3_000));
        messages.push(Message::assistant(vec![ContentBlock::tool_call(
            &call_id,
            "inspect",
            serde_json::json!({}),
        )]));
        messages.push(Message::tool_results(vec![ContentBlock::tool_result(
            &call_id,
            Some("inspect".to_string()),
            vec![ContentBlock::text(payload)],
            false,
        )]));
    }
    // Appending a burst of subagent notifications and user messages must not
    // advance the tool-batch window or evict batch 1..5.
    for i in 0..8 {
        messages.push(Message::user(subagent_notification_message(
            SubagentNotificationKind::Completed,
            &format!("child-{i}"),
            Some("worker"),
            "done",
        )));
    }
    messages.push(Message::user("follow up question"));

    let config = MicroCompactionConfig {
        max_tool_result_chars: 250,
        min_savings_tokens: 256,
        ..MicroCompactionConfig::default()
    };
    let outcome = microcompact_tool_batches(
        &messages,
        &config,
        |tool| tool == "inspect",
        |call_id| Some(format!("entry-for-{call_id}")),
    );
    assert!(outcome.applied);
    assert_eq!(outcome.compacted_count, 1);
    assert!(outcome.saved_tokens >= config.min_savings_tokens);

    // Batch 0 (message index 2) was compacted with head+tail and entry handle.
    let batch0_text = match &outcome.messages[2].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ContentBlock::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        },
        other => panic!("expected tool result, got {other:?}"),
    };
    assert!(batch0_text.starts_with("HEAD_0_"), "{batch0_text}");
    assert!(
        batch0_text.contains("\n... [middle omitted] ...\n"),
        "{batch0_text}"
    );
    assert!(batch0_text.contains("_TAIL_0"), "{batch0_text}");
    assert!(
        batch0_text.contains("entry:entry-for-call-0"),
        "{batch0_text}"
    );

    // Batches 1..5 remain completely untouched.
    for batch_idx in 1..6 {
        let msg_idx = 1 + batch_idx * 2 + 1;
        assert_eq!(
            outcome.messages[msg_idx], messages[msg_idx],
            "batch {batch_idx} must stay intact within keep_batches=5"
        );
    }
}

#[test]
fn microcompact_tool_batches_respects_min_savings_threshold() {
    let mut messages = vec![Message::user("start")];
    for batch_idx in 0..6 {
        let call_id = format!("call-{batch_idx}");
        // Only slightly above max_tool_result_chars (saved < 256 tokens = 1024 chars).
        let payload = "x".repeat(400);
        messages.push(Message::assistant(vec![ContentBlock::tool_call(
            &call_id,
            "inspect",
            serde_json::json!({}),
        )]));
        messages.push(Message::tool_results(vec![ContentBlock::tool_result(
            &call_id,
            Some("inspect".to_string()),
            vec![ContentBlock::text(payload)],
            false,
        )]));
    }

    let config = MicroCompactionConfig {
        max_tool_result_chars: 250,
        min_savings_tokens: 256,
        ..MicroCompactionConfig::default()
    };
    let outcome = microcompact_tool_batches(&messages, &config, |_| true, |_| None);
    assert!(!outcome.applied);
    assert_eq!(outcome.compacted_count, 0);
    assert_eq!(outcome.saved_tokens, 0);
    assert_eq!(outcome.messages, messages);
}

#[test]
fn microcompact_tool_batches_protects_errors_media_non_compactable_and_preserves_blob_handle() {
    let sha = "cd".repeat(32);
    let large_body = format!(
        "BEGIN_DATA_{}_END_DATA\n[output truncated: showing 3000 of 9000 chars; handle blob:{sha}; full output stored as artifact {sha} at mem://{sha} (9000 bytes)]",
        "z".repeat(3_000)
    );
    let mut messages = vec![
        Message::user("start"),
        Message::assistant(vec![
            ContentBlock::tool_call("c-err", "inspect", serde_json::json!({})),
            ContentBlock::tool_call("c-media", "inspect", serde_json::json!({})),
            ContentBlock::tool_call("c-protected", "mutate", serde_json::json!({})),
            ContentBlock::tool_call("c-blob", "inspect", serde_json::json!({})),
        ]),
        Message::tool_results(vec![
            ContentBlock::tool_result(
                "c-err",
                Some("inspect".to_string()),
                vec![ContentBlock::text("E".repeat(4_000))],
                true,
            ),
            ContentBlock::tool_result(
                "c-media",
                Some("inspect".to_string()),
                vec![
                    ContentBlock::text("M".repeat(4_000)),
                    ContentBlock::image("image/png", "AAAA"),
                ],
                false,
            ),
            ContentBlock::tool_result(
                "c-protected",
                Some("mutate".to_string()),
                vec![ContentBlock::text("P".repeat(4_000))],
                false,
            ),
            ContentBlock::tool_result(
                "c-blob",
                Some("inspect".to_string()),
                vec![ContentBlock::text(large_body)],
                false,
            ),
        ]),
    ];

    // Add 5 newer batches so batch 0 becomes eligible.
    for i in 1..=5 {
        let id = format!("recent-{i}");
        messages.push(Message::assistant(vec![ContentBlock::tool_call(
            &id,
            "inspect",
            serde_json::json!({}),
        )]));
        messages.push(Message::tool_results(vec![ContentBlock::tool_result(
            &id,
            Some("inspect".to_string()),
            vec![ContentBlock::text("ok")],
            false,
        )]));
    }

    let config = MicroCompactionConfig {
        keep_batches: 5,
        max_tool_result_chars: 300,
        min_savings_tokens: 256,
        protect_errors: true,
        ..MicroCompactionConfig::default()
    };
    let outcome = microcompact_tool_batches(
        &messages,
        &config,
        |tool| tool == "inspect",
        |call_id| Some(format!("entry-{call_id}")),
    );
    assert!(outcome.applied);
    assert_eq!(outcome.compacted_count, 1);

    // Error, media, and non-compactable tool results stay untouched.
    assert_eq!(outcome.messages[2].content[0], messages[2].content[0]);
    assert_eq!(outcome.messages[2].content[1], messages[2].content[1]);
    assert_eq!(outcome.messages[2].content[2], messages[2].content[2]);

    // Eligible tool result with existing blob handle preserves blob:<sha> and
    // keeps head + tail of the payload.
    let blob_text = match &outcome.messages[2].content[3] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ContentBlock::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        },
        other => panic!("expected tool result, got {other:?}"),
    };
    assert!(blob_text.starts_with("BEGIN_DATA_"), "{blob_text}");
    assert!(blob_text.contains("_END_DATA"), "{blob_text}");
    assert!(blob_text.contains(&format!("blob:{sha}")), "{blob_text}");
    assert!(
        !blob_text.contains("entry:entry-c-blob"),
        "existing blob handle takes precedence over entry handle: {blob_text}"
    );
}

#[test]
fn microcompact_tool_batches_skips_results_without_blob_or_entry_handle() {
    let mut messages = vec![Message::user("start")];
    for batch_idx in 0..6 {
        let call_id = format!("call-{batch_idx}");
        let payload = format!("HEAD_{batch_idx}_{}_TAIL_{batch_idx}", "x".repeat(4_000));
        messages.push(Message::assistant(vec![ContentBlock::tool_call(
            &call_id,
            "inspect",
            serde_json::json!({}),
        )]));
        messages.push(Message::tool_results(vec![ContentBlock::tool_result(
            &call_id,
            Some("inspect".to_string()),
            vec![ContentBlock::text(payload)],
            false,
        )]));
    }

    let config = MicroCompactionConfig {
        keep_batches: 2,
        max_tool_result_chars: 250,
        min_savings_tokens: 1,
        ..MicroCompactionConfig::default()
    };

    // Neither a `blob:<sha256>` handle nor an `entry:<id>` handle is available:
    // microcompact must skip those results verbatim rather than producing
    // handle-less lossy output.
    let outcome = microcompact_tool_batches(&messages, &config, |_| true, |_| None);
    assert!(
        !outcome.applied,
        "handle-less tool results must not be microcompacted"
    );
    assert_eq!(outcome.compacted_count, 0);
    assert_eq!(outcome.messages, messages);

    // Whitespace-only entry id is also invalid and must be skipped.
    let whitespace_outcome =
        microcompact_tool_batches(&messages, &config, |_| true, |_| Some("   ".to_string()));
    assert!(!whitespace_outcome.applied);
    assert_eq!(whitespace_outcome.compacted_count, 0);
    assert_eq!(whitespace_outcome.messages, messages);
}
