use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{Message, PromptSection};
use loom_session::{
    EntryKind, FileSessionStore, PromptSnapshotRecord, SessionStore, latest_prompt_snapshot,
    record_prompt_snapshot,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-prompt-test-{}-{}",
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

fn sections(body: &str) -> Vec<PromptSection> {
    vec![
        PromptSection::new("core", "Core", body),
        PromptSection::new("env", "Environment", "linux"),
    ]
}

fn tools(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn first_record_writes_snapshot_with_no_diff() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let secs = sections("v1");
    let tool_list = tools(&["read"]);

    let entry = record_prompt_snapshot(&store, &session.id, "PROMPT 1", &secs, &tool_list)
        .unwrap()
        .unwrap();
    assert_eq!(entry.schema_version, 2);
    assert_eq!(entry.parent_id, None);
    match &entry.kind {
        EntryKind::PromptSnapshot {
            prompt,
            sections: recorded_sections,
            tools: recorded_tools,
            changed_sections,
            tools_changed,
        } => {
            assert_eq!(prompt, "PROMPT 1");
            assert_eq!(recorded_sections, &secs);
            assert_eq!(recorded_tools, &tool_list);
            assert_eq!(*changed_sections, None);
            assert!(!*tools_changed);
        }
        other => panic!("expected prompt snapshot, got {other:?}"),
    }

    let loaded = store.load(&session.id).unwrap();
    let latest = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(
        latest,
        PromptSnapshotRecord {
            entry_id: entry.id.clone(),
            prompt: "PROMPT 1".to_string(),
            sections: secs,
            tools: tool_list,
        }
    );
}

#[test]
fn unchanged_prompt_returns_none_and_appends_nothing() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let secs = sections("v1");
    let tool_list = tools(&["read"]);

    let first = record_prompt_snapshot(&store, &session.id, "PROMPT 1", &secs, &tool_list)
        .unwrap()
        .unwrap();
    let again = record_prompt_snapshot(&store, &session.id, "PROMPT 1", &secs, &tool_list).unwrap();
    assert_eq!(again, None);
    assert_eq!(store.load(&session.id).unwrap().entries.len(), 1);

    // Re-recording after no change still points at the same latest snapshot.
    let loaded = store.load(&session.id).unwrap();
    let latest = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(latest.entry_id, first.id);
}

#[test]
fn section_change_records_changed_sections() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let tool_list = tools(&["read"]);

    record_prompt_snapshot(&store, &session.id, "P1", &sections("v1"), &tool_list)
        .unwrap()
        .unwrap();

    let second = record_prompt_snapshot(&store, &session.id, "P2", &sections("v2"), &tool_list)
        .unwrap()
        .unwrap();
    match &second.kind {
        EntryKind::PromptSnapshot {
            prompt,
            changed_sections,
            tools_changed,
            ..
        } => {
            assert_eq!(prompt, "P2");
            assert_eq!(*changed_sections, Some(vec!["core".to_string()]));
            assert!(!*tools_changed);
        }
        other => panic!("expected prompt snapshot, got {other:?}"),
    }

    // Added sections come in new order, then removed sections in previous order.
    let next = vec![
        PromptSection::new("core", "Core", "v2"),
        PromptSection::new("extra", "Extra", "y"),
    ];
    let third = record_prompt_snapshot(&store, &session.id, "P3", &next, &tool_list)
        .unwrap()
        .unwrap();
    match &third.kind {
        EntryKind::PromptSnapshot {
            changed_sections,
            tools_changed,
            ..
        } => {
            assert_eq!(
                *changed_sections,
                Some(vec!["extra".to_string(), "env".to_string()])
            );
            assert!(!*tools_changed);
        }
        other => panic!("expected prompt snapshot, got {other:?}"),
    }
    assert_eq!(
        latest_prompt_snapshot(&store.load(&session.id).unwrap())
            .unwrap()
            .unwrap()
            .entry_id,
        third.id
    );
}

#[test]
fn tool_change_sets_tools_changed_with_empty_section_diff() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let secs = sections("v1");

    record_prompt_snapshot(&store, &session.id, "P", &secs, &tools(&["read"]))
        .unwrap()
        .unwrap();
    let second =
        record_prompt_snapshot(&store, &session.id, "P", &secs, &tools(&["read", "write"]))
            .unwrap()
            .unwrap();
    match &second.kind {
        EntryKind::PromptSnapshot {
            prompt,
            changed_sections,
            tools_changed,
            tools: recorded_tools,
            ..
        } => {
            assert_eq!(prompt, "P");
            assert_eq!(*changed_sections, Some(vec![]));
            assert!(*tools_changed);
            assert_eq!(recorded_tools, &tools(&["read", "write"]));
        }
        other => panic!("expected prompt snapshot, got {other:?}"),
    }
}

#[test]
fn latest_snapshot_is_scoped_to_the_current_path() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let root = store
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("hello"),
            },
        )
        .unwrap();
    let secs_a = vec![PromptSection::new("core", "Core", "A")];
    let snap_a = record_prompt_snapshot(&store, &session.id, "A", &secs_a, &tools(&[]))
        .unwrap()
        .unwrap();

    // Branch B from the user message has no snapshot yet.
    store.fork(&session.id, &root.id).unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(latest_prompt_snapshot(&loaded).unwrap(), None);

    let secs_b = vec![PromptSection::new("core", "Core", "B")];
    let snap_b = record_prompt_snapshot(&store, &session.id, "B", &secs_b, &tools(&[]))
        .unwrap()
        .unwrap();
    match &snap_b.kind {
        EntryKind::PromptSnapshot {
            changed_sections,
            tools_changed,
            ..
        } => {
            assert_eq!(*changed_sections, None);
            assert!(!*tools_changed);
        }
        other => panic!("expected prompt snapshot, got {other:?}"),
    }
    let loaded = store.load(&session.id).unwrap();
    let latest = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(latest.entry_id, snap_b.id);
    assert_eq!(latest.prompt, "B");

    // Switching back to branch A surfaces its snapshot, not branch B's.
    store.set_leaf(&session.id, &snap_a.id).unwrap();
    let loaded = store.load(&session.id).unwrap();
    let latest = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(latest.entry_id, snap_a.id);
    assert_eq!(latest.prompt, "A");
    assert_eq!(latest.sections, secs_a);

    // A new branch off root with no snapshot reports none even though other
    // branches have snapshots.
    let other = store
        .append_from(
            &session.id,
            &root.id,
            EntryKind::Message {
                message: Message::assistant_text("other branch"),
            },
        )
        .unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.leaf, Some(other.id));
    assert_eq!(latest_prompt_snapshot(&loaded).unwrap(), None);
}
