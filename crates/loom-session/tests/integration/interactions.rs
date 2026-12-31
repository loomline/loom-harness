use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, InteractionResolution, LoomError, Message, PendingInteraction};
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, pending_interactions, resolve_interaction,
};
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-interaction-test-{}-{}",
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
fn pending_interactions_lists_and_resolve_removes_them() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();

    store
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("start"),
            },
        )
        .unwrap();
    let first = store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("int-1", "which file?"),
            },
        )
        .unwrap();
    let second = store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    "int-2",
                    "call-1",
                    "bash",
                    json!({"cmd": "ls"}),
                    None,
                ),
            },
        )
        .unwrap();

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(
        pending_interactions(&loaded).unwrap(),
        vec![
            PendingInteraction::user_input("int-1", "which file?"),
            PendingInteraction::tool_approval(
                "int-2",
                "call-1",
                "bash",
                json!({"cmd": "ls"}),
                None
            ),
        ]
    );

    let resolved = resolve_interaction(
        &store,
        &session.id,
        "int-1",
        InteractionResolution::answered("src/lib.rs"),
    )
    .unwrap();
    assert_eq!(resolved.schema_version, 2);
    assert_eq!(resolved.parent_id, Some(second.id.clone()));
    assert_eq!(
        resolved.kind,
        EntryKind::InteractionResolved {
            interaction_id: "int-1".to_string(),
            resolution: InteractionResolution::answered("src/lib.rs"),
        }
    );

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.leaf, Some(resolved.id.clone()));
    assert_eq!(
        pending_interactions(&loaded).unwrap(),
        vec![PendingInteraction::tool_approval(
            "int-2",
            "call-1",
            "bash",
            json!({"cmd": "ls"}),
            None
        )]
    );

    resolve_interaction(
        &store,
        &session.id,
        "int-2",
        InteractionResolution::denied(Some("not allowed".to_string())),
    )
    .unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(pending_interactions(&loaded).unwrap(), vec![]);
    assert_eq!(
        loaded.leaf.as_ref(),
        loaded.entries.last().map(|entry| &entry.id)
    );
    assert!(loaded.entries.len() >= 4);
    assert_eq!(first.id.len(), 32);
}

#[test]
fn resolving_unknown_or_already_resolved_interaction_errors() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("int-1", "?"),
            },
        )
        .unwrap();

    let entries_before = store.load(&session.id).unwrap().entries.len();
    match resolve_interaction(
        &store,
        &session.id,
        "ghost",
        InteractionResolution::approved(),
    ) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert!(msg.contains("ghost"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    assert_eq!(
        store.load(&session.id).unwrap().entries.len(),
        entries_before
    );

    resolve_interaction(
        &store,
        &session.id,
        "int-1",
        InteractionResolution::approved(),
    )
    .unwrap();
    let entries_after = store.load(&session.id).unwrap().entries.len();
    match resolve_interaction(
        &store,
        &session.id,
        "int-1",
        InteractionResolution::approved(),
    ) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert!(msg.contains("int-1"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    assert_eq!(
        store.load(&session.id).unwrap().entries.len(),
        entries_after
    );
}

#[test]
fn interactions_are_scoped_to_the_current_path() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();

    let root = store
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();

    // Branch A: pending int-a.
    let leaf_a = store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("int-a", "a?"),
            },
        )
        .unwrap();

    // Branch B off root: pending int-b only.
    store.fork(&session.id, &root.id).unwrap();
    let _leaf_b = store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("int-b", "b?"),
            },
        )
        .unwrap();

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(
        pending_interactions(&loaded).unwrap(),
        vec![PendingInteraction::user_input("int-b", "b?")]
    );
    match resolve_interaction(
        &store,
        &session.id,
        "int-a",
        InteractionResolution::approved(),
    ) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert!(msg.contains("not pending"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }

    // Switching to branch A surfaces int-a and hides int-b.
    store.set_leaf(&session.id, &leaf_a.id).unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(
        pending_interactions(&loaded).unwrap(),
        vec![PendingInteraction::user_input("int-a", "a?")]
    );
    resolve_interaction(
        &store,
        &session.id,
        "int-a",
        InteractionResolution::approved(),
    )
    .unwrap();

    // A resolution on branch A did not resolve branch B.
    let loaded = store.load(&session.id).unwrap();
    let branch_b_leaf = loaded
        .entries
        .iter()
        .find(|entry| entry.parent_id.as_deref() == Some(root.id.as_str()) && entry.id != leaf_a.id)
        .unwrap()
        .id
        .clone();
    store.set_leaf(&session.id, &branch_b_leaf).unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(
        pending_interactions(&loaded).unwrap(),
        vec![PendingInteraction::user_input("int-b", "b?")]
    );
}

#[test]
fn pending_interactions_on_empty_session_is_empty() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    assert_eq!(pending_interactions(&session).unwrap(), vec![]);
}
