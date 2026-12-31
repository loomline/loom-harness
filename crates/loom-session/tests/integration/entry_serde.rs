use loom_core::{ContentBlock, ErrorKind, LoomError, Message};
use loom_session::{
    EntryKind, LeafRecord, ParsedLine, SessionEntry, parse_entry_line, parse_entry_line_at,
};
use serde_json::json;

#[test]
fn message_entry_exact_wire_format() {
    let entry = SessionEntry::new(
        "e1",
        None,
        EntryKind::Message {
            message: Message::user("hello"),
        },
    );
    let json = serde_json::to_string(&entry).unwrap();
    assert_eq!(
        json,
        r#"{"id":"e1","v":2,"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#
    );
    assert_eq!(entry.to_json_line(), json);
    assert!(!json.contains('\n'));

    let child = SessionEntry::new(
        "e2",
        Some("e1".to_string()),
        EntryKind::Message {
            message: Message::assistant(vec![ContentBlock::text("hi")]),
        },
    );
    let child_json = serde_json::to_string(&child).unwrap();
    assert_eq!(
        child_json,
        r#"{"id":"e2","parentId":"e1","v":2,"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#
    );
}

#[test]
fn model_change_entry_exact_wire_format() {
    let with_provider = SessionEntry::new(
        "m1",
        Some("e1".to_string()),
        EntryKind::ModelChange {
            model: "claude-sonnet-4".to_string(),
            provider: Some("anthropic".to_string()),
        },
    );
    assert_eq!(
        serde_json::to_string(&with_provider).unwrap(),
        r#"{"id":"m1","parentId":"e1","v":2,"type":"model_change","model":"claude-sonnet-4","provider":"anthropic"}"#
    );

    let without_provider = SessionEntry::new(
        "m2",
        None,
        EntryKind::ModelChange {
            model: "gpt-4o".to_string(),
            provider: None,
        },
    );
    assert_eq!(
        serde_json::to_string(&without_provider).unwrap(),
        r#"{"id":"m2","v":2,"type":"model_change","model":"gpt-4o"}"#
    );
}

#[test]
fn compaction_and_custom_entry_exact_wire_format() {
    let compaction = SessionEntry::new(
        "c1",
        Some("e2".to_string()),
        EntryKind::Compaction {
            summary: "short".to_string(),
            replaces_up_to: "e1".to_string(),
            tokens_before: Some(42),
            first_kept_entry_id: None,
        },
    );
    assert_eq!(
        serde_json::to_string(&compaction).unwrap(),
        r#"{"id":"c1","parentId":"e2","v":2,"type":"compaction","summary":"short","replaces_up_to":"e1","tokens_before":42}"#
    );

    let compaction_no_tokens = SessionEntry::new(
        "c2",
        None,
        EntryKind::Compaction {
            summary: "s".to_string(),
            replaces_up_to: "e1".to_string(),
            tokens_before: None,
            first_kept_entry_id: None,
        },
    );
    assert_eq!(
        serde_json::to_string(&compaction_no_tokens).unwrap(),
        r#"{"id":"c2","v":2,"type":"compaction","summary":"s","replaces_up_to":"e1"}"#
    );

    let custom = SessionEntry::new(
        "x1",
        Some("c1".to_string()),
        EntryKind::Custom {
            data: json!({"key": 1}),
            namespace: None,
        },
    );
    assert_eq!(
        serde_json::to_string(&custom).unwrap(),
        r#"{"id":"x1","parentId":"c1","v":2,"type":"custom","data":{"key":1}}"#
    );
}

#[test]
fn entries_round_trip_through_parse_entry_line() {
    let entries = vec![
        SessionEntry::new(
            "e1",
            None,
            EntryKind::Message {
                message: Message::user("hello"),
            },
        ),
        SessionEntry::new(
            "e2",
            Some("e1".to_string()),
            EntryKind::Message {
                message: Message::assistant(vec![
                    ContentBlock::thinking("thought"),
                    ContentBlock::tool_call("call_1", "read", json!({"path": "a.rs"})),
                ]),
            },
        ),
        SessionEntry::new(
            "m1",
            Some("e2".to_string()),
            EntryKind::ModelChange {
                model: "model".to_string(),
                provider: Some("provider".to_string()),
            },
        ),
        SessionEntry::new(
            "c1",
            Some("m1".to_string()),
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: "e2".to_string(),
                tokens_before: Some(10),
                first_kept_entry_id: None,
            },
        ),
        SessionEntry::new(
            "x1",
            Some("c1".to_string()),
            EntryKind::Custom {
                data: json!({"anything": [1, 2, 3]}),
                namespace: None,
            },
        ),
        SessionEntry::new(
            "x2",
            None,
            EntryKind::Custom {
                data: serde_json::Value::Null,
                namespace: None,
            },
        ),
    ];

    for entry in entries {
        let line = entry.to_json_line();
        let parsed = parse_entry_line(&line).unwrap();
        assert_eq!(parsed, ParsedLine::Entry(entry.clone()));
        // Trailing newline is tolerated.
        let parsed = parse_entry_line(&format!("{line}\n")).unwrap();
        assert_eq!(parsed, ParsedLine::Entry(entry));
    }
}

#[test]
fn custom_entry_default_data_when_missing() {
    let parsed = parse_entry_line(r#"{"id":"x1","type":"custom"}"#).unwrap();
    match parsed {
        ParsedLine::Entry(entry) => {
            assert_eq!(entry.id, "x1");
            assert_eq!(entry.parent_id, None);
            assert_eq!(
                entry.kind,
                EntryKind::Custom {
                    data: serde_json::Value::Null,
                    namespace: None,
                }
            );
        }
        other => panic!("expected entry, got {other:?}"),
    }
}

#[test]
fn leaf_record_wire_format_and_round_trip() {
    let record = LeafRecord::new("e1");
    assert_eq!(record.to_json_line(), r#"{"type":"leaf","leafId":"e1"}"#);
    assert_eq!(
        serde_json::to_string(&record).unwrap(),
        r#"{"type":"leaf","leafId":"e1"}"#
    );
    assert_eq!(
        parse_entry_line(&record.to_json_line()).unwrap(),
        ParsedLine::Leaf(record.clone())
    );
    assert_eq!(
        parse_entry_line(&format!("{}\n", record.to_json_line())).unwrap(),
        ParsedLine::Leaf(record)
    );
    let round_trip: LeafRecord = serde_json::from_str(r#"{"type":"leaf","leafId":"abc"}"#).unwrap();
    assert_eq!(round_trip, LeafRecord::new("abc"));
}

#[test]
fn parse_errors_report_line_numbers() {
    match parse_entry_line_at("not json", 4).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(msg.contains("invalid session record"), "{msg}");
            assert!(msg.contains("line 4"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }

    match parse_entry_line_at(r#"{"id":"e1"}"#, 2).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(msg.contains("line 2"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }

    match parse_entry_line_at(r#"{"id":"e1","type":"bogus"}"#, 5).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(msg.contains("line 5"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }

    match parse_entry_line_at(r#"{"type":"leaf"}"#, 6).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(msg.contains("line 6"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }

    match parse_entry_line_at(r#"["not","an","object"]"#, 7).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(msg.contains("line 7"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }

    match parse_entry_line("not json").unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(msg.contains("invalid session record"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }
}
