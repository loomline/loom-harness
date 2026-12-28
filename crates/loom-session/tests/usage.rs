use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{Message, Usage};
use loom_session::{
    EntryKind, FileSessionStore, ModelUsageTotals, Session, SessionEntry, SessionStore,
    latest_usage, record_usage, usage_totals,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-usage-test-{}-{}",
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

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

fn usage_entry(id: &str, parent: Option<&str>, value: Usage) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Usage {
            usage: value,
            model: None,
        },
    )
}

#[test]
fn latest_usage_is_none_on_empty_session() {
    let session = Session::empty("s");
    assert_eq!(latest_usage(&session).unwrap(), None);
}

#[test]
fn latest_usage_reads_last_usage_on_current_path_only() {
    let entries = vec![
        SessionEntry::new(
            "u1",
            None,
            EntryKind::Message {
                message: Message::user("q"),
            },
        ),
        usage_entry("g1", Some("u1"), usage(10, 1)),
        usage_entry("g2", Some("g1"), usage(20, 2)),
        // Sibling branch usage that is not on the current path.
        SessionEntry::new(
            "u2",
            Some("u1".to_string()),
            EntryKind::Message {
                message: Message::user("other branch"),
            },
        ),
        usage_entry("g3", Some("u2"), usage(999, 999)),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(latest_usage(&session).unwrap(), Some(usage(20, 2)));

    let other_branch = Session::from_entries("s", session.entries.clone(), Some("g3".to_string()));
    assert_eq!(latest_usage(&other_branch).unwrap(), Some(usage(999, 999)));
}

#[test]
fn latest_usage_resets_at_latest_compaction() {
    let entries = vec![
        usage_entry("g1", None, usage(100, 10)),
        SessionEntry::new(
            "c1",
            Some("g1".to_string()),
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: "g1".to_string(),
                tokens_before: Some(100),
                first_kept_entry_id: None,
            },
        ),
        usage_entry("g2", Some("c1"), usage(20, 2)),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(latest_usage(&session).unwrap(), Some(usage(20, 2)));

    let stale = Session::from_entries("s", session.entries[..2].to_vec(), Some("c1".to_string()));
    assert_eq!(latest_usage(&stale).unwrap(), None);
}

#[test]
fn record_usage_appends_entry_with_model_and_updates_leaf() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let first = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("hi"),
            },
        )
        .unwrap();

    let value = Usage {
        input_tokens: 42,
        output_tokens: 7,
        cache_read_input_tokens: Some(5),
        cache_creation_input_tokens: Some(3),
        budget_units: None,
        reasoning_tokens: Some(2),
    };
    let entry = record_usage(&store, &id, &value, Some("claude")).unwrap();
    assert_eq!(entry.parent_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(
        entry.kind,
        EntryKind::Usage {
            usage: value,
            model: Some("claude".to_string()),
        }
    );

    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(entry.id.as_str()));
    assert_eq!(latest_usage(&loaded).unwrap(), Some(value));

    let anonymous = record_usage(&store, &id, &usage(1, 2), None).unwrap();
    let loaded = store.load(&id).unwrap();
    assert_eq!(
        anonymous.kind,
        EntryKind::Usage {
            usage: usage(1, 2),
            model: None,
        }
    );
    assert_eq!(latest_usage(&loaded).unwrap(), Some(usage(1, 2)));
}

fn model_usage_entry(
    id: &str,
    parent: Option<&str>,
    value: Usage,
    model: Option<&str>,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Usage {
            usage: value,
            model: model.map(str::to_string),
        },
    )
}

#[test]
fn usage_totals_is_empty_without_usage_entries() {
    let session = Session::empty("s");
    assert_eq!(usage_totals(&session).unwrap(), vec![]);
}

#[test]
fn usage_totals_groups_by_model_ordered_with_none_first() {
    let zombie = Usage {
        input_tokens: 1,
        output_tokens: 2,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: Some(3),
        budget_units: None,
        reasoning_tokens: None,
    };
    let b = Usage {
        input_tokens: 10,
        output_tokens: 20,
        cache_read_input_tokens: Some(5),
        cache_creation_input_tokens: Some(7),
        budget_units: None,
        reasoning_tokens: Some(6),
    };
    let a = Usage {
        input_tokens: 100,
        output_tokens: 200,
        cache_read_input_tokens: Some(50),
        cache_creation_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let entries = vec![
        model_usage_entry("g1", None, b, Some("model-b")),
        model_usage_entry("g2", Some("g1"), a, Some("model-a")),
        model_usage_entry("g3", Some("g2"), zombie, None),
        model_usage_entry("g4", Some("g3"), b, Some("model-b")),
    ];
    let session = Session::from_entries("s", entries, Some("g4".to_string()));
    let totals = usage_totals(&session).unwrap();
    assert_eq!(
        totals,
        vec![
            ModelUsageTotals {
                model: None,
                input_tokens: 1,
                output_tokens: 2,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 3,
                reasoning_tokens: None,
            },
            ModelUsageTotals {
                model: Some("model-a".to_string()),
                input_tokens: 100,
                output_tokens: 200,
                cache_read_input_tokens: 50,
                cache_creation_input_tokens: 0,
                reasoning_tokens: None,
            },
            ModelUsageTotals {
                model: Some("model-b".to_string()),
                input_tokens: 20,
                output_tokens: 40,
                cache_read_input_tokens: 10,
                cache_creation_input_tokens: 14,
                reasoning_tokens: Some(12),
            },
        ]
    );
}

#[test]
fn usage_totals_covers_compaction_history_but_only_current_branch() {
    let entries = vec![
        model_usage_entry("g1", None, usage(100, 10), Some("model-a")),
        SessionEntry::new(
            "c1",
            Some("g1".to_string()),
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: "g1".to_string(),
                tokens_before: Some(100),
                first_kept_entry_id: None,
            },
        ),
        model_usage_entry("g2", Some("c1"), usage(20, 2), Some("model-a")),
        // Sibling branch usage that is not on the current path.
        model_usage_entry("g3", Some("c1"), usage(999, 999), Some("model-a")),
    ];
    let session = Session::from_entries("s", entries, Some("g2".to_string()));
    assert_eq!(
        usage_totals(&session).unwrap(),
        vec![ModelUsageTotals {
            model: Some("model-a".to_string()),
            input_tokens: 120,
            output_tokens: 12,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            reasoning_tokens: None,
        }]
    );
}
