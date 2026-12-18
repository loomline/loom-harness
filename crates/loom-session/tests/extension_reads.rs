use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{ContextTrust, ErrorKind, Message};
use loom_session::{
    EntryKind, ExtensionInputVisibility, ExtensionReadEntry, ExtensionStateLevel,
    ExtensionStateSnapshot, ExtensionStateStatus, FileSessionStore, Session, SessionEntry,
    SessionStore, extension_namespace, extension_states, find_extension_input,
    parse_extension_namespace, read_extension_entries,
};
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-extension-test-{}-{}",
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

fn message_entry(id: &str, parent: Option<&str>, message: Message) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Message { message },
    )
}

fn custom_entry(
    id: &str,
    parent: Option<&str>,
    namespace: Option<&str>,
    data: serde_json::Value,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Custom {
            data,
            namespace: namespace.map(str::to_string),
        },
    )
}

fn state_entry(
    id: &str,
    parent: Option<&str>,
    extension: &str,
    key: &str,
    value: serde_json::Value,
    status: Option<ExtensionStateStatus>,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::ExtensionState {
            extension: extension.to_string(),
            key: key.to_string(),
            value,
            status,
        },
    )
}

fn input_kind(
    extension: &str,
    source: &str,
    trigger: &str,
    visibility: ExtensionInputVisibility,
    idempotency_key: &str,
    message: Message,
) -> EntryKind {
    EntryKind::ExtensionInput {
        extension: extension.to_string(),
        source: source.to_string(),
        trigger: trigger.to_string(),
        visibility,
        idempotency_key: idempotency_key.to_string(),
        message,
    }
}

fn session(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session {
        id: "s".to_string(),
        entries,
        leaf: leaf.map(str::to_string),
    }
}

fn status(text: &str, level: ExtensionStateLevel) -> Option<ExtensionStateStatus> {
    Some(ExtensionStateStatus {
        text: text.to_string(),
        level,
    })
}

#[test]
fn extension_namespace_roundtrip_and_parse_rules() {
    assert_eq!(
        extension_namespace("loom-goal", "verification"),
        "extension:loom-goal:verification"
    );
    let encoded = extension_namespace("alpha", "notes");
    assert_eq!(
        parse_extension_namespace(&encoded),
        Some(("alpha", "notes"))
    );
    assert_eq!(
        parse_extension_namespace("extension:alpha:a:b"),
        Some(("alpha", "a:b"))
    );
    assert_eq!(parse_extension_namespace("alpha:notes"), None);
    assert_eq!(parse_extension_namespace("extensions:alpha:notes"), None);
    assert_eq!(parse_extension_namespace("extension:alpha"), None);
    assert_eq!(parse_extension_namespace("extension::notes"), None);
    assert_eq!(parse_extension_namespace("extension:alpha:"), None);
    assert_eq!(parse_extension_namespace("extension:"), None);
    assert_eq!(parse_extension_namespace(""), None);
}

#[test]
fn extension_states_fold_latest_per_key_and_sort_deterministically() {
    let entries = vec![
        message_entry("e1", None, Message::user("q")),
        state_entry("e2", Some("e1"), "beta", "z", json!(1), None),
        state_entry(
            "e3",
            Some("e2"),
            "alpha",
            "b",
            json!(2),
            status("ok", ExtensionStateLevel::Info),
        ),
        state_entry("e4", Some("e3"), "alpha", "a", json!(3), None),
        state_entry(
            "e5",
            Some("e4"),
            "beta",
            "z",
            json!(4),
            status("warn", ExtensionStateLevel::Warning),
        ),
        state_entry("e6", Some("e5"), "alpha", "b", json!(5), None),
    ];
    let s = session(entries, Some("e6"));
    assert_eq!(
        extension_states(&s).unwrap(),
        vec![
            ExtensionStateSnapshot {
                extension: "alpha".to_string(),
                key: "a".to_string(),
                revision: 4,
                value: json!(3),
                status: None,
            },
            ExtensionStateSnapshot {
                extension: "alpha".to_string(),
                key: "b".to_string(),
                revision: 6,
                value: json!(5),
                status: None,
            },
            ExtensionStateSnapshot {
                extension: "beta".to_string(),
                key: "z".to_string(),
                revision: 5,
                value: json!(4),
                status: status("warn", ExtensionStateLevel::Warning),
            },
        ]
    );

    // Revisions follow active-path log order, not sorted output order.
    let revisions: Vec<u64> = extension_states(&s)
        .unwrap()
        .into_iter()
        .map(|snapshot| snapshot.revision)
        .collect();
    assert_eq!(revisions, vec![4, 6, 5]);

    let empty = session(Vec::new(), None);
    assert_eq!(extension_states(&empty).unwrap(), Vec::new());
    assert_eq!(
        read_extension_entries(&empty, "alpha", None, None).unwrap(),
        Vec::new()
    );
    assert_eq!(find_extension_input(&empty, "alpha", "k").unwrap(), None);
}

#[test]
fn read_extension_entries_filters_by_owner_namespace_and_keeps_state() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        custom_entry(
            "c_alpha",
            Some("u1"),
            Some("extension:alpha:notes"),
            json!({"n": 1}),
        ),
        custom_entry(
            "c_beta",
            Some("c_alpha"),
            Some("extension:beta:notes"),
            json!({"n": 2}),
        ),
        custom_entry(
            "c_events",
            Some("c_beta"),
            Some("extension:alpha:events"),
            json!({"n": 3}),
        ),
        custom_entry("c_raw", Some("c_events"), Some("plain"), json!({})),
        custom_entry("c_none", Some("c_raw"), None, json!({})),
        state_entry("s_alpha", Some("c_none"), "alpha", "k", json!(true), None),
        state_entry(
            "s_beta",
            Some("s_alpha"),
            "beta",
            "k",
            json!(false),
            status("down", ExtensionStateLevel::Error),
        ),
    ];
    let s = session(entries, Some("s_beta"));

    assert_eq!(
        read_extension_entries(&s, "alpha", None, None).unwrap(),
        vec![
            ExtensionReadEntry::Custom {
                entry_id: "c_alpha".to_string(),
                namespace: "notes".to_string(),
                data: json!({"n": 1}),
            },
            ExtensionReadEntry::Custom {
                entry_id: "c_events".to_string(),
                namespace: "events".to_string(),
                data: json!({"n": 3}),
            },
            ExtensionReadEntry::State {
                entry_id: "s_alpha".to_string(),
                key: "k".to_string(),
                revision: 7,
                value: json!(true),
                status: None,
            },
        ]
    );

    // Namespace filter applies only to custom entries; extension state is
    // always included for the owner.
    assert_eq!(
        read_extension_entries(&s, "alpha", Some("notes"), None).unwrap(),
        vec![
            ExtensionReadEntry::Custom {
                entry_id: "c_alpha".to_string(),
                namespace: "notes".to_string(),
                data: json!({"n": 1}),
            },
            ExtensionReadEntry::State {
                entry_id: "s_alpha".to_string(),
                key: "k".to_string(),
                revision: 7,
                value: json!(true),
                status: None,
            },
        ]
    );
    assert_eq!(
        read_extension_entries(&s, "alpha", Some("events"), None).unwrap(),
        vec![
            ExtensionReadEntry::Custom {
                entry_id: "c_events".to_string(),
                namespace: "events".to_string(),
                data: json!({"n": 3}),
            },
            ExtensionReadEntry::State {
                entry_id: "s_alpha".to_string(),
                key: "k".to_string(),
                revision: 7,
                value: json!(true),
                status: None,
            },
        ]
    );
    assert_eq!(
        read_extension_entries(&s, "alpha", Some("missing"), None).unwrap(),
        vec![ExtensionReadEntry::State {
            entry_id: "s_alpha".to_string(),
            key: "k".to_string(),
            revision: 7,
            value: json!(true),
            status: None,
        }]
    );

    assert_eq!(
        read_extension_entries(&s, "beta", None, None).unwrap(),
        vec![
            ExtensionReadEntry::Custom {
                entry_id: "c_beta".to_string(),
                namespace: "notes".to_string(),
                data: json!({"n": 2}),
            },
            ExtensionReadEntry::State {
                entry_id: "s_beta".to_string(),
                key: "k".to_string(),
                revision: 8,
                value: json!(false),
                status: status("down", ExtensionStateLevel::Error),
            },
        ]
    );
    assert_eq!(
        read_extension_entries(&s, "gamma", None, None).unwrap(),
        Vec::new()
    );
}

#[test]
fn read_extension_entries_after_is_incremental_and_validates_active_path() {
    let entries = vec![
        message_entry("p1", None, Message::user("q")),
        custom_entry(
            "p2",
            Some("p1"),
            Some("extension:alpha:notes"),
            json!({"n": 1}),
        ),
        custom_entry(
            "p3",
            Some("p2"),
            Some("extension:beta:notes"),
            json!({"n": 2}),
        ),
        state_entry("p4", Some("p3"), "alpha", "k1", json!(1), None),
        custom_entry(
            "p5",
            Some("p4"),
            Some("extension:alpha:notes"),
            json!({"n": 3}),
        ),
        state_entry("p6", Some("p5"), "alpha", "k2", json!(2), None),
        // Sibling entry that exists in the log but is not on the active path.
        custom_entry(
            "off_path",
            Some("p2"),
            Some("extension:alpha:notes"),
            json!({"n": 9}),
        ),
    ];
    let s = session(entries, Some("p6"));

    let all = read_extension_entries(&s, "alpha", None, None).unwrap();
    assert_eq!(all.len(), 4);

    let after_p2 = read_extension_entries(&s, "alpha", None, Some("p2")).unwrap();
    assert_eq!(
        after_p2,
        vec![
            ExtensionReadEntry::State {
                entry_id: "p4".to_string(),
                key: "k1".to_string(),
                revision: 4,
                value: json!(1),
                status: None,
            },
            ExtensionReadEntry::Custom {
                entry_id: "p5".to_string(),
                namespace: "notes".to_string(),
                data: json!({"n": 3}),
            },
            ExtensionReadEntry::State {
                entry_id: "p6".to_string(),
                key: "k2".to_string(),
                revision: 6,
                value: json!(2),
                status: None,
            },
        ]
    );

    // `after` may name another extension's entry on the active path.
    let after_p3 = read_extension_entries(&s, "alpha", None, Some("p3")).unwrap();
    assert_eq!(after_p3, after_p2);

    let after_p5 = read_extension_entries(&s, "alpha", None, Some("p5")).unwrap();
    assert_eq!(
        after_p5,
        vec![ExtensionReadEntry::State {
            entry_id: "p6".to_string(),
            key: "k2".to_string(),
            revision: 6,
            value: json!(2),
            status: None,
        }]
    );
    assert_eq!(
        read_extension_entries(&s, "alpha", None, Some("p6")).unwrap(),
        Vec::new()
    );

    let unknown = read_extension_entries(&s, "alpha", None, Some("ghost")).unwrap_err();
    assert_eq!(unknown.kind, ErrorKind::InvalidRequest);
    assert!(unknown.message.contains("after"), "{}", unknown.message);

    let off_path = read_extension_entries(&s, "alpha", None, Some("off_path")).unwrap_err();
    assert_eq!(off_path.kind, ErrorKind::InvalidRequest);
}

struct BranchFixture {
    _dir: TempDir,
    store: FileSessionStore,
    id: String,
    u1_id: String,
    s1_id: String,
    i1_id: String,
    s2_id: String,
}

fn branch_fixture() -> BranchFixture {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let u1 = store
        .append(
            &created.id,
            EntryKind::Message {
                message: Message::user("q"),
            },
        )
        .unwrap();
    let s1 = store
        .append(
            &created.id,
            state_entry("tmp", None, "alpha", "goal", json!({"v": 1}), None).kind,
        )
        .unwrap();
    let i1 = store
        .append(
            &created.id,
            input_kind(
                "alpha",
                "",
                "user_request",
                ExtensionInputVisibility::User,
                "key-1",
                Message::user("start goal"),
            ),
        )
        .unwrap();
    let s2 = store
        .append(
            &created.id,
            state_entry(
                "tmp",
                None,
                "alpha",
                "goal",
                json!({"v": 2}),
                status("updated", ExtensionStateLevel::Info),
            )
            .kind,
        )
        .unwrap();
    BranchFixture {
        _dir: dir,
        store,
        id: created.id,
        u1_id: u1.id,
        s1_id: s1.id,
        i1_id: i1.id,
        s2_id: s2.id,
    }
}

#[test]
fn extension_state_and_input_survive_fork_with_branch_scoped_reads() {
    let fixture = branch_fixture();

    let main = fixture.store.load(&fixture.id).unwrap();
    assert_eq!(
        extension_states(&main).unwrap(),
        vec![ExtensionStateSnapshot {
            extension: "alpha".to_string(),
            key: "goal".to_string(),
            revision: 4,
            value: json!({"v": 2}),
            status: status("updated", ExtensionStateLevel::Info),
        }]
    );

    // Fork before the second state entry: ancestry is copied, later state on
    // the main branch is not visible.
    fixture.store.fork(&fixture.id, &fixture.i1_id).unwrap();
    let forked = fixture.store.load(&fixture.id).unwrap();
    assert_eq!(forked.leaf.as_deref(), Some(fixture.i1_id.as_str()));
    assert_eq!(
        extension_states(&forked).unwrap(),
        vec![ExtensionStateSnapshot {
            extension: "alpha".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"v": 1}),
            status: None,
        }]
    );
    let input = find_extension_input(&forked, "alpha", "key-1")
        .unwrap()
        .expect("forked ancestry keeps extension input");
    assert_eq!(input.id, fixture.i1_id);
    assert_eq!(input.parent_id.as_deref(), Some(fixture.s1_id.as_str()));
    assert_eq!(
        forked.project_client().unwrap(),
        vec![
            Message::user("q"),
            Message::user("start goal").with_provenance(loom_core::MessageProvenance {
                source: "extension:alpha".to_string(),
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            }),
        ]
    );

    // Write state and input only on the forked branch.
    let s3 = fixture
        .store
        .append(
            &fixture.id,
            state_entry(
                "tmp",
                None,
                "alpha",
                "goal",
                json!({"v": 3}),
                status("forked", ExtensionStateLevel::Success),
            )
            .kind,
        )
        .unwrap();
    let i2 = fixture
        .store
        .append(
            &fixture.id,
            input_kind(
                "alpha",
                "",
                "user_request",
                ExtensionInputVisibility::ModelOnly,
                "key-2",
                Message::user("forked input"),
            ),
        )
        .unwrap();
    let forked_after = fixture.store.load(&fixture.id).unwrap();
    assert_eq!(
        extension_states(&forked_after).unwrap(),
        vec![ExtensionStateSnapshot {
            extension: "alpha".to_string(),
            key: "goal".to_string(),
            revision: 4,
            value: json!({"v": 3}),
            status: status("forked", ExtensionStateLevel::Success),
        }]
    );
    assert_eq!(
        read_extension_entries(&forked_after, "alpha", None, None).unwrap(),
        vec![
            ExtensionReadEntry::State {
                entry_id: fixture.s1_id.clone(),
                key: "goal".to_string(),
                revision: 2,
                value: json!({"v": 1}),
                status: None,
            },
            ExtensionReadEntry::State {
                entry_id: s3.id.clone(),
                key: "goal".to_string(),
                revision: 4,
                value: json!({"v": 3}),
                status: status("forked", ExtensionStateLevel::Success),
            },
        ]
    );
    assert_eq!(
        find_extension_input(&forked_after, "alpha", "key-2")
            .unwrap()
            .map(|entry| entry.id.clone()),
        Some(i2.id.clone())
    );
    // Model projection keeps the model-only input; client projection filters it.
    assert_eq!(
        forked_after.project().unwrap()[2]
            .provenance
            .as_ref()
            .unwrap()
            .source,
        "extension:alpha"
    );
    assert_eq!(
        forked_after.project().unwrap()[2]
            .provenance
            .as_ref()
            .unwrap()
            .trust,
        ContextTrust::Untrusted
    );
    assert_eq!(forked_after.project_client().unwrap().len(), 2);

    // Switching back to the original branch sees only that branch's entries.
    fixture.store.fork(&fixture.id, &fixture.s2_id).unwrap();
    let original = fixture.store.load(&fixture.id).unwrap();
    assert_eq!(
        extension_states(&original).unwrap(),
        vec![ExtensionStateSnapshot {
            extension: "alpha".to_string(),
            key: "goal".to_string(),
            revision: 4,
            value: json!({"v": 2}),
            status: status("updated", ExtensionStateLevel::Info),
        }]
    );
    assert_eq!(
        read_extension_entries(&original, "alpha", None, None).unwrap(),
        vec![
            ExtensionReadEntry::State {
                entry_id: fixture.s1_id.clone(),
                key: "goal".to_string(),
                revision: 2,
                value: json!({"v": 1}),
                status: None,
            },
            ExtensionReadEntry::State {
                entry_id: fixture.s2_id.clone(),
                key: "goal".to_string(),
                revision: 4,
                value: json!({"v": 2}),
                status: status("updated", ExtensionStateLevel::Info),
            },
        ]
    );
    assert_eq!(
        find_extension_input(&original, "alpha", "key-2").unwrap(),
        None
    );
    assert_eq!(
        find_extension_input(&original, "alpha", "key-1")
            .unwrap()
            .map(|entry| entry.id.clone()),
        Some(fixture.i1_id.clone())
    );
    assert!(original.get(&s3.id).is_some());
    assert!(original.get(&i2.id).is_some());
    let _ = fixture.u1_id;
}

#[test]
fn extension_state_survives_compaction_boundary_reads() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        state_entry(
            "s1",
            Some("u1"),
            "alpha",
            "goal",
            json!({"status": "active"}),
            status("active", ExtensionStateLevel::Info),
        ),
        message_entry("a1", Some("s1"), Message::assistant_text("a1")),
        SessionEntry::new(
            "c1",
            Some("a1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("a1".to_string()),
            },
        ),
        message_entry("u2", Some("c1"), Message::user("q2")),
        SessionEntry::new(
            "i1",
            Some("u2".to_string()),
            input_kind(
                "alpha",
                "",
                "auto_continue",
                ExtensionInputVisibility::ModelOnly,
                "key-1",
                Message::user("continue"),
            ),
        ),
        message_entry("a2", Some("i1"), Message::assistant_text("a2")),
    ];
    let s = session(entries, Some("a2"));

    let model = s.project().unwrap();
    assert_eq!(model.len(), 5);
    assert_eq!(model[0], Message::user("[compaction summary]\nS"));
    assert_eq!(model[1], Message::assistant_text("a1"));
    assert_eq!(model[2], Message::user("q2"));
    assert_eq!(model[3].content, Message::user("continue").content);
    assert_eq!(
        model[3].provenance.as_ref().unwrap().kind,
        "extension_input"
    );
    assert_eq!(model[4], Message::assistant_text("a2"));

    let client = s.project_client().unwrap();
    assert_eq!(
        client,
        vec![
            Message::user("[compaction summary]\nS"),
            Message::assistant_text("a1"),
            Message::user("q2"),
            Message::assistant_text("a2"),
        ]
    );

    // State entry precedes the compaction boundary in the log yet must remain
    // readable on the active branch.
    assert_eq!(
        extension_states(&s).unwrap(),
        vec![ExtensionStateSnapshot {
            extension: "alpha".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"status": "active"}),
            status: status("active", ExtensionStateLevel::Info),
        }]
    );
    assert_eq!(
        read_extension_entries(&s, "alpha", None, None).unwrap(),
        vec![ExtensionReadEntry::State {
            entry_id: "s1".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"status": "active"}),
            status: status("active", ExtensionStateLevel::Info),
        }]
    );
}

#[test]
fn find_extension_input_matches_extension_and_key_and_returns_latest() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        SessionEntry::new(
            "i1",
            Some("u1".to_string()),
            input_kind(
                "alpha",
                "",
                "t1",
                ExtensionInputVisibility::User,
                "key",
                Message::user("first"),
            ),
        ),
        SessionEntry::new(
            "i2",
            Some("i1".to_string()),
            input_kind(
                "beta",
                "",
                "t2",
                ExtensionInputVisibility::User,
                "key",
                Message::user("other extension"),
            ),
        ),
        SessionEntry::new(
            "i3",
            Some("i2".to_string()),
            input_kind(
                "alpha",
                "",
                "t3",
                ExtensionInputVisibility::ModelOnly,
                "key",
                Message::user("second"),
            ),
        ),
        SessionEntry::new(
            "i4",
            Some("i3".to_string()),
            input_kind(
                "alpha",
                "",
                "t4",
                ExtensionInputVisibility::User,
                "other-key",
                Message::user("other key"),
            ),
        ),
    ];
    let s = session(entries, Some("i4"));
    assert_eq!(
        find_extension_input(&s, "alpha", "key")
            .unwrap()
            .map(|entry| entry.id.clone()),
        Some("i3".to_string())
    );
    assert_eq!(
        find_extension_input(&s, "alpha", "other-key")
            .unwrap()
            .map(|entry| entry.id.clone()),
        Some("i4".to_string())
    );
    assert_eq!(
        find_extension_input(&s, "beta", "key")
            .unwrap()
            .map(|entry| entry.id.clone()),
        Some("i2".to_string())
    );
    assert_eq!(find_extension_input(&s, "gamma", "key").unwrap(), None);
    assert_eq!(find_extension_input(&s, "alpha", "missing").unwrap(), None);

    // Looking from an earlier active leaf only searches that branch.
    let earlier = session(s.entries.clone(), Some("i1"));
    assert_eq!(
        find_extension_input(&earlier, "alpha", "key")
            .unwrap()
            .map(|entry| entry.id.clone()),
        Some("i1".to_string())
    );
    assert_eq!(
        find_extension_input(&earlier, "alpha", "other-key").unwrap(),
        None
    );
}
