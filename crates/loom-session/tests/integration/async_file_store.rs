use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use futures::executor::block_on;
use loom_core::{CommitSeq, ErrorKind, Message};
use loom_session::{
    AsyncFileSessionStore, DEFAULT_BRANCH_ID, DEFAULT_WRITER_QUEUE_CAPACITY, DurabilityLevel,
    EntryErasureRequest, EntryKind, FileSessionStore, REDACTED_CONTENT_PLACEHOLDER, SessionStore,
};
use loom_testing::run_session_store_conformance;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-async-session-store-test-{}-{}",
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

fn user(text: &str) -> EntryKind {
    EntryKind::Message {
        message: Message::user(text),
    }
}

fn assistant(text: &str) -> EntryKind {
    EntryKind::Message {
        message: Message::assistant_text(text),
    }
}

#[test]
fn async_file_session_store_passes_conformance_suite() {
    let dir = TempDir::new();
    let base = dir.path().to_path_buf();
    let counter = AtomicUsize::new(0);
    run_session_store_conformance(|| {
        let idx = counter.fetch_add(1, Ordering::Relaxed);
        AsyncFileSessionStore::new(base.join(format!("store-{idx}")))
    });
}

#[test]
fn default_capacity_and_zero_capacity_clamping() {
    let dir = TempDir::new();
    let default_store = AsyncFileSessionStore::new(dir.path().join("default"));
    assert_eq!(
        default_store.queue_capacity(),
        DEFAULT_WRITER_QUEUE_CAPACITY
    );

    let clamped = AsyncFileSessionStore::with_capacity(dir.path().join("clamped"), 0);
    assert_eq!(clamped.queue_capacity(), 1);
    assert_eq!(clamped.inner().root(), clamped.root());
}

#[test]
fn rapid_sequential_commits_preserve_fifo_order_and_read_after_write() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::with_capacity(dir.path().join("sessions"), 4);
    let session = store.create().unwrap();

    let count = 64;
    let mut expected_ids: Vec<String> = Vec::with_capacity(count);
    for i in 0..count {
        let entry = store
            .append(&session.id, user(&format!("msg-{i}")))
            .unwrap();
        if let Some(prev) = expected_ids.last() {
            assert_eq!(entry.parent_id.as_deref(), Some(prev.as_str()));
        } else {
            assert_eq!(entry.parent_id, None);
        }
        expected_ids.push(entry.id);
    }

    // Immediate load acts as a flush barrier and must observe every record.
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries.len(), count);
    assert_eq!(loaded.commit_seq, CommitSeq::new(count as u64));
    assert_eq!(
        loaded.leaf.as_deref(),
        expected_ids.last().map(String::as_str)
    );

    let loaded_ids: Vec<String> = loaded.entries.iter().map(|e| e.id.clone()).collect();
    assert_eq!(loaded_ids, expected_ids);

    // Reloading through a standalone FileSessionStore must match identically.
    let sync_store = FileSessionStore::new(store.root());
    let from_disk = sync_store.load(&session.id).unwrap();
    assert_eq!(from_disk, loaded);
}

#[test]
fn concurrent_clones_share_single_ordered_writer_without_split_brain() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::with_capacity(dir.path().join("sessions"), 8);
    let session = store.create().unwrap();
    let session_id = session.id.clone();

    let threads = 4;
    let per_thread = 25;
    let barrier = Arc::new(std::sync::Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let store = store.clone();
            let sid = session_id.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                for i in 0..per_thread {
                    store.append(&sid, user(&format!("t{tid}-m{i}"))).unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    let loaded = store.load(&session_id).unwrap();
    assert_eq!(loaded.entries.len(), threads * per_thread);
    let path = loaded.current_path().unwrap();
    assert_eq!(path.len(), threads * per_thread);

    let mut seen = HashSet::new();
    for (idx, entry) in path.iter().enumerate() {
        assert!(
            seen.insert(entry.id.clone()),
            "duplicate entry {}",
            entry.id
        );
        if idx == 0 {
            assert_eq!(entry.parent_id, None);
        } else {
            assert_eq!(entry.parent_id.as_deref(), Some(path[idx - 1].id.as_str()));
        }
    }
    let mut prev_seq = CommitSeq::ZERO;
    for commit in &loaded.commits {
        assert!(commit.commit_seq > prev_seq);
        prev_seq = commit.commit_seq;
    }
}

#[test]
fn power_loss_commit_flushes_prior_process_commits_synchronously() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::with_capacity(dir.path().join("sessions"), 32);
    let session = store.create().unwrap();

    let mut ids = Vec::new();
    for i in 0..10 {
        let entry = store
            .append(&session.id, user(&format!("buffered-{i}")))
            .unwrap();
        ids.push(entry.id);
    }

    let receipt = store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![assistant("durable")],
            None,
            Some(CommitSeq::new(10)),
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    assert_eq!(receipt.commit_seq, CommitSeq::new(11));
    assert_eq!(
        receipt.entries[0].parent_id.as_deref(),
        ids.last().map(String::as_str)
    );

    // Reading directly from a separate FileSessionStore (bypassing AsyncFileSessionStore's
    // barrier) proves the PowerLoss commit already flushed every prior write to disk.
    let sync_store = FileSessionStore::new(store.root());
    let on_disk = sync_store.load(&session.id).unwrap();
    assert_eq!(on_disk.entries.len(), 11);
    assert_eq!(on_disk.commit_seq, CommitSeq::new(11));
    assert_eq!(
        on_disk.commits.last().unwrap().durability,
        DurabilityLevel::PowerLoss
    );
}

#[test]
fn explicit_flush_and_shutdown_drain_all_records_and_reject_late_writes() {
    let dir = TempDir::new();
    let root = dir.path().join("sessions");
    let store = AsyncFileSessionStore::with_capacity(&root, 64);
    let session = store.create().unwrap();

    for i in 0..20 {
        store
            .append(&session.id, user(&format!("flush-{i}")))
            .unwrap();
    }
    block_on(store.flush()).unwrap();

    let sync_store = FileSessionStore::new(&root);
    assert_eq!(sync_store.load(&session.id).unwrap().entries.len(), 20);

    for i in 20..40 {
        store
            .append(&session.id, user(&format!("shutdown-{i}")))
            .unwrap();
    }
    block_on(store.shutdown()).unwrap();

    // Repeated shutdown calls are idempotent.
    block_on(store.shutdown()).unwrap();

    // Every queued record is present on disk after shutdown.
    let on_disk = sync_store.load(&session.id).unwrap();
    assert_eq!(on_disk.entries.len(), 40);
    assert_eq!(on_disk.commit_seq, CommitSeq::new(40));

    // Reads continue to work after shutdown while mutations fail closed.
    assert_eq!(store.load(&session.id).unwrap().entries.len(), 40);
    let err = store
        .append(&session.id, user("after-shutdown"))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Session);
    assert!(
        err.message.contains("shut down"),
        "unexpected error: {err:?}"
    );

    let create_err = store.create().unwrap_err();
    assert_eq!(create_err.kind, ErrorKind::Session);
    assert!(
        create_err.message.contains("shut down"),
        "unexpected error: {create_err:?}"
    );
}

#[test]
fn drop_drains_queued_records_without_explicit_shutdown() {
    let dir = TempDir::new();
    let root = dir.path().join("sessions");
    let session_id = {
        let store = AsyncFileSessionStore::with_capacity(&root, 64);
        let session = store.create().unwrap();
        for i in 0..30 {
            store
                .append(&session.id, user(&format!("drop-{i}")))
                .unwrap();
        }
        session.id
    };

    let sync_store = FileSessionStore::new(&root);
    let on_disk = sync_store.load(&session_id).unwrap();
    assert_eq!(on_disk.entries.len(), 30);
    assert_eq!(on_disk.commit_seq, CommitSeq::new(30));
}

#[test]
fn background_write_failure_surfaces_on_flush_and_invalidates_stale_head() {
    let dir = TempDir::new();
    let root = dir.path().join("sessions");
    let store = AsyncFileSessionStore::with_capacity(&root, 32);
    let session = store.create().unwrap();
    let first = store.append(&session.id, user("persisted")).unwrap();
    block_on(store.flush()).unwrap();

    // Populate cache from persisted state, then replace the session file with a
    // directory so the background writer fails when trying to append.
    let path = store.session_path(&session.id);
    let backup = dir.path().join("backup.jsonl");
    // Prime the head cache via a clean write before sabotaging the path.
    let second = store.append(&session.id, user("also-persisted")).unwrap();
    block_on(store.flush()).unwrap();
    assert_eq!(second.parent_id.as_deref(), Some(first.id.as_str()));

    let third = store.append(&session.id, user("primed")).unwrap();
    block_on(store.flush()).unwrap();

    // Move the real file aside and place a directory at `path`.
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();

    // Stage a commit through a fresh head state by using a second session path
    // whose directory is replaced after `create` populates the cache.
    let failing = store.create().unwrap();
    let failing_path = store.session_path(&failing.id);
    let failing_backup = dir.path().join("failing-backup.jsonl");
    fs::rename(&failing_path, &failing_backup).unwrap();
    fs::create_dir(&failing_path).unwrap();

    // First write enters the background queue cleanly, then fails in the worker.
    let _ = store.append(&failing.id, user("will-fail-1")).unwrap();
    // Second write may either hit the already-latched error synchronously or get
    // skipped by `failed_paths` in the worker; either way flush must report Err.
    let second_res = store.append(&failing.id, user("will-fail-2"));
    let flush_res = block_on(store.flush());
    assert!(
        second_res.is_err() || flush_res.is_err(),
        "background write failure must not be swallowed"
    );

    // Restore the failing session file and verify the head cache was invalidated
    // so the next commit starts cleanly from disk without dangling parent ids.
    fs::remove_dir(&failing_path).unwrap();
    fs::rename(&failing_backup, &failing_path).unwrap();
    let recovered = store.append(&failing.id, user("after-recovery")).unwrap();
    assert_eq!(recovered.parent_id, None);
    let loaded_failing = store.load(&failing.id).unwrap();
    assert_eq!(loaded_failing.entries, vec![recovered]);
    assert_eq!(loaded_failing.commit_seq, CommitSeq::new(1));

    // Restore the first session file and confirm it was untouched.
    fs::remove_dir(&path).unwrap();
    fs::rename(&backup, &path).unwrap();
    let loaded_ok = store.load(&session.id).unwrap();
    assert_eq!(loaded_ok.entries.len(), 3);
    assert_eq!(loaded_ok.leaf.as_deref(), Some(third.id.as_str()));
}

#[test]
fn erasure_delete_list_and_leases_match_file_session_store() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::new(dir.path().join("sessions"));

    let keep = store.create().unwrap();
    let secret = store.append(&keep.id, user("top-secret-token")).unwrap();
    let after = store.append(&keep.id, assistant("ok")).unwrap();

    let doomed = store.create().unwrap();
    store.append(&doomed.id, user("temporary")).unwrap();

    let summaries = store.list().unwrap();
    assert_eq!(summaries.len(), 2);

    // Writer lease must be enforced across preflight_erasure and erase_entries.
    let lease = store.acquire_writer(&keep.id).unwrap();
    let request =
        EntryErasureRequest::new("redacted secret").with_entry_ids(vec![secret.id.clone()]);
    assert!(store.preflight_erasure(&keep.id, None, &request).is_err());
    store
        .preflight_erasure(&keep.id, Some(&lease), &request)
        .unwrap();

    let result = store
        .erase_entries(&keep.id, Some(&lease), request)
        .unwrap();
    assert_eq!(result.erased_entry_ids, vec![secret.id.clone()]);
    store.release_writer(&lease).unwrap();

    let loaded = store.load(&keep.id).unwrap();
    assert_eq!(loaded.entries.len(), 3);
    let redacted = loaded.get(&secret.id).unwrap();
    let EntryKind::Message { message } = &redacted.kind else {
        panic!("expected message entry");
    };
    assert!(
        format!("{message:?}").contains(REDACTED_CONTENT_PLACEHOLDER),
        "expected redaction placeholder in {message:?}"
    );
    assert_eq!(after.parent_id.as_deref(), Some(secret.id.as_str()));

    // Delete flushes any pending writes before removing the session file.
    store
        .append(&doomed.id, user("last-before-delete"))
        .unwrap();
    store.delete(&doomed.id).unwrap();
    assert!(!store.session_path(&doomed.id).exists());
    let remaining = store.list().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, keep.id);
}

#[test]
fn truncated_tail_recovery_after_load_normalizes_on_next_append() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::new(dir.path().join("sessions"));
    let session = store.create().unwrap();
    let e1 = store.append(&session.id, user("one")).unwrap();
    let e2 = store.append(&session.id, assistant("two")).unwrap();

    // Flush via load before simulating a crash tail on disk.
    assert_eq!(store.load(&session.id).unwrap().entries.len(), 2);

    let path = store.session_path(&session.id);
    let mut contents = fs::read_to_string(&path).unwrap();
    contents.push_str("{\"id\":\"partial\",\"type\":\"message\",\"v\":2");
    fs::write(&path, contents).unwrap();

    // Next append must detect the partial tail and normalize atomically instead
    // of appending directly onto the truncated line.
    let e3 = store.append(&session.id, user("three")).unwrap();
    let reloaded = store.load(&session.id).unwrap();
    assert_eq!(reloaded.entries, vec![e1, e2, e3]);
}

#[test]
fn concurrent_load_and_flush_wait_for_in_flight_shutdown_drain() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::with_capacity(dir.path().join("sessions"), 512);
    let session = store.create().unwrap();
    let count = 200;
    for i in 0..count {
        store
            .append(&session.id, user(&format!("pre-shutdown-{i}")))
            .unwrap();
    }

    let shutdown_store = store.clone();
    let load_store = store.clone();
    let flush_store = store.clone();
    let session_id = session.id.clone();

    let barrier = Arc::new(std::sync::Barrier::new(3));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let b3 = Arc::clone(&barrier);

    let t_shutdown = thread::spawn(move || {
        b1.wait();
        block_on(shutdown_store.shutdown()).unwrap();
    });
    let t_load = thread::spawn(move || {
        b2.wait();
        load_store.load(&session_id).unwrap()
    });
    let t_flush = thread::spawn(move || {
        b3.wait();
        block_on(flush_store.flush()).unwrap();
        FileSessionStore::new(flush_store.root())
            .load(&session.id)
            .unwrap()
    });

    t_shutdown.join().unwrap();
    let loaded = t_load.join().unwrap();
    let after_flush = t_flush.join().unwrap();
    assert_eq!(loaded.entries.len(), count);
    assert_eq!(loaded.commit_seq, CommitSeq::new(count as u64));
    assert_eq!(after_flush.entries.len(), count);
    assert_eq!(after_flush.commit_seq, CommitSeq::new(count as u64));
}

#[test]
fn preflight_erasure_fails_closed_after_shutdown() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::new(dir.path().join("sessions"));
    let session = store.create().unwrap();
    let entry = store.append(&session.id, user("secret")).unwrap();
    block_on(store.shutdown()).unwrap();

    let request = EntryErasureRequest::new("post-shutdown erasure").with_entry_ids(vec![entry.id]);
    let err = store
        .preflight_erasure(&session.id, None, &request)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Session);
    assert!(
        err.message.contains("shut down"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn session_write_failure_does_not_leak_to_or_get_stolen_by_other_session() {
    let dir = TempDir::new();
    let store = AsyncFileSessionStore::with_capacity(dir.path().join("sessions"), 32);
    let session_a = store.create().unwrap();
    let session_b = store.create().unwrap();

    // Sabotage session A's file path with a directory so its background write fails.
    let path_a = store.session_path(&session_a.id);
    let backup_a = dir.path().join("session-a-backup.jsonl");
    fs::rename(&path_a, &backup_a).unwrap();
    fs::create_dir(&path_a).unwrap();

    // Enqueue failing write for A, then use B's per-session load barrier to
    // deterministically drain the worker queue: A's write fails in the worker,
    // while B must succeed without stealing A's latched error.
    let _ = store.append(&session_a.id, user("fail-a")).unwrap();
    assert!(store.load(&session_b.id).unwrap().entries.is_empty());

    // Session B commits and loads cleanly without stealing session A's error.
    let entry_b = store.append(&session_b.id, user("ok-b")).unwrap();
    let loaded_b = store.load(&session_b.id).unwrap();
    assert_eq!(loaded_b.entries, vec![entry_b]);

    // Session A's error must still be surfaced on A's own barrier.
    assert!(
        store.load(&session_a.id).is_err(),
        "session A background write error must remain intact until A or global flush observes it"
    );

    // Restore session A and verify it recovers cleanly.
    fs::remove_dir(&path_a).unwrap();
    fs::rename(&backup_a, &path_a).unwrap();
    let recovered = store.append(&session_a.id, user("recovered-a")).unwrap();
    assert_eq!(recovered.parent_id, None);
    assert_eq!(store.load(&session_a.id).unwrap().entries, vec![recovered]);
}
