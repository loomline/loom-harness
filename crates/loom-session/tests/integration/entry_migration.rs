use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{
    ErrorKind, InteractionResolution, Message, PendingInteraction, PromptSection, Usage,
};
use loom_session::{
    CURRENT_SCHEMA_VERSION, EntryKind, FileSessionStore, ParsedLine, Session, SessionEntry,
    SessionStore, migrate_entry, parse_entry_line, parse_entry_line_at,
};
use serde_json::json;

fn parse_entry(line: &str) -> SessionEntry {
    match parse_entry_line(line).unwrap() {
        ParsedLine::Entry(entry) => entry,
        other => panic!("expected entry, got {other:?}"),
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-v2-entries-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn branch_summary_and_usage_exact_wire_format() {
    let summary_plain = SessionEntry::new(
        "b1",
        None,
        EntryKind::BranchSummary {
            summary: "did work".to_string(),
            from_leaf: None,
        },
    );
    assert_eq!(
        serde_json::to_string(&summary_plain).unwrap(),
        r#"{"id":"b1","v":2,"type":"branch_summary","summary":"did work"}"#
    );

    let summary_from_leaf = SessionEntry::new(
        "b2",
        Some("e2".to_string()),
        EntryKind::BranchSummary {
            summary: "did work".to_string(),
            from_leaf: Some("e1".to_string()),
        },
    );
    assert_eq!(
        serde_json::to_string(&summary_from_leaf).unwrap(),
        r#"{"id":"b2","parentId":"e2","v":2,"type":"branch_summary","summary":"did work","from_leaf":"e1"}"#
    );

    let usage_plain = SessionEntry::new(
        "g1",
        Some("b2".to_string()),
        EntryKind::Usage {
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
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
    );
    assert_eq!(
        serde_json::to_string(&usage_plain).unwrap(),
        r#"{"id":"g1","parentId":"b2","v":2,"type":"usage","usage":{"input_tokens":10,"output_tokens":5}}"#
    );

    let usage_model = SessionEntry::new(
        "g2",
        None,
        EntryKind::Usage {
            usage: Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_input_tokens: Some(3),
                cache_creation_input_tokens: Some(4),
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            },
            model: Some("claude".to_string()),
            origin: loom_session::UsageOrigin::Main,
        },
    );
    assert_eq!(
        serde_json::to_string(&usage_model).unwrap(),
        r#"{"id":"g2","v":2,"type":"usage","usage":{"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4},"model":"claude"}"#
    );
}

#[test]
fn prompt_snapshot_entry_exact_wire_and_round_trip() {
    let first = SessionEntry::new(
        "p1",
        None,
        EntryKind::PromptSnapshot {
            prompt: "P".to_string(),
            sections: vec![PromptSection::new("core", "Core", "body")],
            tools: vec!["read".to_string()],
            changed_sections: None,
            tools_changed: false,
        },
    );
    let json = serde_json::to_string(&first).unwrap();
    assert_eq!(
        json,
        r#"{"id":"p1","v":2,"type":"prompt_snapshot","prompt":"P","sections":[{"id":"core","title":"Core","body":"body"}],"tools":["read"],"tools_changed":false}"#
    );
    assert_eq!(parse_entry(&json), first);

    let later = SessionEntry::new(
        "p2",
        Some("p1".to_string()),
        EntryKind::PromptSnapshot {
            prompt: "P2".to_string(),
            sections: vec![PromptSection::new("core", "Core", "body2")],
            tools: vec!["read".to_string(), "write".to_string()],
            changed_sections: Some(vec!["core".to_string()]),
            tools_changed: true,
        },
    );
    let json = serde_json::to_string(&later).unwrap();
    assert_eq!(
        json,
        r#"{"id":"p2","parentId":"p1","v":2,"type":"prompt_snapshot","prompt":"P2","sections":[{"id":"core","title":"Core","body":"body2"}],"tools":["read","write"],"changed_sections":["core"],"tools_changed":true}"#
    );
    assert_eq!(parse_entry(&json), later);
}

#[test]
fn prompt_snapshot_serde_defaults_optional_fields() {
    let entry = parse_entry(r#"{"id":"p1","v":2,"type":"prompt_snapshot","prompt":"P"}"#);
    assert_eq!(
        entry.kind,
        EntryKind::PromptSnapshot {
            prompt: "P".to_string(),
            sections: vec![],
            tools: vec![],
            changed_sections: None,
            tools_changed: false,
        }
    );
}

#[test]
fn pending_interaction_and_resolutions_exact_wire_and_round_trip() {
    let pending = SessionEntry::new(
        "i1",
        None,
        EntryKind::PendingInteraction {
            interaction: PendingInteraction::tool_approval(
                "int-1",
                "call-1",
                "bash",
                json!({"cmd": "ls"}),
                Some("danger".to_string()),
            ),
        },
    );
    let json = serde_json::to_string(&pending).unwrap();
    assert_eq!(
        json,
        r#"{"id":"i1","v":2,"type":"pending_interaction","interaction":{"id":"int-1","kind":{"type":"tool_approval","call_id":"call-1","tool_name":"bash","arguments":{"cmd":"ls"},"reason":"danger"}}}"#
    );
    assert_eq!(parse_entry(&json), pending);

    let pending_input = SessionEntry::new(
        "i2",
        Some("i1".to_string()),
        EntryKind::PendingInteraction {
            interaction: PendingInteraction::user_input("int-2", "which file?"),
        },
    );
    let json = serde_json::to_string(&pending_input).unwrap();
    assert_eq!(
        json,
        r#"{"id":"i2","parentId":"i1","v":2,"type":"pending_interaction","interaction":{"id":"int-2","kind":{"type":"user_input","prompt":"which file?"}}}"#
    );
    assert_eq!(parse_entry(&json), pending_input);

    let cases = vec![
        (
            InteractionResolution::approved(),
            r#"{"id":"r1","parentId":"i2","v":2,"type":"interaction_resolved","interaction_id":"int-1","resolution":{"type":"approved"}}"#,
        ),
        (
            InteractionResolution::denied(Some("no".to_string())),
            r#"{"id":"r1","parentId":"i2","v":2,"type":"interaction_resolved","interaction_id":"int-1","resolution":{"type":"denied","reason":"no"}}"#,
        ),
        (
            InteractionResolution::denied(None),
            r#"{"id":"r1","parentId":"i2","v":2,"type":"interaction_resolved","interaction_id":"int-1","resolution":{"type":"denied"}}"#,
        ),
        (
            InteractionResolution::answered("yes"),
            r#"{"id":"r1","parentId":"i2","v":2,"type":"interaction_resolved","interaction_id":"int-1","resolution":{"type":"answered","answer":"yes"}}"#,
        ),
    ];
    for (resolution, expected) in cases {
        let entry = SessionEntry::new(
            "r1",
            Some("i2".to_string()),
            EntryKind::InteractionResolved {
                interaction_id: "int-1".to_string(),
                resolution,
            },
        );
        assert_eq!(serde_json::to_string(&entry).unwrap(), expected);
        assert_eq!(parse_entry(expected), entry);
    }
}

#[test]
fn custom_namespace_and_compaction_first_kept_wire_format() {
    let custom = SessionEntry::new(
        "x1",
        None,
        EntryKind::Custom {
            data: json!({"k": 1}),
            namespace: Some("acme".to_string()),
        },
    );
    let json = serde_json::to_string(&custom).unwrap();
    assert_eq!(
        json,
        r#"{"id":"x1","v":2,"type":"custom","data":{"k":1},"namespace":"acme"}"#
    );
    assert_eq!(parse_entry(&json), custom);

    let compaction = SessionEntry::new(
        "c1",
        Some("u3".to_string()),
        EntryKind::Compaction {
            summary: "s".to_string(),
            replaces_up_to: "u1".to_string(),
            tokens_before: Some(7),
            first_kept_entry_id: Some("u2".to_string()),
        },
    );
    let json = serde_json::to_string(&compaction).unwrap();
    assert_eq!(
        json,
        r#"{"id":"c1","parentId":"u3","v":2,"type":"compaction","summary":"s","replaces_up_to":"u1","tokens_before":7,"first_kept_entry_id":"u2"}"#
    );
    assert_eq!(parse_entry(&json), compaction);

    let legacy_custom = parse_entry(r#"{"id":"x2","v":2,"type":"custom","data":{"k":1}}"#);
    assert_eq!(
        legacy_custom.kind,
        EntryKind::Custom {
            data: json!({"k": 1}),
            namespace: None,
        }
    );
    let legacy_compaction =
        parse_entry(r#"{"id":"c2","type":"compaction","summary":"s","replaces_up_to":"u1"}"#);
    assert_eq!(
        legacy_compaction.kind,
        EntryKind::Compaction {
            summary: "s".to_string(),
            replaces_up_to: "u1".to_string(),
            tokens_before: None,
            first_kept_entry_id: None,
        }
    );
}

#[test]
fn v1_system_message_migrates_to_prompt_snapshot() {
    let line = r#"{"id":"s0","type":"message","message":{"role":"system","content":[{"type":"text","text":"line one"},{"type":"text","text":"line two"}]}}"#;
    let expected_kind = EntryKind::PromptSnapshot {
        prompt: "line one\nline two".to_string(),
        sections: vec![PromptSection::new(
            "legacy-system",
            "System",
            "line one\nline two",
        )],
        tools: vec![],
        changed_sections: None,
        tools_changed: false,
    };

    let entry = parse_entry(line);
    assert_eq!(entry.schema_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(entry.schema_version, 2);
    assert_eq!(entry.id, "s0");
    assert_eq!(entry.parent_id, None);
    assert_eq!(entry.kind, expected_kind);

    match parse_entry_line_at(line, 3).unwrap() {
        ParsedLine::Entry(at_entry) => assert_eq!(at_entry, entry),
        other => panic!("expected entry, got {other:?}"),
    }

    // An explicit `v: 1` migrates the same way.
    let explicit_v1 = line.replace(r#""type""#, r#""v":1,"type""#);
    assert_eq!(parse_entry(&explicit_v1), entry);

    // The migrated entry serializes at v2.
    assert!(entry.to_json_line().contains(r#""v":2"#));
    assert!(entry.to_json_line().contains(r#""type":"prompt_snapshot""#));
}

#[test]
fn v1_system_message_with_no_text_blocks_migrates_to_empty_prompt() {
    let entry =
        parse_entry(r#"{"id":"s0","type":"message","message":{"role":"system","content":[]}}"#);
    assert_eq!(
        entry.kind,
        EntryKind::PromptSnapshot {
            prompt: String::new(),
            sections: vec![PromptSection::new("legacy-system", "System", "")],
            tools: vec![],
            changed_sections: None,
            tools_changed: false,
        }
    );
}

#[test]
fn v1_non_system_entries_are_kept_and_bumped_to_v2() {
    let user_line = r#"{"id":"u1","type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#;
    let entry = parse_entry(user_line);
    assert_eq!(entry.schema_version, 2);
    assert_eq!(
        entry.kind,
        EntryKind::Message {
            message: Message::user("hi"),
        }
    );

    let model_line = r#"{"id":"m1","type":"model_change","model":"claude"}"#;
    let entry = parse_entry(model_line);
    assert_eq!(entry.schema_version, 2);
    assert_eq!(
        entry.kind,
        EntryKind::ModelChange {
            model: "claude".to_string(),
            provider: None,
        }
    );
}

#[test]
fn migrate_entry_unit_behavior() {
    let current = SessionEntry::new(
        "e1",
        None,
        EntryKind::Message {
            message: Message::user("hello"),
        },
    );
    assert_eq!(migrate_entry(current.clone()).unwrap(), current);

    // Entries from a newer schema are rejected rather than misinterpreted.
    let mut future = current.clone();
    future.schema_version = CURRENT_SCHEMA_VERSION + 5;
    let err = migrate_entry(future).unwrap_err();
    assert!(
        err.kind == ErrorKind::Session
            && err.message.contains("unsupported session schema version"),
        "unexpected error: {err:?}"
    );

    // A v1 non-system message keeps its kind and gains v2.
    let mut v1_user = current.clone();
    v1_user.schema_version = 1;
    let migrated = migrate_entry(v1_user).unwrap();
    assert_eq!(migrated.schema_version, 2);
    assert_eq!(migrated.kind, current.kind);

    // A root v1 system message becomes a legacy prompt snapshot.
    let mut v1_system = SessionEntry::new(
        "s1",
        None,
        EntryKind::Message {
            message: Message::system("sys prompt"),
        },
    );
    v1_system.schema_version = 1;
    let migrated = migrate_entry(v1_system).unwrap();
    assert_eq!(migrated.id, "s1");
    assert_eq!(migrated.schema_version, 2);
    assert_eq!(
        migrated.kind,
        EntryKind::PromptSnapshot {
            prompt: "sys prompt".to_string(),
            sections: vec![PromptSection::new("legacy-system", "System", "sys prompt")],
            tools: vec![],
            changed_sections: None,
            tools_changed: false,
        }
    );

    // A mid-transcript v1 system reminder stays model-visible and must not
    // become the session's latest prompt snapshot.
    let mut v1_reminder = SessionEntry::new(
        "s2",
        Some("u1".to_string()),
        EntryKind::Message {
            message: Message::system("reminder"),
        },
    );
    v1_reminder.schema_version = 1;
    let migrated = migrate_entry(v1_reminder).unwrap();
    assert_eq!(migrated.schema_version, 2);
    assert_eq!(
        migrated.kind,
        EntryKind::Message {
            message: Message::user("[legacy system]\nreminder"),
        }
    );
}

#[test]
fn migration_preserves_mid_transcript_reminders_without_masking_prompt() {
    let root = parse_entry(
        r#"{"id":"s0","type":"message","message":{"role":"system","content":[{"type":"text","text":"root prompt"}]}}"#,
    );
    let user = parse_entry(
        r#"{"id":"u1","parentId":"s0","type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
    );
    let reminder = parse_entry(
        r#"{"id":"s1","parentId":"u1","type":"message","message":{"role":"system","content":[{"type":"text","text":"reminder"}]}}"#,
    );
    let assistant = parse_entry(
        r#"{"id":"a1","parentId":"s1","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
    );
    let session = Session::from_entries(
        "s",
        vec![root, user, reminder, assistant],
        Some("a1".to_string()),
    );
    assert!(matches!(
        session.entries[0].kind,
        EntryKind::PromptSnapshot { .. }
    ));
    let snapshot = loom_session::latest_prompt_snapshot(&session)
        .unwrap()
        .expect("root prompt snapshot");
    assert_eq!(snapshot.prompt, "root prompt");
    let projected = session.project().unwrap();
    assert_eq!(
        projected,
        vec![
            Message::user("hi"),
            Message::user("[legacy system]\nreminder"),
            Message::assistant_text("ok"),
        ]
    );
}

#[test]
fn parse_rejects_newer_schema_version() {
    let line = r#"{"id":"e1","v":999,"type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#;
    let err = parse_entry_line(line).unwrap_err();
    assert!(
        err.kind == ErrorKind::Session
            && err.message.contains("unsupported session schema version"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn store_load_migrates_v1_entries_in_memory() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    fs::create_dir_all(store.root()).unwrap();
    let lines = [
        r#"{"id":"s0","type":"message","message":{"role":"system","content":[{"type":"text","text":"legacy"}]}}"#,
        r#"{"id":"u1","parentId":"s0","type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        r#"{"type":"leaf","leafId":"u1"}"#,
    ];
    let bare = lines.join("\n") + "\n";
    let converted = loom_session::convert_bare_jsonl_to_committed("legacy", &bare).unwrap();
    fs::write(store.session_path("legacy"), converted).unwrap();

    let loaded = store.load("legacy").unwrap();
    assert_eq!(loaded.entries.len(), 2);
    assert!(
        loaded
            .entries
            .iter()
            .all(|entry| entry.schema_version == CURRENT_SCHEMA_VERSION)
    );
    assert!(matches!(
        loaded.entries[0].kind,
        EntryKind::PromptSnapshot { .. }
    ));
    assert_eq!(loaded.project().unwrap(), vec![Message::user("hi")]);
}
