use loom_core::{
    ContentBlock, ErrorKind, InteractionResolution, LoomError, Message, PendingInteraction,
    PromptSection, Usage,
};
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
fn v2_non_projected_entry_kinds_are_ignored() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        SessionEntry::new(
            "p1",
            Some("u1".to_string()),
            EntryKind::PromptSnapshot {
                prompt: "sys".to_string(),
                sections: vec![PromptSection::new("core", "Core", "sys")],
                tools: vec!["read".to_string()],
                changed_sections: None,
                tools_changed: false,
            },
        ),
        SessionEntry::new(
            "g1",
            Some("p1".to_string()),
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: None,
                    cache_creation_5m_input_tokens: None,
                    cache_creation_1h_input_tokens: None,
                    budget_units: None,
                    reasoning_tokens: None,
                },
                model: None,
                origin: loom_session::UsageOrigin::Main,
            },
        ),
        SessionEntry::new(
            "i1",
            Some("g1".to_string()),
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("int-1", "?"),
            },
        ),
        SessionEntry::new(
            "r1",
            Some("i1".to_string()),
            EntryKind::InteractionResolved {
                interaction_id: "int-1".to_string(),
                resolution: InteractionResolution::answered("ok"),
            },
        ),
        SessionEntry::new(
            "x1",
            Some("r1".to_string()),
            EntryKind::Custom {
                data: json!({"k": 1}),
                namespace: Some("acme".to_string()),
            },
        ),
        SessionEntry::new(
            "m1",
            Some("x1".to_string()),
            EntryKind::ModelChange {
                model: "model".to_string(),
                provider: None,
            },
        ),
        message_entry("a1", Some("m1"), Message::assistant_text("a")),
        // Defensive: even a v2 System message entry is skipped.
        message_entry("s1", Some("a1"), Message::system("legacy")),
    ];
    let s = session(entries, Some("s1"));
    assert_eq!(
        s.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
}

#[test]
fn branch_summary_projects_as_user_message_in_path_order() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        SessionEntry::new(
            "b1",
            Some("u1".to_string()),
            EntryKind::BranchSummary {
                summary: "did work".to_string(),
                from_leaf: Some("other-leaf".to_string()),
            },
        ),
        message_entry("a1", Some("b1"), Message::assistant_text("a")),
    ];
    let s = session(entries, Some("a1"));
    assert_eq!(
        s.project().unwrap(),
        vec![
            Message::user("q"),
            Message::user("[branch summary]\ndid work"),
            Message::assistant_text("a"),
        ]
    );
    let path = s.path("a1").unwrap();
    assert_eq!(
        project_messages(&path).unwrap(),
        vec![
            Message::user("q"),
            Message::user("[branch summary]\ndid work"),
            Message::assistant_text("a"),
        ]
    );
}

#[test]
fn compaction_first_kept_boundary_is_inclusive() {
    let entries = vec![
        message_entry("u1", None, Message::user("old q")),
        message_entry("a1", Some("u1"), Message::assistant_text("old a")),
        message_entry("u2", Some("a1"), Message::user("kept q")),
        message_entry("a2", Some("u2"), Message::assistant_text("kept a")),
        SessionEntry::new(
            "c1",
            Some("a2".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("u2".to_string()),
            },
        ),
        message_entry("u3", Some("c1"), Message::user("new q")),
    ];
    let s = session(entries, Some("u3"));
    assert_eq!(
        s.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nS"),
            Message::user("kept q"),
            Message::assistant_text("kept a"),
            Message::user("new q"),
        ]
    );
}

#[test]
fn compaction_first_kept_includes_the_boundary_entry_itself() {
    let entries = vec![
        message_entry("u1", None, Message::user("old q")),
        message_entry("a1", Some("u1"), Message::assistant_text("kept boundary a")),
        message_entry("u2", Some("a1"), Message::user("new q")),
        SessionEntry::new(
            "c1",
            Some("u2".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "u1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("a1".to_string()),
            },
        ),
    ];
    let s = session(entries, Some("c1"));
    assert_eq!(
        s.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nS"),
            Message::assistant_text("kept boundary a"),
            Message::user("new q"),
        ]
    );
}

#[test]
fn compaction_first_kept_applies_to_branch_summaries() {
    let entries = vec![
        message_entry("u1", None, Message::user("old q")),
        SessionEntry::new(
            "b1",
            Some("u1".to_string()),
            EntryKind::BranchSummary {
                summary: "old branch".to_string(),
                from_leaf: None,
            },
        ),
        message_entry("u2", Some("b1"), Message::user("kept q")),
        SessionEntry::new(
            "b2",
            Some("u2".to_string()),
            EntryKind::BranchSummary {
                summary: "new branch".to_string(),
                from_leaf: None,
            },
        ),
        message_entry("a2", Some("b2"), Message::assistant_text("kept a")),
        SessionEntry::new(
            "c1",
            Some("a2".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "b1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("u2".to_string()),
            },
        ),
    ];
    let s = session(entries, Some("c1"));
    assert_eq!(
        s.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nS"),
            Message::user("kept q"),
            Message::user("[branch summary]\nnew branch"),
            Message::assistant_text("kept a"),
        ]
    );
}

#[test]
fn compaction_first_kept_boundary_must_be_on_path() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        SessionEntry::new(
            "c1",
            Some("u1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "u1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("ghost".to_string()),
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
            assert!(msg.contains("not on path"), "{msg}");
            assert!(msg.contains("ghost"), "{msg}");
        }
        other => panic!("expected session error, got {other:?}"),
    }
}

#[test]
fn latest_compaction_first_kept_wins_over_earlier_replaces_up_to() {
    let entries = vec![
        message_entry("u1", None, Message::user("u1")),
        message_entry("a1", Some("u1"), Message::assistant_text("a1")),
        message_entry("u2", Some("a1"), Message::user("u2")),
        SessionEntry::new(
            "c1",
            Some("u2".to_string()),
            EntryKind::Compaction {
                summary: "S1".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: None,
                first_kept_entry_id: None,
            },
        ),
        message_entry("u3", Some("c1"), Message::user("u3")),
        SessionEntry::new(
            "c2",
            Some("u3".to_string()),
            EntryKind::Compaction {
                summary: "S2".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("u3".to_string()),
            },
        ),
    ];
    let s = session(entries, Some("c2"));
    assert_eq!(
        s.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nS2"),
            Message::user("u3"),
        ]
    );
}

#[test]
fn content_block_hint_and_custom_entries_round_trip_projection() {
    let entries = vec![message_entry(
        "u1",
        None,
        Message::new(
            loom_core::Role::User,
            vec![
                ContentBlock::text("q"),
                ContentBlock::hint("try compacting"),
                ContentBlock::custom("acme", json!({"x": 1})),
            ],
        ),
    )];
    let s = session(entries, Some("u1"));
    assert_eq!(s.project().unwrap().len(), 1);
}

#[test]
fn project_messages_accepts_any_order_but_rejects_detached_entries() {
    let entries = vec![
        message_entry("u1", None, Message::user("a")),
        message_entry("a1", Some("u1"), Message::assistant_text("b")),
    ];
    let reversed: Vec<&SessionEntry> = entries.iter().rev().collect();
    assert_eq!(
        project_messages(&reversed).unwrap(),
        vec![Message::user("a"), Message::assistant_text("b")]
    );

    let mut detached = entries.clone();
    detached.push(message_entry("x1", Some("missing"), Message::user("stray")));
    let refs: Vec<&SessionEntry> = detached.iter().collect();
    let err = project_messages(&refs).unwrap_err();
    assert!(
        matches!(
            err,
            LoomError {
                kind: ErrorKind::Session,
                ..
            }
        ),
        "unexpected: {err:?}"
    );

    let mut two_chains = entries.clone();
    two_chains.push(message_entry("z1", None, Message::user("other root")));
    let refs: Vec<&SessionEntry> = two_chains.iter().collect();
    let err = project_messages(&refs).unwrap_err();
    assert!(
        matches!(
            err,
            LoomError {
                kind: ErrorKind::Session,
                ..
            }
        ),
        "unexpected: {err:?}"
    );
}
