use loom_core::{ContentBlock, Message, Role};
use loom_session::{
    CompactionConfig, EntryKind, Session, SessionEntry, SubagentNotificationKind,
    plan_compaction_forced,
};
use serde_json::json;

fn message_entry(id: &str, parent: Option<&str>, message: Message) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Message { message },
    )
}

fn session_from(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session::from_entries("s", entries, leaf.map(str::to_string))
}

fn padded(label: &str) -> String {
    format!("{label}:{}", "a".repeat(200))
}

#[test]
fn abandoned_tool_call_does_not_block_cut_at_later_reused_call_id() {
    let entries = vec![
        message_entry("u0", None, Message::user("initial request")),
        message_entry(
            "a0_abandoned",
            Some("u0"),
            Message::assistant(vec![ContentBlock::tool_call(
                "c1",
                "read",
                json!({"path": "old.rs"}),
            )]),
        ),
        message_entry(
            "u_retry",
            Some("a0_abandoned"),
            Message::user(padded("retry")),
        ),
        message_entry(
            "a_retry",
            Some("u_retry"),
            Message::assistant(vec![
                ContentBlock::text(padded("retry_call")),
                ContentBlock::tool_call("c1", "read", json!({"path": "new.rs"})),
            ]),
        ),
        message_entry(
            "t_retry",
            Some("a_retry"),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".to_string()),
                vec![ContentBlock::text(padded("result"))],
                false,
            )]),
        ),
        message_entry("a_done", Some("t_retry"), Message::assistant_text("done")),
    ];
    let session = session_from(entries, Some("a_done"));

    for (keep_recent_tokens, expected_cut) in [(130, "u_retry"), (70, "a_retry")] {
        let cfg = CompactionConfig {
            reserve_ratio: 0.0,
            keep_turns: 1,
            keep_recent_tokens,
            ..CompactionConfig::new(1)
        };
        let plan = plan_compaction_forced(&session, &cfg)
            .unwrap()
            .expect("expected valid cut");
        assert_eq!(
            plan.first_kept_entry_id.as_deref(),
            Some(expected_cut),
            "keep_recent_tokens={keep_recent_tokens}"
        );
    }
}

#[test]
fn multi_result_span_with_interleaved_notification_stays_atomic() {
    let entries = vec![
        message_entry("u1", None, Message::user("first")),
        message_entry("a1", Some("u1"), Message::assistant_text("reply")),
        message_entry("u2", Some("a1"), Message::user("second")),
        message_entry(
            "a2_call",
            Some("u2"),
            Message::assistant(vec![ContentBlock::tool_call(
                "c1",
                "read",
                json!({"path": "a.rs"}),
            )]),
        ),
        message_entry(
            "t2_first",
            Some("a2_call"),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".to_string()),
                vec![ContentBlock::text(padded("first_result"))],
                false,
            )]),
        ),
        SessionEntry::new(
            "sub_notif",
            Some("t2_first".to_string()),
            EntryKind::SubagentNotification {
                child_session_id: "child-1".to_string(),
                kind: SubagentNotificationKind::Completed,
                text: "n".repeat(400),
                definition: None,
                tool_use_id: None,
                usage: None,
            },
        ),
        message_entry(
            "t2_second",
            Some("sub_notif"),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".to_string()),
                vec![ContentBlock::text(padded("second_result"))],
                false,
            )]),
        ),
        message_entry(
            "a2_done",
            Some("t2_second"),
            Message::assistant_text("done 2"),
        ),
    ];
    let session = session_from(entries, Some("a2_done"));

    for keep_recent_tokens in [20, 80, 200] {
        let cfg = CompactionConfig {
            reserve_ratio: 0.0,
            keep_turns: 1,
            keep_recent_tokens,
            ..CompactionConfig::new(1)
        };
        let plan = plan_compaction_forced(&session, &cfg)
            .unwrap()
            .expect("atomic span plan");
        assert_eq!(
            plan.first_kept_entry_id.as_deref(),
            Some("a2_done"),
            "keep_recent_tokens={keep_recent_tokens} must not split the multi-result span"
        );
        assert!(
            !plan.kept_messages.iter().any(|m| m.role == Role::Tool),
            "kept suffix must never orphan either tool result"
        );
    }
}

#[test]
fn token_budget_compaction_splits_oversized_turn_after_prior_summary_instead_of_noop() {
    let entries = vec![
        message_entry("old_u", None, Message::user("old request")),
        message_entry("old_a", Some("old_u"), Message::assistant_text("old reply")),
        SessionEntry::new(
            "c_prev",
            Some("old_a".to_string()),
            EntryKind::Compaction {
                summary: "earlier summary".to_string(),
                replaces_up_to: "old_a".to_string(),
                tokens_before: Some(500),
                first_kept_entry_id: Some("u_big".to_string()),
            },
        ),
        message_entry(
            "u_big",
            Some("c_prev"),
            Message::user(format!("big:{}", "x".repeat(800))),
        ),
        message_entry(
            "a_reply",
            Some("u_big"),
            Message::assistant_text("short ok"),
        ),
    ];
    let session = session_from(entries, Some("a_reply"));
    let cfg = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 2,
        keep_recent_tokens: 50,
        ..CompactionConfig::new(1)
    };

    let plan = plan_compaction_forced(&session, &cfg)
        .unwrap()
        .expect("should split the oversized turn instead of returning a no-op or None");
    assert!(plan.is_split_turn, "expected split turn plan: {plan:?}");
    assert_eq!(plan.replaces_up_to, "u_big");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("a_reply"));
    assert_ne!(
        plan.first_kept_entry_id.as_deref(),
        Some("u_big"),
        "must not re-emit the previous compaction boundary as a no-op"
    );
    assert_eq!(plan.turn_prefix_messages.len(), 1);
    assert_eq!(plan.turn_prefix_messages[0].role, Role::User);
    assert_eq!(plan.kept_messages.len(), 1);
    assert_eq!(plan.kept_messages[0].role, Role::Assistant);
}

#[test]
fn token_budget_compaction_returns_none_for_unsplittable_oversized_turn_after_summary() {
    let entries = vec![
        message_entry("old_u", None, Message::user("old request")),
        message_entry("old_a", Some("old_u"), Message::assistant_text("old reply")),
        SessionEntry::new(
            "c_prev",
            Some("old_a".to_string()),
            EntryKind::Compaction {
                summary: "earlier summary".to_string(),
                replaces_up_to: "old_a".to_string(),
                tokens_before: Some(500),
                first_kept_entry_id: Some("u_big".to_string()),
            },
        ),
        message_entry(
            "u_big",
            Some("c_prev"),
            Message::user(format!("big:{}", "x".repeat(800))),
        ),
    ];
    let session = session_from(entries, Some("u_big"));
    let cfg = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 2,
        keep_recent_tokens: 50,
        ..CompactionConfig::new(1)
    };

    let plan = plan_compaction_forced(&session, &cfg).unwrap();
    assert!(
        plan.is_none(),
        "unsplittable turn after synthetic summary must not produce a no-op plan: {plan:?}"
    );
}
