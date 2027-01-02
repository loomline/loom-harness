use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError, Message};
use loom_session::{EntryKind, FileSessionStore, Session, SessionStore};
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-store-test-{}-{}",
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

fn message_kind(message: Message) -> EntryKind {
    EntryKind::Message { message }
}

fn user(text: &str) -> EntryKind {
    message_kind(Message::user(text))
}

fn assistant(text: &str) -> EntryKind {
    message_kind(Message::assistant_text(text))
}

fn assert_session_error_contains(result: Result<impl std::fmt::Debug, LoomError>, needle: &str) {
    match result {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => {
            assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
        }
        other => panic!("expected session error containing {needle:?}, got {other:?}"),
    }
}

#[test]
fn create_append_load_projects_root_to_leaf() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    assert_eq!(store.root(), root.as_path());

    let session = store.create().unwrap();
    assert_eq!(session.entries.len(), 0);
    assert_eq!(session.leaf, None);
    assert_eq!(session.id.len(), 32);
    assert!(session.id.chars().all(|c| c.is_ascii_alphanumeric()));
    assert!(store.session_path(&session.id).exists());

    let e1 = store.append(&session.id, user("hello")).unwrap();
    assert_eq!(e1.parent_id, None);
    assert_eq!(e1.id.len(), 32);
    let e2 = store.append(&session.id, assistant("world")).unwrap();
    assert_eq!(e2.parent_id, Some(e1.id.clone()));

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.id, session.id);
    assert_eq!(loaded.entries, vec![e1.clone(), e2.clone()]);
    assert_eq!(loaded.leaf, Some(e2.id.clone()));
    assert_eq!(
        loaded.project().unwrap(),
        vec![Message::user("hello"), Message::assistant_text("world")]
    );

    let contents = fs::read_to_string(store.session_path(&session.id)).unwrap();
    assert!(contents.ends_with('\n'));
    let lines: Vec<&str> = contents.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0], e1.to_json_line());
    let c1: loom_session::CommitRecord = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(c1.commit_seq, loom_core::CommitSeq::new(1));
    assert_eq!(c1.head.as_deref(), Some(e1.id.as_str()));
    assert_eq!(c1.record_ids, vec![e1.id.clone()]);
    assert_eq!(lines[2], e2.to_json_line());
    let c2: loom_session::CommitRecord = serde_json::from_str(lines[3]).unwrap();
    assert_eq!(c2.commit_seq, loom_core::CommitSeq::new(2));
    assert_eq!(c2.head.as_deref(), Some(e2.id.as_str()));
    assert_eq!(c2.record_ids, vec![e2.id.clone()]);
}

#[test]
fn project_entries_pairs_persisted_messages_with_compaction_summary_idless() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();

    let e1 = store.append(&session.id, user("old")).unwrap();
    let e2 = store.append(&session.id, assistant("old answer")).unwrap();
    store
        .append(
            &session.id,
            EntryKind::Compaction {
                summary: "brief".to_string(),
                replaces_up_to: e2.id.clone(),
                tokens_before: Some(10),
                first_kept_entry_id: Some(e2.id.clone()),
            },
        )
        .unwrap();
    let e4 = store.append(&session.id, assistant("new answer")).unwrap();

    let loaded = store.load(&session.id).unwrap();
    let entries = loaded.project_entries().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0],
        (
            None,
            Message::user("[compaction summary]\nbrief".to_string())
        )
    );
    assert_eq!(
        entries[1],
        (Some(e2.id), Message::assistant_text("old answer"))
    );
    assert_eq!(
        entries[2],
        (Some(e4.id), Message::assistant_text("new answer"))
    );
    let _ = e1;
    // The plain projection stays message-only and consistent with entries.
    assert_eq!(
        loaded.project().unwrap(),
        entries
            .iter()
            .map(|(_, message)| message.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn projection_skips_model_change_and_custom_entries() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();

    store.append(&session.id, user("q")).unwrap();
    store
        .append(
            &session.id,
            EntryKind::ModelChange {
                model: "m".to_string(),
                provider: Some("p".to_string()),
            },
        )
        .unwrap();
    store
        .append(
            &session.id,
            EntryKind::Custom {
                data: json!({"x": 1}),
                namespace: None,
            },
        )
        .unwrap();
    store.append(&session.id, assistant("a")).unwrap();

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries.len(), 4);
    assert_eq!(
        loaded.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
}

#[test]
fn fork_creates_independent_branches_sharing_prefix() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();

    let e1 = store.append(&session.id, user("q")).unwrap();
    let e2 = store.append(&session.id, assistant("old answer")).unwrap();

    let forked = store.fork(&session.id, &e1.id).unwrap();
    assert_eq!(forked.leaf, Some(e1.id.clone()));
    assert_eq!(forked.entries.len(), 2);
    assert_eq!(forked.id, session.id);

    let e3 = store.append(&session.id, assistant("new answer")).unwrap();
    assert_eq!(e3.parent_id, Some(e1.id.clone()));

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries.len(), 3);
    assert_eq!(loaded.leaf, Some(e3.id.clone()));
    assert_eq!(
        loaded.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("new answer")]
    );
    assert_eq!(
        loaded.project_at(&e2.id).unwrap(),
        vec![Message::user("q"), Message::assistant_text("old answer")]
    );
    let branch_ids = |leaf: &str| -> Vec<String> {
        loaded
            .path(leaf)
            .unwrap()
            .into_iter()
            .map(|entry| entry.id.clone())
            .collect()
    };
    assert_eq!(branch_ids(&e3.id), vec![e1.id.clone(), e3.id.clone()]);
    assert_eq!(branch_ids(&e2.id), vec![e1.id.clone(), e2.id.clone()]);

    // Both branches are stored in the same file (3 entries + 4 commits).
    let contents = fs::read_to_string(store.session_path(&session.id)).unwrap();
    assert_eq!(contents.lines().count(), 7);
}

#[test]
fn set_leaf_and_append_from_validate_entries() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let e1 = store.append(&session.id, user("q")).unwrap();
    let e2 = store.append(&session.id, assistant("a")).unwrap();

    assert_session_error_contains(
        store.set_leaf(&session.id, &"missing".to_string()),
        "unknown leaf",
    );
    assert_session_error_contains(
        store.append_from(&session.id, &"missing".to_string(), user("x")),
        "unknown parent",
    );
    assert_session_error_contains(
        store.fork(&session.id, &"missing".to_string()),
        "unknown fork entry",
    );

    store.set_leaf(&session.id, &e1.id).unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.leaf, Some(e1.id.clone()));
    assert_eq!(loaded.project().unwrap(), vec![Message::user("q")]);

    let e3 = store
        .append_from(&session.id, &e1.id, assistant("branch"))
        .unwrap();
    assert_eq!(e3.parent_id, Some(e1.id.clone()));
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.leaf, Some(e3.id.clone()));
    assert_eq!(
        loaded.project().unwrap(),
        vec![Message::user("q"), Message::assistant_text("branch")]
    );
    assert_eq!(
        loaded.project_at(&e2.id).unwrap(),
        vec![Message::user("q"), Message::assistant_text("a")]
    );
}

#[test]
fn list_summaries_sorted_and_accurate() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    assert_eq!(store.list().unwrap(), vec![]);

    let s1 = store.create().unwrap();
    store.append(&s1.id, user("one")).unwrap();
    store
        .append(
            &s1.id,
            EntryKind::ModelChange {
                model: "m".to_string(),
                provider: None,
            },
        )
        .unwrap();
    let last1 = store.append(&s1.id, assistant("two")).unwrap();

    let s2 = store.create().unwrap();
    let last2 = store.append(&s2.id, user("solo")).unwrap();

    let summaries = store.list().unwrap();
    assert_eq!(summaries.len(), 2);
    let mut expected_ids = vec![s1.id.clone(), s2.id.clone()];
    expected_ids.sort();
    let actual_ids: Vec<String> = summaries.iter().map(|s| s.id.clone()).collect();
    assert_eq!(actual_ids, expected_ids);

    let summary1 = summaries.iter().find(|s| s.id == s1.id).unwrap();
    assert_eq!(summary1.leaf, Some(last1.id.clone()));
    assert_eq!(summary1.entry_count, 3);
    assert_eq!(summary1.message_count, 2);
    assert!(summary1.updated_at.is_some());

    let summary2 = summaries.iter().find(|s| s.id == s2.id).unwrap();
    assert_eq!(summary2.leaf, Some(last2.id.clone()));
    assert_eq!(summary2.entry_count, 1);
    assert_eq!(summary2.message_count, 1);
    assert!(summary2.updated_at.is_some());

    let empty_root_store = FileSessionStore::new(tmp.path().join("does-not-exist"));
    assert_eq!(empty_root_store.list().unwrap(), vec![]);
}

#[test]
fn list_skips_corrupt_session_files() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let healthy = store.create().unwrap();
    let leaf = store.append(&healthy.id, user("hello")).unwrap();

    // Malformed line that is newline-terminated is a corrupt middle/complete
    // line, not a truncated tail.
    fs::write(store.session_path("corrupt"), "{not json\n").unwrap();
    fs::write(
        store.session_path("ghost-leaf"),
        r#"{"id":"e1","type":"message","v":2,"message":{"role":"user","content":[{"type":"text","text":"x"}]}}
{"type":"leaf","leafId":"missing"}
"#,
    )
    .unwrap();

    let updated_at = fs::metadata(store.session_path(&healthy.id))
        .and_then(|metadata| metadata.modified())
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let summaries = store.list().unwrap();
    assert_eq!(
        summaries,
        vec![loom_session::SessionSummary {
            id: healthy.id.clone(),
            leaf: Some(leaf.id),
            entry_count: 1,
            message_count: 1,
            updated_at: Some(updated_at),
        }]
    );
}

#[test]
fn load_recovers_from_truncated_trailing_line() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let session = store.create().unwrap();
    let e1 = store.append(&session.id, user("one")).unwrap();
    let e2 = store.append(&session.id, assistant("two")).unwrap();
    let path = store.session_path(&session.id);
    let mut contents = fs::read_to_string(&path).unwrap();
    contents.push_str("{\"id\":\"partial\",\"type\":\"message\",\"v\":2");
    fs::write(&path, contents).unwrap();

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries, vec![e1.clone(), e2.clone()]);
    assert_eq!(loaded.leaf, Some(e2.id.clone()));

    // Appending after recovery must not glue a new record onto the truncated
    // tail; the recovered prefix stays valid and the new entry is readable.
    let e3 = store.append(&session.id, user("three")).unwrap();
    let reloaded = store.load(&session.id).unwrap();
    assert_eq!(reloaded.entries, vec![e1, e2, e3.clone()]);
    assert_eq!(reloaded.leaf, Some(e3.id));
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.ends_with('\n'));
    assert!(
        raw.lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
    );
}

#[test]
fn load_recovers_from_truncated_multibyte_tail() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let session = store.create().unwrap();
    let e1 = store.append(&session.id, user("one")).unwrap();
    let e2 = store.append(&session.id, assistant("two")).unwrap();
    let path = store.session_path(&session.id);
    let mut bytes = fs::read(&path).unwrap();
    // Interrupted write in the middle of a multi-byte UTF-8 sequence.
    bytes.extend_from_slice(b"{\"id\":\"partial\",\"text\":\"\xc3");
    fs::write(&path, bytes).unwrap();

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries, vec![e1.clone(), e2.clone()]);
    assert_eq!(loaded.leaf, Some(e2.id.clone()));

    let e3 = store.append(&session.id, user("three")).unwrap();
    let reloaded = store.load(&session.id).unwrap();
    assert_eq!(reloaded.entries, vec![e1, e2, e3]);
    let raw = fs::read_to_string(&path).unwrap();
    assert!(
        raw.lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
    );

    let corrupt = store.create().unwrap();
    fs::write(store.session_path(&corrupt.id), b"{\"x\":\"\xc3\"}\n").unwrap();
    assert_session_error_contains(store.load(&corrupt.id), "failed to read session file");
}

#[test]
fn load_keeps_rejecting_corrupt_non_tail_lines() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let session = store.create().unwrap();
    store.append(&session.id, user("one")).unwrap();
    let path = store.session_path(&session.id);
    let contents = fs::read_to_string(&path).unwrap();
    // Corrupt line in the middle (followed by valid records).
    fs::write(
        &path,
        format!(
            "{contents}{{bad\n{}\n",
            r#"{"type":"leaf","leafId":"nope"}"#
        ),
    )
    .unwrap();
    assert_session_error_contains(store.load(&session.id), "line 3");
}

#[test]
fn concurrent_appends_keep_a_single_linear_leaf_chain() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let session = store.create().unwrap();
    let id = session.id.clone();

    let threads = 4;
    let per_thread = 15;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|thread| {
            let id = id.clone();
            let root = root.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                // A fresh store instance per thread models independent
                // components sharing the session directory.
                let store = FileSessionStore::new(root);
                barrier.wait();
                for i in 0..per_thread {
                    store.append(&id, user(&format!("t{thread}-{i}"))).unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.entries.len(), threads * per_thread);
    let path = loaded.current_path().unwrap();
    assert_eq!(path.len(), loaded.entries.len());
    // Every node is reachable from the unique leaf, each id is unique, and
    // parents form a single unbroken chain.
    let mut seen = HashSet::new();
    for (index, entry) in path.iter().enumerate() {
        assert!(
            seen.insert(entry.id.clone()),
            "duplicate entry {}",
            entry.id
        );
        match index {
            0 => assert_eq!(entry.parent_id, None),
            _ => assert_eq!(
                entry.parent_id.as_deref(),
                Some(path[index - 1].id.as_str())
            ),
        }
    }
    assert_eq!(
        loaded.leaf.as_deref(),
        Some(path.last().unwrap().id.as_str())
    );
}

#[test]
fn invalid_session_ids_are_rejected() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let leaf = "e1".to_string();
    for bad in ["", ".", "..", "../x", "a/b", "a\\b"] {
        assert_session_error_contains(store.load(bad), "invalid session id");
        assert_session_error_contains(store.append(bad, user("x")), "invalid session id");
        assert_session_error_contains(
            store.append_from(bad, &leaf, user("x")),
            "invalid session id",
        );
        assert_session_error_contains(store.set_leaf(bad, &leaf), "invalid session id");
        assert_session_error_contains(store.fork(bad, &leaf), "invalid session id");
        assert_session_error_contains(store.delete(bad), "invalid session id");
    }
}

#[test]
fn delete_removes_session_and_missing_errors() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let keep = store.create().unwrap();
    let doomed = store.create().unwrap();
    store.append(&doomed.id, user("bye")).unwrap();
    assert!(store.session_path(&doomed.id).exists());

    store.delete(&doomed.id).unwrap();
    assert!(!store.session_path(&doomed.id).exists());
    assert_session_error_contains(store.load(&doomed.id), "session not found");
    assert_eq!(
        store
            .list()
            .unwrap()
            .into_iter()
            .map(|summary| summary.id)
            .collect::<Vec<_>>(),
        vec![keep.id.clone()]
    );

    assert_session_error_contains(store.delete(&doomed.id), "session not found");
    assert_session_error_contains(store.delete("nope"), "session not found");
}

#[test]
fn missing_session_errors() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    assert_session_error_contains(store.load("nope"), "session not found: nope");
    assert_session_error_contains(store.append("nope", user("x")), "session not found: nope");
    assert_session_error_contains(
        store.set_leaf("nope", &"e".to_string()),
        "session not found: nope",
    );
    assert_session_error_contains(
        store.fork("nope", &"e".to_string()),
        "session not found: nope",
    );
}

#[test]
fn malformed_lines_report_line_numbers() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let session = store.create().unwrap();
    let entry = store.append(&session.id, user("ok")).unwrap();

    let path = store.session_path(&session.id);
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{{not json").unwrap();
    drop(file);
    assert_session_error_contains(store.load(&session.id), "line 3");

    // Unknown commit head target.
    let unknown_head_path = store.session_path("manual");
    let bad_commit = loom_session::CommitRecord::new(
        loom_core::CommitSeq::new(1),
        0,
        loom_session::DEFAULT_BRANCH_ID,
        Some("ghost".to_string()),
        std::slice::from_ref(&entry),
        loom_session::DurabilityLevel::Process,
    );
    fs::write(
        &unknown_head_path,
        format!("{}\n{}\n", entry.to_json_line(), bad_commit.to_json_line()),
    )
    .unwrap();
    assert_session_error_contains(store.load("manual"), "line 2");
    assert_session_error_contains(store.load("manual"), "ghost");

    // Unknown entry kind on line 1.
    fs::write(
        store.session_path("badkind"),
        r#"{"id":"e1","type":"bogus"}"#,
    )
    .unwrap();
    assert_session_error_contains(store.load("badkind"), "line 1");
}

#[test]
fn empty_file_loads_as_empty_session() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    fs::create_dir_all(&root).unwrap();
    let store = FileSessionStore::new(&root);
    fs::write(store.session_path("empty"), "").unwrap();
    let loaded = store.load("empty").unwrap();
    assert_eq!(loaded, Session::empty("empty"));
    assert_eq!(loaded.project().unwrap(), vec![]);
}

#[test]
fn generated_entry_ids_are_unique() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let mut ids = HashSet::new();
    let mut previous: Option<String> = None;
    for i in 0..20 {
        let entry = store.append(&session.id, user(&format!("m{i}"))).unwrap();
        assert_eq!(entry.id.len(), 32);
        assert!(entry.id.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(ids.insert(entry.id.clone()), "duplicate id {}", entry.id);
        if let Some(prev) = previous.replace(entry.id.clone()) {
            assert_eq!(entry.parent_id, Some(prev));
        }
    }
    assert_eq!(ids.len(), 20);
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries.len(), 20);
    assert_eq!(loaded.project().unwrap().len(), 20);
}

#[test]
fn non_main_branch_appends_and_reload_preserve_active_branch() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();

    let m1 = store.append(&session.id, user("main-root")).unwrap();
    let m2 = store.append(&session.id, assistant("main-reply")).unwrap();

    let feature_receipt = store
        .commit_batch(
            &session.id,
            None,
            "feature",
            vec![user("feature-start")],
            Some(&m1.id),
            None,
            loom_session::DurabilityLevel::Process,
        )
        .unwrap();
    let f1 = feature_receipt.entries[0].clone();
    assert_eq!(f1.parent_id.as_deref(), Some(m1.id.as_str()));

    let f2 = store
        .append(&session.id, assistant("feature-reply"))
        .unwrap();
    assert_eq!(f2.parent_id.as_deref(), Some(f1.id.as_str()));

    let meta = loom_session::set_session_metadata(
        &store,
        &session.id,
        "host",
        "tag",
        json!("feature-tag"),
    )
    .unwrap();
    assert_eq!(meta.parent_id.as_deref(), Some(f2.id.as_str()));

    let tx = store
        .append_transaction(&session.id, &mut |latest| {
            assert_eq!(latest.branch_id, "feature");
            assert_eq!(latest.leaf.as_deref(), Some(meta.id.as_str()));
            Ok(Some(user("feature-tx")))
        })
        .unwrap()
        .expect("transaction entry");
    assert_eq!(tx.parent_id.as_deref(), Some(meta.id.as_str()));

    // Truncate a trailing partial line on `feature`, then append and verify
    // crash recovery keeps the active branch on `feature`.
    let path = store.session_path(&session.id);
    let mut raw = fs::read_to_string(&path).unwrap();
    raw.push_str("{\"id\":\"partial\",\"type\":\"message\",\"v\":2");
    fs::write(&path, raw).unwrap();

    let after_recovery = store
        .append(&session.id, assistant("feature-recovered"))
        .unwrap();
    assert_eq!(after_recovery.parent_id.as_deref(), Some(tx.id.as_str()));

    let reloaded = store.load(&session.id).unwrap();
    assert_eq!(reloaded.branch_id, "feature");
    assert_eq!(reloaded.leaf.as_deref(), Some(after_recovery.id.as_str()));
    assert_eq!(
        reloaded.branches.get(loom_session::DEFAULT_BRANCH_ID),
        Some(&Some(m2.id.clone()))
    );
    assert_eq!(
        reloaded.branches.get("feature"),
        Some(&Some(after_recovery.id.clone()))
    );
    assert_eq!(
        reloaded.project().unwrap(),
        vec![
            Message::user("main-root"),
            Message::user("feature-start"),
            Message::assistant_text("feature-reply"),
            Message::user("feature-tx"),
            Message::assistant_text("feature-recovered"),
        ]
    );
    assert_eq!(
        loom_session::session_metadata_value(&reloaded, "host", "tag"),
        Some(json!("feature-tag"))
    );
    for commit in &reloaded.commits[2..] {
        assert_eq!(
            commit.branch_id, "feature",
            "all post-branch commits must remain on feature: {commit:?}"
        );
    }
}

#[test]
fn commit_with_empty_or_whitespace_branch_id_is_rejected_on_load_and_commit() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let entry = store.append(&session.id, user("hello")).unwrap();
    let before = store.load(&session.id).unwrap();

    // Blank non-empty branch_id must fail closed on commit without mutating state.
    assert_session_error_contains(
        store.commit_batch(
            &session.id,
            None,
            "   ",
            vec![user("should-not-write")],
            None,
            None,
            loom_session::DurabilityLevel::Process,
        ),
        "branch_id",
    );
    let after = store.load(&session.id).unwrap();
    assert_eq!(after.commit_seq, before.commit_seq);
    assert_eq!(after.branch_id, before.branch_id);
    assert_eq!(after.leaf, before.leaf);
    assert_eq!(after.entries.len(), before.entries.len());

    for (name, bad_branch) in [("empty-branch", ""), ("whitespace-branch", "   \t ")] {
        let bad_path = store.session_path(name);
        let bad_commit = loom_session::CommitRecord::new(
            loom_core::CommitSeq::new(1),
            0,
            bad_branch,
            Some(entry.id.clone()),
            std::slice::from_ref(&entry),
            loom_session::DurabilityLevel::Process,
        );
        fs::write(
            &bad_path,
            format!("{}\n{}\n", entry.to_json_line(), bad_commit.to_json_line()),
        )
        .unwrap();

        assert_session_error_contains(store.load(name), "branch_id");
    }
}

#[test]
fn unleased_write_creates_lock_file_and_fails_closed_when_flock_is_held() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let store = FileSessionStore::new(&root);
    let session = store.create().unwrap();

    // First unleased append creates the sibling `.lock` file via try_acquire.
    store.append(&session.id, user("before lock")).unwrap();
    let lock_path = store
        .session_path(&session.id)
        .with_file_name(format!("{}.jsonl.lock", session.id));
    assert!(
        lock_path.exists(),
        "unleased write must materialize lock file"
    );

    // Holding an exclusive flock on a separate file description (modeling
    // another process) must cause unleased writes to fail closed.
    let external_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    external_lock.try_lock().unwrap();

    let err = store.append(&session.id, user("blocked")).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("code")),
        Some(&json!("session_active"))
    );

    drop(external_lock);
    store.append(&session.id, user("after unlock")).unwrap();
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries.len(), 2);
}
