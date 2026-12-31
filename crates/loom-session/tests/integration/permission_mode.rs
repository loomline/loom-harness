use std::fs;
use std::path::PathBuf;

use loom_core::Message;
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, latest_permission_mode, session_tree, switch_leaf,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-perm-mode-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn permission_mode_entry_serde_tree_and_branch_aware_restore() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(&dir.path);
    let created = store.create().unwrap();
    let id = created.id;

    let root = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("start"),
            },
        )
        .unwrap();
    let mode_a = store
        .append(
            &id,
            EntryKind::PermissionMode {
                mode: "accept-edits".to_string(),
            },
        )
        .unwrap();
    let branch_a_msg = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("branch a"),
            },
        )
        .unwrap();

    // Verify serde round-trip on JSONL line.
    let line = mode_a.to_json_line();
    assert!(line.contains("\"type\":\"permission_mode\""), "{line}");
    assert!(line.contains("\"mode\":\"accept-edits\""), "{line}");

    // Switch back to root and create sibling branch with a different mode.
    switch_leaf(&store, &id, &root.id).unwrap();
    let mode_b = store
        .append(
            &id,
            EntryKind::PermissionMode {
                mode: "guarded".to_string(),
            },
        )
        .unwrap();
    let _branch_b_msg = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("branch b"),
            },
        )
        .unwrap();

    // Active branch B sees `guarded`, not `accept-edits`.
    let session_b = store.load(&id).unwrap();
    assert_eq!(
        latest_permission_mode(&session_b).unwrap().as_deref(),
        Some("guarded")
    );
    let tree = session_tree(&session_b).unwrap();
    let mode_node = tree.nodes.iter().find(|n| n.id == mode_b.id).unwrap();
    assert_eq!(mode_node.kind, "permission_mode");
    assert_eq!(mode_node.label.as_deref(), Some("mode: guarded"));

    // Switching back to branch A restores `accept-edits` even though `guarded` is later in the log.
    switch_leaf(&store, &id, &branch_a_msg.id).unwrap();
    let session_a = store.load(&id).unwrap();
    assert_eq!(
        latest_permission_mode(&session_a).unwrap().as_deref(),
        Some("accept-edits")
    );

    // Switching back to root before any mode entry returns None.
    switch_leaf(&store, &id, &root.id).unwrap();
    let session_root = store.load(&id).unwrap();
    assert_eq!(latest_permission_mode(&session_root).unwrap(), None);
}
