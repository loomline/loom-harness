use loom_core::{Message, Usage};
use loom_session::{
    CURRENT_SCHEMA_VERSION, EntryKind, Session, SessionEntry, SubagentNotificationKind,
    is_subagent_notification_message, migrate_entry, parse_entry_line, project_messages,
    session_tree, subagent_notification_message,
};
use serde_json::json;

fn notification(
    id: &str,
    parent: Option<&str>,
    kind: SubagentNotificationKind,
    text: &str,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::SubagentNotification {
            child_session_id: "child-1".to_string(),
            kind,
            text: text.to_string(),
            definition: Some("reviewer".to_string()),
            tool_use_id: None,
            usage: None,
        },
    )
}

#[test]
fn subagent_notification_wire_format_and_roundtrip() {
    let plain = notification(
        "n1",
        Some("u1"),
        SubagentNotificationKind::Completed,
        "done",
    );
    assert_eq!(
        serde_json::to_string(&plain).unwrap(),
        r#"{"id":"n1","parentId":"u1","v":2,"type":"subagent_notification","child_session_id":"child-1","kind":"completed","text":"done","definition":"reviewer"}"#
    );
    let parsed = parse_entry_line(&plain.to_json_line()).unwrap();
    match parsed {
        loom_session::ParsedLine::Entry(entry) => assert_eq!(entry, plain),
        other => panic!("unexpected parsed line: {other:?}"),
    }

    let rich = SessionEntry::new(
        "n2",
        None,
        EntryKind::SubagentNotification {
            child_session_id: "child-2".to_string(),
            kind: SubagentNotificationKind::Failed,
            text: "boom".to_string(),
            definition: None,
            tool_use_id: Some("call_1".to_string()),
            usage: Some(Usage {
                input_tokens: 3,
                output_tokens: 4,
                cache_read_input_tokens: Some(5),
                cache_creation_input_tokens: None,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            }),
        },
    );
    let value = serde_json::to_value(&rich).unwrap();
    assert_eq!(value["type"], "subagent_notification");
    assert_eq!(value["kind"], "failed");
    assert_eq!(value["tool_use_id"], "call_1");
    assert_eq!(
        value["usage"],
        json!({"input_tokens": 3, "output_tokens": 4, "cache_read_input_tokens": 5})
    );
    let roundtrip: SessionEntry = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(roundtrip, rich);
    assert_eq!(roundtrip.schema_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(migrate_entry(roundtrip.clone()).unwrap(), rich);

    for (kind, wire) in [
        (SubagentNotificationKind::Completed, "completed"),
        (SubagentNotificationKind::Failed, "failed"),
        (SubagentNotificationKind::Stopped, "stopped"),
        (SubagentNotificationKind::Message, "message"),
    ] {
        assert_eq!(kind.as_str(), wire);
        let entry = notification("k", None, kind, "body");
        assert_eq!(serde_json::to_value(&entry).unwrap()["kind"], json!(wire));
    }
}

#[test]
fn subagent_notification_projects_as_user_message_in_path_order() {
    let entries = vec![
        SessionEntry::new(
            "u1",
            None,
            EntryKind::Message {
                message: Message::user("start"),
            },
        ),
        notification("n1", Some("u1"), SubagentNotificationKind::Completed, "ok"),
        SessionEntry::new(
            "a1",
            Some("n1".to_string()),
            EntryKind::Message {
                message: Message::assistant_text("parent"),
            },
        ),
    ];
    let session = Session::from_entries("s", entries, Some("a1".to_string()));
    let expected = subagent_notification_message(
        SubagentNotificationKind::Completed,
        "child-1",
        Some("reviewer"),
        "ok",
    );
    assert_eq!(
        expected,
        "[subagent notification: completed]\nchild: child-1\ndefinition: reviewer\n\nok"
    );
    assert_eq!(
        session.project().unwrap(),
        vec![
            Message::user("start"),
            Message::user(&expected),
            Message::assistant_text("parent"),
        ]
    );
    assert_eq!(
        session.project_at("n1").unwrap(),
        vec![Message::user("start"), Message::user(&expected)]
    );
    let paired = session.project_entries().unwrap();
    assert_eq!(paired.len(), 3);
    assert_eq!(paired[1].0.as_deref(), Some("n1"));
    assert_eq!(paired[1].1, Message::user(&expected));
    let path = session.path("a1").unwrap();
    assert_eq!(project_messages(&path).unwrap(), session.project().unwrap());

    let tree = session_tree(&session).unwrap();
    let node = tree.nodes.iter().find(|node| node.id == "n1").unwrap();
    assert_eq!(node.kind, "subagent_notification");
    assert_eq!(node.role, None);
    assert_eq!(node.label.as_deref(), Some("subagent completed: child-1"));
    assert_eq!(node.summary, None);
}

#[test]
fn subagent_notification_is_retained_after_compaction_boundary() {
    let entries = vec![
        SessionEntry::new(
            "u1",
            None,
            EntryKind::Message {
                message: Message::user("old"),
            },
        ),
        SessionEntry::new(
            "u2",
            Some("u1".to_string()),
            EntryKind::Message {
                message: Message::user("kept"),
            },
        ),
        notification("n1", Some("u2"), SubagentNotificationKind::Message, "note"),
        SessionEntry::new(
            "a1",
            Some("n1".to_string()),
            EntryKind::Message {
                message: Message::assistant_text("answer"),
            },
        ),
        SessionEntry::new(
            "c1",
            Some("a1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "u1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("u2".to_string()),
            },
        ),
    ];
    let session = Session::from_entries("s", entries, Some("c1".to_string()));
    let expected_notice = subagent_notification_message(
        SubagentNotificationKind::Message,
        "child-1",
        Some("reviewer"),
        "note",
    );
    assert_eq!(
        session.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nS"),
            Message::user("kept"),
            Message::user(&expected_notice),
            Message::assistant_text("answer"),
        ]
    );
    let paired = session.project_entries().unwrap();
    assert_eq!(paired[2].0.as_deref(), Some("n1"));
}

#[test]
fn existing_v2_entry_projection_is_unaffected() {
    let entries = vec![
        SessionEntry::new(
            "b1",
            None,
            EntryKind::BranchSummary {
                summary: "did work".to_string(),
                from_leaf: None,
            },
        ),
        SessionEntry::new(
            "x1",
            Some("b1".to_string()),
            EntryKind::Custom {
                data: json!({"k": 1}),
                namespace: Some("acme".to_string()),
            },
        ),
    ];
    let session = Session::from_entries("s", entries, Some("x1".to_string()));
    assert_eq!(
        session.project().unwrap(),
        vec![Message::user("[branch summary]\ndid work")]
    );
}

#[test]
fn canonical_frame_separates_headers_from_body_and_trims_header_values() {
    let framed = subagent_notification_message(
        SubagentNotificationKind::Completed,
        "  child 1  ",
        Some("  reviewer bot  "),
        "definition: body line\n\nchild: body line",
    );
    assert_eq!(
        framed,
        "[subagent notification: completed]\nchild: child 1\ndefinition: reviewer bot\n\ndefinition: body line\n\nchild: body line"
    );
    assert_eq!(
        subagent_notification_message(
            SubagentNotificationKind::Message,
            "   ",
            Some("  "),
            "plain body"
        ),
        "[subagent notification: message]\n\nplain body"
    );
    assert_eq!(
        subagent_notification_message(SubagentNotificationKind::Stopped, "c", None, ""),
        "[subagent notification: stopped]\nchild: c\n\n"
    );
}

#[test]
fn subagent_notification_message_predicate_matches_projection_only() {
    let entry = notification("n1", None, SubagentNotificationKind::Message, "hello");
    let message = project_messages(&[&entry]).unwrap().remove(0);
    assert!(is_subagent_notification_message(&message));
    assert!(!is_subagent_notification_message(&Message::user(
        "plain user text"
    )));
    assert!(!is_subagent_notification_message(&Message::assistant_text(
        "[subagent notification: completed]"
    )));
}
