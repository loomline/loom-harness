use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, Message};
use loom_session::{
    EntryKind, FileSessionStore, ParsedLine, SESSION_METADATA_NAMESPACE, Session, SessionBookmark,
    SessionEntry, SessionStore, add_session_label, clear_session_name,
    list_session_metadata_namespaces, parse_entry_line, remove_session_bookmark,
    remove_session_label, remove_session_metadata, session_bookmarks, session_labels,
    session_metadata, session_metadata_value, session_name, session_tree, set_session_bookmark,
    set_session_metadata, set_session_name, switch_leaf,
};
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-metadata-test-{}-{}",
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

fn invalid(err: loom_core::LoomError) -> loom_core::LoomError {
    assert_eq!(err.kind, ErrorKind::InvalidRequest, "{}", err.message);
    err
}

#[test]
fn session_metadata_entry_wire_format_tree_projection_and_roundtrip() {
    let entry = SessionEntry::new(
        "m1",
        Some("u1".to_string()),
        EntryKind::SessionMetadata {
            namespace: "acme".to_string(),
            key: "flag".to_string(),
            value: json!({"on": true}),
        },
    );
    let wire = entry.to_json_line();
    assert_eq!(
        wire,
        r#"{"id":"m1","parentId":"u1","v":2,"type":"session_metadata","namespace":"acme","key":"flag","value":{"on":true}}"#
    );
    match parse_entry_line(&wire).unwrap() {
        ParsedLine::Entry(parsed) => assert_eq!(parsed, entry),
        other => panic!("expected entry, got {other:?}"),
    }

    let tombstone = SessionEntry::new(
        "m2",
        Some("m1".to_string()),
        EntryKind::SessionMetadata {
            namespace: "acme".to_string(),
            key: "flag".to_string(),
            value: serde_json::Value::Null,
        },
    );
    assert_eq!(
        tombstone.to_json_line(),
        r#"{"id":"m2","parentId":"m1","v":2,"type":"session_metadata","namespace":"acme","key":"flag","value":null}"#
    );

    let session = Session {
        id: "s".to_string(),
        entries: vec![
            message_entry("u1", None, Message::user("q")),
            entry.clone(),
            message_entry("a1", Some("m1"), Message::assistant_text("a")),
        ],
        leaf: Some("a1".to_string()),
    };
    assert_eq!(
        session.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
    assert_eq!(
        session.project_client().unwrap(),
        session.project().unwrap()
    );

    let tree = session_tree(&session).unwrap();
    let node = tree.nodes.iter().find(|node| node.id == "m1").unwrap();
    assert_eq!(node.kind, "session_metadata");
    assert_eq!(node.role, None);
    assert_eq!(node.label.as_deref(), Some("session metadata: acme.flag"));
    assert!(node.on_path);
}

#[test]
fn metadata_only_session_projects_to_nothing() {
    let metadata_only = Session {
        id: "s".to_string(),
        entries: vec![SessionEntry::new(
            "m1",
            None,
            EntryKind::SessionMetadata {
                namespace: SESSION_METADATA_NAMESPACE.to_string(),
                key: "name".to_string(),
                value: json!("named"),
            },
        )],
        leaf: Some("m1".to_string()),
    };
    assert!(metadata_only.project().unwrap().is_empty());
    assert!(metadata_only.project_client().unwrap().is_empty());
    assert_eq!(session_name(&metadata_only).as_deref(), Some("named"));
}

#[test]
fn session_name_is_branch_aware_and_tombstoned() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = created.id;
    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q1"),
            },
        )
        .unwrap();
    let a1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("a1"),
            },
        )
        .unwrap();

    let set = set_session_name(&store, &id, "  Main name  ").unwrap();
    assert!(matches!(
        &set.kind,
        EntryKind::SessionMetadata { namespace, key, value }
            if namespace == "session" && key == "name" && value == &json!("Main name")
    ));
    let loaded = store.load(&id).unwrap();
    assert_eq!(session_name(&loaded).as_deref(), Some("Main name"));

    // Overwrite keeps the latest value; trim is applied before storage.
    let renamed = set_session_name(&store, &id, "Renamed").unwrap();
    assert_eq!(
        session_name(&store.load(&id).unwrap()).as_deref(),
        Some("Renamed")
    );

    // Fork back to before any name entry: metadata from the abandoned branch
    // is not visible.
    store.fork(&id, &u1.id).unwrap();
    assert_eq!(session_name(&store.load(&id).unwrap()), None);

    // Name written on the fork applies only to the fork.
    let fork_name = set_session_name(&store, &id, "Fork name").unwrap();
    assert_eq!(
        session_name(&store.load(&id).unwrap()).as_deref(),
        Some("Fork name")
    );
    switch_leaf(&store, &id, &renamed.id).unwrap();
    assert_eq!(
        session_name(&store.load(&id).unwrap()).as_deref(),
        Some("Renamed")
    );

    // Tombstone removes on the active branch.
    clear_session_name(&store, &id).unwrap();
    assert_eq!(session_name(&store.load(&id).unwrap()), None);
    switch_leaf(&store, &id, &u1.id).unwrap();
    assert_eq!(session_name(&store.load(&id).unwrap()), None);
    // The fork branch still has its own name entry despite sharing ancestry.
    switch_leaf(&store, &id, &fork_name.id).unwrap();
    assert_eq!(
        session_name(&store.load(&id).unwrap()).as_deref(),
        Some("Fork name")
    );
    let _ = &a1;

    invalid(set_session_name(&store, &id, "   ").unwrap_err());
    invalid(set_session_name(&store, &id, &"x".repeat(257)).unwrap_err());
    assert!(set_session_name(&store, &id, &"x".repeat(256)).is_ok());
}

#[test]
fn labels_are_sorted_unique_validated_and_branch_aware() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = created.id;
    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q"),
            },
        )
        .unwrap();

    add_session_label(&store, &id, "beta").unwrap();
    add_session_label(&store, &id, "alpha").unwrap();
    add_session_label(&store, &id, "beta").unwrap();
    add_session_label(&store, &id, "  gamma  ").unwrap();
    let session = store.load(&id).unwrap();
    assert_eq!(
        session_labels(&session),
        vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()]
    );

    remove_session_label(&store, &id, "beta").unwrap();
    assert_eq!(
        session_labels(&store.load(&id).unwrap()),
        vec!["alpha".to_string(), "gamma".to_string()]
    );
    // Removing an absent label still tombstones without adding it back.
    remove_session_label(&store, &id, "missing").unwrap();
    assert_eq!(
        session_labels(&store.load(&id).unwrap()),
        vec!["alpha".to_string(), "gamma".to_string()]
    );

    // Fork before the labels: no labels inherit from the abandoned tail.
    store.fork(&id, &u1.id).unwrap();
    assert!(session_labels(&store.load(&id).unwrap()).is_empty());
    add_session_label(&store, &id, "fork").unwrap();
    assert_eq!(
        session_labels(&store.load(&id).unwrap()),
        vec!["fork".to_string()]
    );

    for bad in ["", "   ", "with\nnewline", &"x".repeat(65)] {
        invalid(add_session_label(&store, &id, bad).unwrap_err());
        invalid(remove_session_label(&store, &id, bad).unwrap_err());
    }
    assert!(add_session_label(&store, &id, &"x".repeat(64)).is_ok());
}

#[test]
fn bookmarks_validate_targets_keep_path_order_and_tombstone() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = created.id;
    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q1"),
            },
        )
        .unwrap();
    let a1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("a1"),
            },
        )
        .unwrap();
    let u2 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q2"),
            },
        )
        .unwrap();

    let bookmark = set_session_bookmark(&store, &id, &u2.id, Some("  later  ")).unwrap();
    match &bookmark.kind {
        EntryKind::SessionMetadata {
            namespace,
            key,
            value,
        } => {
            assert_eq!(namespace, "session");
            assert_eq!(key, &format!("bookmark:{}", u2.id));
            assert_eq!(value, &json!({"entry_id": u2.id, "label": "later"}));
        }
        other => panic!("unexpected kind: {other:?}"),
    }
    set_session_bookmark(&store, &id, &a1.id, None).unwrap();
    // Re-bookmarking the earlier target updates its label without moving it.
    set_session_bookmark(&store, &id, &a1.id, Some("first")).unwrap();

    let session = store.load(&id).unwrap();
    assert_eq!(
        session_bookmarks(&session),
        vec![
            SessionBookmark {
                entry_id: a1.id.clone(),
                label: Some("first".to_string()),
            },
            SessionBookmark {
                entry_id: u2.id.clone(),
                label: Some("later".to_string()),
            },
        ]
    );

    // Remove bookmark appends a tombstone and hides the target.
    remove_session_bookmark(&store, &id, &a1.id).unwrap();
    assert_eq!(
        session_bookmarks(&store.load(&id).unwrap()),
        vec![SessionBookmark {
            entry_id: u2.id.clone(),
            label: Some("later".to_string()),
        }]
    );

    // A fork at u1 retains the bookmark metadata entry for u2 but not u2
    // itself, so the target is filtered out of the active bookmarks.
    store.fork(&id, &u1.id).unwrap();
    let forked = store.load(&id).unwrap();
    assert!(session_bookmarks(&forked).is_empty());
    // Bookmarking an entry on another branch is rejected.
    let err = invalid(set_session_bookmark(&store, &id, &u2.id, None).unwrap_err());
    assert!(err.message.contains("active path"), "{}", err.message);
    // Non-active entry id lookup uses only the active path.
    set_session_bookmark(&store, &id, &u1.id, Some("root")).unwrap();
    assert_eq!(
        session_bookmarks(&store.load(&id).unwrap()),
        vec![SessionBookmark {
            entry_id: u1.id.clone(),
            label: Some("root".to_string()),
        }]
    );

    invalid(set_session_bookmark(&store, &id, "", None).unwrap_err());
    invalid(set_session_bookmark(&store, &id, &u1.id, Some("  ")).unwrap_err());
    invalid(set_session_bookmark(&store, &id, &u1.id, Some(&"x".repeat(129))).unwrap_err());
    assert!(set_session_bookmark(&store, &id, &u1.id, Some(&"x".repeat(128))).is_ok());
}

#[test]
fn generic_metadata_rejects_reserved_namespace_and_folds_tombstones() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = created.id;
    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q"),
            },
        )
        .unwrap();

    set_session_metadata(&store, &id, "acme", "beta", json!({"n": 1})).unwrap();
    set_session_metadata(&store, &id, "acme", "alpha", json!([1, 2])).unwrap();
    set_session_metadata(&store, &id, "other", "flag", json!(true)).unwrap();
    set_session_metadata(&store, &id, "acme", "beta", json!({"n": 2})).unwrap();

    let session = store.load(&id).unwrap();
    assert_eq!(
        session_metadata(&session, "acme"),
        [
            ("alpha".to_string(), json!([1, 2])),
            ("beta".to_string(), json!({"n": 2})),
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        session_metadata_value(&session, "acme", "beta"),
        Some(json!({"n": 2}))
    );
    assert_eq!(session_metadata_value(&session, "acme", "missing"), None);
    assert_eq!(
        list_session_metadata_namespaces(&session),
        vec!["acme".to_string(), "other".to_string()]
    );

    remove_session_metadata(&store, &id, "acme", "beta").unwrap();
    let session = store.load(&id).unwrap();
    assert_eq!(session_metadata_value(&session, "acme", "beta"), None);
    assert_eq!(session_metadata(&session, "acme").len(), 1);
    // Setting null through the generic API is also a tombstone.
    set_session_metadata(&store, &id, "other", "flag", serde_json::Value::Null).unwrap();
    let session = store.load(&id).unwrap();
    assert_eq!(
        list_session_metadata_namespaces(&session),
        vec!["acme".to_string()]
    );

    // Branch awareness: fork before every metadata entry hides them all.
    store.fork(&id, &u1.id).unwrap();
    let forked = store.load(&id).unwrap();
    assert!(session_metadata(&forked, "acme").is_empty());
    assert!(list_session_metadata_namespaces(&forked).is_empty());

    // Reserved namespace and invalid identifiers are rejected for writes.
    for namespace in ["session", "", "bad namespace", "bad/slash", &"a".repeat(65)] {
        invalid(set_session_metadata(&store, &id, namespace, "k", json!(1)).unwrap_err());
        invalid(remove_session_metadata(&store, &id, namespace, "k").unwrap_err());
    }
    for key in ["", &"k".repeat(129), "bad\nkey"] {
        invalid(set_session_metadata(&store, &id, "acme", key, json!(1)).unwrap_err());
        invalid(remove_session_metadata(&store, &id, "acme", key).unwrap_err());
    }
    // Boundary lengths are accepted.
    set_session_metadata(&store, &id, &"n".repeat(64), &"k".repeat(128), json!(1)).unwrap();
}
