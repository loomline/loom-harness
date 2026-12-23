use loom_core::{ContentBlock, Message};
use loom_session::{MicroCompactionConfig, microcompact_messages};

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
fn default_config_is_two_turns_and_two_thousand_chars() {
    let config = MicroCompactionConfig::default();
    assert_eq!(config.keep_turns, 2);
    assert_eq!(config.max_tool_result_chars, 2000);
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
