use loom_core::{ErrorKind, LoomError, Message};
use loom_session::{EntryKind, Session, SessionEntry, project_messages};
use serde_json::json;

fn message_entry(id: &str, parent: Option<&str>, message: Message) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Message { message },
    )
}

fn session(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session::from_entries("s", entries, leaf.map(str::to_string))
}

#[test]
fn system_messages_are_skipped() {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("u1", Some("s0"), Message::user("q")),
        message_entry("s2", Some("u1"), Message::system("sys2")),
        message_entry("a1", Some("s2"), Message::assistant_text("a")),
    ];
    let s = session(entries, Some("a1"));
    assert_eq!(
        s.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
    assert_eq!(s.get("u1").unwrap().parent_id.as_deref(), Some("s0"));
    assert_eq!(s.children(None).len(), 1);
    assert_eq!(s.children(Some("u1")).len(), 1);
    assert_eq!(s.children(Some("missing")).len(), 0);
}

#[test]
fn projection_skips_model_change_and_custom_entries() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        SessionEntry::new(
            "m1",
            Some("u1".to_string()),
            EntryKind::ModelChange {
                model: "model".to_string(),
                provider: None,
            },
        ),
        SessionEntry::new(
            "x1",
            Some("m1".to_string()),
            EntryKind::Custom {
                data: json!({"foo": "bar"}),
                namespace: None,
            },
        ),
        message_entry("a1", Some("x1"), Message::assistant_text("a")),
    ];
    let s = session(entries, Some("a1"));
    assert_eq!(
        s.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
}

#[test]
fn cycle_and_self_parent_detected() {
    let entries = vec![
        SessionEntry::new(
            "a",
            Some("b".to_string()),
            EntryKind::Custom {
                data: json!(null),
                namespace: None,
            },
        ),
        SessionEntry::new(
            "b",
            Some("a".to_string()),
            EntryKind::Custom {
                data: json!(null),
                namespace: None,
            },
        ),
        SessionEntry::new(
            "c",
            Some("c".to_string()),
            EntryKind::Custom {
                data: json!(null),
                namespace: None,
            },
        ),
    ];
    let s = session(entries, Some("a"));
    match s.project().unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("branch cycle detected"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    match s.path("c").unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("branch cycle detected"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }

    // Direct free-function use with a cyclic slice.
    let a = SessionEntry::new(
        "a",
        Some("b".to_string()),
        EntryKind::Custom {
            data: json!(null),
            namespace: None,
        },
    );
    let b = SessionEntry::new(
        "b",
        Some("a".to_string()),
        EntryKind::Custom {
            data: json!(null),
            namespace: None,
        },
    );
    let slice = vec![&a, &b];
    match project_messages(&slice).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("branch cycle detected"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
}

#[test]
fn dangling_parent_detected() {
    let entries = vec![message_entry("child", Some("ghost"), Message::user("q"))];
    let s = session(entries, Some("child"));
    match s.project().unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("dangling parentId ghost"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }

    let child = message_entry("child", Some("ghost"), Message::user("q"));
    let slice = vec![&child];
    match project_messages(&slice).unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("dangling parentId ghost"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
}

#[test]
fn unknown_leaf_errors() {
    let entries = vec![message_entry("u1", None, Message::user("q"))];
    let s = session(entries, Some("missing"));
    match s.project().unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("unknown leaf"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    match s.path("nope").unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("unknown leaf"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    match s.project_at("nope").unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => assert!(msg.contains("unknown leaf"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
}

#[test]
fn none_leaf_projects_empty() {
    let entries = vec![message_entry("u1", None, Message::user("q"))];
    let s = session(entries, None);
    assert!(s.current_path().unwrap().is_empty());
    assert_eq!(s.project().unwrap(), vec![]);
}

#[test]
fn compaction_projection_replaces_prefix_and_keeps_between_boundary_and_compaction() {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("u1", Some("s0"), Message::user("old q")),
        message_entry("a1", Some("u1"), Message::assistant_text("old a")),
        message_entry("u2", Some("a1"), Message::user("kept q")),
        SessionEntry::new(
            "c1",
            Some("u2".to_string()),
            EntryKind::Compaction {
                summary: "S1".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: Some(123),
                first_kept_entry_id: None,
            },
        ),
        message_entry("u3", Some("c1"), Message::user("new q")),
    ];
    let s = session(entries, Some("u3"));

    let projected = s.project().unwrap();
    assert_eq!(
        projected,
        vec![
            Message::user("[compaction summary]\nS1"),
            Message::user("kept q"),
            Message::user("new q"),
        ]
    );
    assert_eq!(
        projected[0],
        Message::user(format!("[compaction summary]\n{}", "S1"))
    );
}

#[test]
fn latest_compaction_wins() {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("u1", Some("s0"), Message::user("u1")),
        message_entry("a1", Some("u1"), Message::assistant_text("a1")),
        SessionEntry::new(
            "c1",
            Some("a1".to_string()),
            EntryKind::Compaction {
                summary: "S1".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: Some(1),
                first_kept_entry_id: None,
            },
        ),
        message_entry("u2", Some("c1"), Message::user("u2")),
        message_entry("a2", Some("u2"), Message::assistant_text("a2")),
        SessionEntry::new(
            "c2",
            Some("a2".to_string()),
            EntryKind::Compaction {
                summary: "S2".to_string(),
                replaces_up_to: "a2".to_string(),
                tokens_before: Some(2),
                first_kept_entry_id: None,
            },
        ),
        message_entry("u3", Some("c2"), Message::user("u3")),
    ];
    let s = session(entries, Some("u3"));
    assert_eq!(
        s.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nS2"),
            Message::user("u3"),
        ]
    );
}

#[test]
fn compaction_boundary_must_be_on_path() {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("u1", Some("s0"), Message::user("q")),
        SessionEntry::new(
            "c1",
            Some("u1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "ghost".to_string(),
                tokens_before: None,
                first_kept_entry_id: None,
            },
        ),
    ];
    let s = session(entries, Some("c1"));
    match s.project().unwrap_err() {
        LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        } => {
            assert!(
                msg.contains("compaction boundary ghost not on path"),
                "{msg}"
            );
        }
        other => panic!("expected session error, got {other:?}"),
    }
}

#[test]
fn compaction_excludes_boundary_message() {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("u1", Some("s0"), Message::user("q")),
        SessionEntry::new(
            "c1",
            Some("u1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "u1".to_string(),
                tokens_before: None,
                first_kept_entry_id: None,
            },
        ),
    ];
    let s = session(entries, Some("c1"));
    assert_eq!(
        s.project().unwrap(),
        vec![Message::user("[compaction summary]\nS")]
    );
}

#[test]
fn free_function_matches_session_projection() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        message_entry("a1", Some("u1"), Message::assistant_text("a")),
    ];
    let s = session(entries, Some("a1"));
    let path = s.path("a1").unwrap();
    assert_eq!(
        project_messages(&path).unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
    assert_eq!(project_messages(&[]).unwrap(), vec![]);
}
