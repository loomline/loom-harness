//! Shared conformance suite for [`SessionStore`] implementations and
//! file-backed crash/corruption recovery.

use std::fs;
use std::path::Path;

use loom_core::{
    CommitSeq, ErrorKind, ExecutionRef, LoomError, Message, StateDelta, StateKey, StateOperation,
    StateScope,
};
use loom_session::commit::{DEFAULT_BRANCH_ID, DurabilityLevel};
use loom_session::entry::EntryKind;
use loom_session::legacy::{convert_bare_jsonl_to_committed, read_bare_jsonl};
use loom_session::projections::{
    project_audit, project_client, project_model, replay_branch_state,
};
use loom_session::store::{FileSessionStore, SessionStore};
use serde_json::json;

fn assert_conflict_code(err: LoomError, expected_code: &str) {
    assert_eq!(err.kind, ErrorKind::Conflict, "expected Conflict: {err:?}");
    let code = err
        .details
        .as_ref()
        .and_then(|details| details.get("code"))
        .and_then(serde_json::Value::as_str);
    assert_eq!(code, Some(expected_code), "unexpected error code: {err:?}");
}

fn msg(text: &str) -> EntryKind {
    EntryKind::Message {
        message: Message::user(text),
    }
}

fn state_delta_entry(
    session_id: &str,
    branch_id: &str,
    expected_revision: CommitSeq,
    resulting_revision: CommitSeq,
    namespace: &str,
    key: &str,
    op: StateOperation,
) -> EntryKind {
    EntryKind::StateDelta {
        execution: ExecutionRef::new(session_id, "agent-1", "inv-1").with_branch(Some(branch_id)),
        branch_id: branch_id.to_string(),
        expected_revision,
        resulting_revision,
        deltas: vec![StateDelta {
            key: StateKey::new(StateScope::Session, namespace, key),
            operation: op,
            base_revision: Some(expected_revision),
        }],
        committed_at_ms: Some(1_000),
    }
}

/// Run the shared behavioral conformance suite against any [`SessionStore`]
/// produced by `factory`.
pub fn run_session_store_conformance<S: SessionStore, F: Fn() -> S>(factory: F) {
    assert_atomic_batch_and_monotonic_commit_seq(&factory());
    assert_writer_ownership_and_fencing(&factory());
    assert_optimistic_concurrency_check(&factory());
    assert_branch_state_replay_survives_compaction_and_isolates_branches(&factory());
    assert_non_main_branch_mutations_preserve_active_branch(&factory());
    assert_three_pure_projections_agree(&factory());
    assert_legacy_bare_jsonl_conversion(&factory());
}

fn assert_atomic_batch_and_monotonic_commit_seq<S: SessionStore>(store: &S) {
    let session = store.create().unwrap();
    assert_eq!(session.commit_seq, CommitSeq::ZERO);
    assert_eq!(session.branch_id, DEFAULT_BRANCH_ID);

    let receipt1 = store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![msg("first"), msg("second"), msg("third")],
            None,
            Some(CommitSeq::ZERO),
            DurabilityLevel::Process,
        )
        .unwrap();
    assert_eq!(receipt1.commit_seq, CommitSeq::new(1));
    assert_eq!(receipt1.entries.len(), 3);
    assert_eq!(
        receipt1.entries[1].parent_id.as_deref(),
        Some(receipt1.entries[0].id.as_str())
    );
    assert_eq!(
        receipt1.entries[2].parent_id.as_deref(),
        Some(receipt1.entries[1].id.as_str())
    );
    assert_eq!(
        receipt1.head.as_deref(),
        Some(receipt1.entries[2].id.as_str())
    );

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.commit_seq, CommitSeq::new(1));
    assert_eq!(loaded.entries.len(), 3);
    assert_eq!(loaded.leaf, receipt1.head);
    assert_eq!(loaded.commits.len(), 1);

    let forked = store.fork(&session.id, &receipt1.entries[0].id).unwrap();
    assert_eq!(forked.commit_seq, CommitSeq::new(2));
    assert_eq!(
        forked.leaf.as_deref(),
        Some(receipt1.entries[0].id.as_str())
    );

    let branch_entry = store.append(&session.id, msg("branch-child")).unwrap();
    assert_eq!(
        branch_entry.parent_id.as_deref(),
        Some(receipt1.entries[0].id.as_str())
    );

    let reloaded = store.load(&session.id).unwrap();
    assert_eq!(reloaded.commit_seq, CommitSeq::new(3));
    let mut prev = CommitSeq::ZERO;
    for commit in &reloaded.commits {
        assert!(
            commit.commit_seq > prev,
            "commit_seq must be strictly monotonic"
        );
        prev = commit.commit_seq;
    }

    store
        .set_leaf(&session.id, &receipt1.entries[2].id)
        .unwrap();
    let after_switch = store.load(&session.id).unwrap();
    assert_eq!(after_switch.commit_seq, CommitSeq::new(4));
}

fn assert_writer_ownership_and_fencing<S: SessionStore>(store: &S) {
    let session = store.create().unwrap();
    let lease1 = store.acquire_writer(&session.id).unwrap();
    assert_eq!(lease1.session_id, session.id);
    assert!(lease1.writer_epoch >= 1);
    assert_eq!(
        store.current_writer_epoch(&session.id).unwrap(),
        lease1.writer_epoch
    );

    let second = store.acquire_writer(&session.id).unwrap_err();
    assert_conflict_code(second, "session_active");

    let unleased = store.append(&session.id, msg("blocked")).unwrap_err();
    assert_conflict_code(unleased, "session_active");

    let receipt = store
        .commit_batch(
            &session.id,
            Some(&lease1),
            DEFAULT_BRANCH_ID,
            vec![msg("owned")],
            None,
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    assert_eq!(receipt.writer_epoch, lease1.writer_epoch);

    let lease2 = store.takeover_writer(&session.id).unwrap();
    assert!(lease2.writer_epoch > lease1.writer_epoch);

    let fenced = store
        .commit_batch(
            &session.id,
            Some(&lease1),
            DEFAULT_BRANCH_ID,
            vec![msg("stale")],
            None,
            None,
            DurabilityLevel::Process,
        )
        .unwrap_err();
    assert_conflict_code(fenced, "writer_fenced");

    let fenced_release = store.release_writer(&lease1).unwrap_err();
    assert_conflict_code(fenced_release, "writer_fenced");

    store.release_writer(&lease2).unwrap();
    let lease3 = store.acquire_writer(&session.id).unwrap();
    assert!(lease3.writer_epoch > lease2.writer_epoch);
    store.release_writer(&lease3).unwrap();
}

fn assert_optimistic_concurrency_check<S: SessionStore>(store: &S) {
    let session = store.create().unwrap();
    store.append(&session.id, msg("one")).unwrap();

    let err = store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![msg("should-not-write")],
            None,
            Some(CommitSeq::ZERO),
            DurabilityLevel::Process,
        )
        .unwrap_err();
    assert_conflict_code(err, "stale_revision");

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(loaded.commit_seq, CommitSeq::new(1));
}

fn assert_branch_state_replay_survives_compaction_and_isolates_branches<S: SessionStore>(
    store: &S,
) {
    let session = store.create().unwrap();
    let receipt = store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![
                msg("start"),
                state_delta_entry(
                    &session.id,
                    DEFAULT_BRANCH_ID,
                    CommitSeq::ZERO,
                    CommitSeq::new(1),
                    "app",
                    "count",
                    StateOperation::CounterAdd(10),
                ),
                state_delta_entry(
                    &session.id,
                    DEFAULT_BRANCH_ID,
                    CommitSeq::new(1),
                    CommitSeq::new(1),
                    "app",
                    "items",
                    StateOperation::Append(vec![json!("a")]),
                ),
                msg("after-state"),
            ],
            None,
            None,
            DurabilityLevel::Process,
        )
        .unwrap();
    let base_entry = receipt.entries[3].id.clone();

    // Compact away everything before `base_entry`; state deltas precede it.
    store
        .append(
            &session.id,
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: receipt.entries[2].id.clone(),
                tokens_before: Some(100),
                first_kept_entry_id: Some(base_entry.clone()),
            },
        )
        .unwrap();

    // Add a branch-specific delta on `feature`.
    store
        .commit_batch(
            &session.id,
            None,
            "feature",
            vec![state_delta_entry(
                &session.id,
                "feature",
                CommitSeq::new(2),
                CommitSeq::new(3),
                "app",
                "count",
                StateOperation::CounterAdd(5),
            )],
            Some(&base_entry),
            None,
            DurabilityLevel::Process,
        )
        .unwrap();

    let feature_session = store.load(&session.id).unwrap();
    let (feature_state, feature_rev) = replay_branch_state(&feature_session).unwrap();
    assert_eq!(feature_rev, CommitSeq::new(3));
    assert_eq!(
        feature_state.get(&StateKey::new(StateScope::Session, "app", "count")),
        Some(&json!(15))
    );
    assert_eq!(
        feature_state.get(&StateKey::new(StateScope::Session, "app", "items")),
        Some(&json!(["a"]))
    );

    // Switch back to `main` (compacted head) and verify state survived compaction
    // without absorbing `feature`'s delta.
    let main_head = feature_session
        .branches
        .get(DEFAULT_BRANCH_ID)
        .cloned()
        .flatten()
        .unwrap();
    store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![],
            Some(&main_head),
            None,
            DurabilityLevel::Process,
        )
        .unwrap();
    let main_session = store.load(&session.id).unwrap();
    let (main_state, main_rev) = replay_branch_state(&main_session).unwrap();
    assert_eq!(main_rev, CommitSeq::new(1));
    assert_eq!(
        main_state.get(&StateKey::new(StateScope::Session, "app", "count")),
        Some(&json!(10))
    );
    assert_eq!(
        main_state.get(&StateKey::new(StateScope::Session, "app", "items")),
        Some(&json!(["a"]))
    );
}

fn assert_non_main_branch_mutations_preserve_active_branch<S: SessionStore>(store: &S) {
    let session = store.create().unwrap();
    let m1 = store.append(&session.id, msg("main-1")).unwrap();
    let m2 = store.append(&session.id, msg("main-2")).unwrap();

    let feature_init = store
        .commit_batch(
            &session.id,
            None,
            "feature",
            vec![msg("feature-1")],
            Some(&m1.id),
            None,
            DurabilityLevel::Process,
        )
        .unwrap();
    let f1 = feature_init.entries[0].clone();

    let f2 = store.append(&session.id, msg("feature-2")).unwrap();
    assert_eq!(f2.parent_id.as_deref(), Some(f1.id.as_str()));

    let f3 = store
        .append_transaction(&session.id, &mut |loaded| {
            assert_eq!(loaded.branch_id, "feature");
            assert_eq!(loaded.leaf.as_deref(), Some(f2.id.as_str()));
            Ok(Some(msg("feature-3")))
        })
        .unwrap()
        .expect("transaction entry");
    assert_eq!(f3.parent_id.as_deref(), Some(f2.id.as_str()));

    let commits_before_fork = store.load(&session.id).unwrap().commits.len();
    let forked = store.fork(&session.id, &f1.id).unwrap();
    assert_eq!(forked.branch_id, "feature");
    assert_eq!(forked.leaf.as_deref(), Some(f1.id.as_str()));
    assert_eq!(
        forked.commits.len(),
        commits_before_fork + 1,
        "fork must include the new CommitRecord in the returned Session"
    );
    let fork_commit = forked.commits.last().expect("fork commit recorded");
    assert_eq!(fork_commit.branch_id, "feature");
    assert_eq!(fork_commit.head.as_deref(), Some(f1.id.as_str()));

    let f4 = store
        .fork_and_append(&session.id, &f1.id, msg("feature-4"))
        .unwrap();
    assert_eq!(f4.parent_id.as_deref(), Some(f1.id.as_str()));

    let f5 = store
        .fork_checked(&session.id, Some(&f4.id), &f4.id, Some(msg("feature-5")))
        .unwrap()
        .expect("fork_checked entry");
    assert_eq!(f5.parent_id.as_deref(), Some(f4.id.as_str()));

    store.set_leaf(&session.id, &f4.id).unwrap();
    let f6 = store
        .append_from(&session.id, &f4.id, msg("feature-6"))
        .unwrap();
    assert_eq!(f6.parent_id.as_deref(), Some(f4.id.as_str()));

    let before_blank = store.load(&session.id).unwrap();
    let blank_err = store
        .commit_batch(
            &session.id,
            None,
            "   ",
            vec![msg("must-not-persist")],
            None,
            None,
            DurabilityLevel::Process,
        )
        .unwrap_err();
    assert_eq!(blank_err.kind, ErrorKind::Session);

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.commit_seq, before_blank.commit_seq);
    assert_eq!(loaded.entries.len(), before_blank.entries.len());
    assert_eq!(loaded.branch_id, "feature");
    assert_eq!(loaded.leaf.as_deref(), Some(f6.id.as_str()));
    assert_eq!(
        loaded.branches.get(DEFAULT_BRANCH_ID),
        Some(&Some(m2.id.clone())),
        "main branch head must remain untouched while mutating feature"
    );
    assert_eq!(loaded.branches.get("feature"), Some(&Some(f6.id.clone())));
    assert_eq!(
        project_model(&loaded).unwrap().messages,
        vec![
            Message::user("main-1"),
            Message::user("feature-1"),
            Message::user("feature-4"),
            Message::user("feature-6"),
        ]
    );
    assert_eq!(project_client(&loaded).unwrap().branch_id, "feature");
    for commit in &loaded.commits[2..] {
        assert_eq!(commit.branch_id, "feature");
    }
}

fn assert_three_pure_projections_agree<S: SessionStore>(store: &S) {
    let session = store.create().unwrap();
    store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![
                msg("hello"),
                EntryKind::SessionMetadata {
                    namespace: "host".to_string(),
                    key: "label".to_string(),
                    value: json!("hidden"),
                },
                state_delta_entry(
                    &session.id,
                    DEFAULT_BRANCH_ID,
                    CommitSeq::ZERO,
                    CommitSeq::new(1),
                    "ns",
                    "flag",
                    StateOperation::Set(json!(true)),
                ),
                msg("world"),
            ],
            None,
            None,
            DurabilityLevel::Process,
        )
        .unwrap();

    let loaded = store.load(&session.id).unwrap();
    let model = project_model(&loaded).expect("project_model");
    assert_eq!(model.branch_id, DEFAULT_BRANCH_ID);
    assert_eq!(model.commit_seq, CommitSeq::new(1));
    assert_eq!(
        model.messages,
        vec![Message::user("hello"), Message::user("world")]
    );
    assert_eq!(model.active_compaction_id, None);

    let client = project_client(&loaded).unwrap();
    assert_eq!(client.branch_id, DEFAULT_BRANCH_ID);
    assert_eq!(client.commit_seq, CommitSeq::new(1));
    assert_eq!(client.writer_epoch, loaded.writer_epoch);
    assert_eq!(client.head, loaded.leaf);
    assert_eq!(client.messages, model.messages);
    assert!(client.pending_interactions.is_empty());
    assert_eq!(
        client
            .state
            .get(&StateKey::new(StateScope::Session, "ns", "flag")),
        Some(&json!(true))
    );

    let audit = project_audit(&loaded);
    assert_eq!(audit.session_id, session.id);
    assert_eq!(audit.commit_seq, CommitSeq::new(1));
    assert_eq!(audit.entries.len(), 4);
    assert_eq!(audit.commits.len(), 1);
}

fn assert_legacy_bare_jsonl_conversion<S: SessionStore>(_store: &S) {
    let bare = concat!(
        r#"{"id":"e1","v":2,"type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        "\n",
        r#"{"type":"leaf","leafId":"e1"}"#,
        "\n",
        r#"{"id":"e2","parentId":"e1","v":2,"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"yo"}]}}"#,
        "\n",
        r#"{"type":"leaf","leafId":"e2"}"#,
        "\n",
    );
    let legacy = read_bare_jsonl("legacy-1", bare).unwrap();
    assert_eq!(legacy.entries.len(), 2);
    assert_eq!(legacy.leaf.as_deref(), Some("e2"));

    let converted = convert_bare_jsonl_to_committed("legacy-1", bare).unwrap();
    assert!(converted.contains(r#""type":"commit""#));
    assert!(!converted.contains(r#""type":"leaf""#));
}

/// Run file-backed crash-tail truncation and mid-file corruption conformance
/// tests under `root`.
pub fn run_file_session_store_crash_conformance(root: &Path) {
    fs::create_dir_all(root).unwrap();
    let store = FileSessionStore::new(root);

    // 1. Truncate commit 2 (with multi-byte UTF-8) at EVERY single byte offset.
    let session = store.create().unwrap();
    let path = store.session_path(&session.id);
    store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![msg("commit-one-baseline")],
            None,
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    let commit1_bytes = fs::read(&path).unwrap();

    store
        .commit_batch(
            &session.id,
            None,
            DEFAULT_BRANCH_ID,
            vec![
                msg("commit-two-café-日本語-🦀"),
                msg("commit-two-second-entry-🚀"),
            ],
            None,
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    let full_bytes = fs::read(&path).unwrap();
    assert!(full_bytes.len() > commit1_bytes.len());

    for cut in commit1_bytes.len()..full_bytes.len() {
        fs::write(&path, &full_bytes[..cut]).unwrap();
        let recovered = store.load(&session.id).unwrap_or_else(|err| {
            panic!("truncation at byte offset {cut} failed to recover: {err}")
        });
        assert_eq!(
            recovered.entries.len(),
            1,
            "partial commit 2 leaked at byte offset {cut}"
        );
        assert_eq!(
            recovered.commit_seq,
            CommitSeq::new(1),
            "commit_seq moved past commit 1 at byte offset {cut}"
        );
        assert_eq!(
            recovered.project().unwrap(),
            vec![Message::user("commit-one-baseline")]
        );
    }

    // Subsequent commit after a mid-UTF-8 cut must repair cleanly without gluing lines.
    let mid_cut = commit1_bytes.len()
        + full_bytes[commit1_bytes.len()..]
            .iter()
            .position(|&b| b >= 0xC0)
            .expect("multibyte UTF-8 present")
        + 1;
    fs::write(&path, &full_bytes[..mid_cut]).unwrap();
    let repaired = store
        .append(&session.id, msg("commit-after-crash"))
        .unwrap();
    let after = store.load(&session.id).unwrap();
    assert_eq!(after.entries.len(), 2);
    assert_eq!(after.entries[1].id, repaired.id);
    assert_eq!(after.commit_seq, CommitSeq::new(2));
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.ends_with('\n'));
    assert!(
        raw.lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
    );

    // 2. Mid-file corruption must fail closed.
    let corrupt_mid = store.create().unwrap();
    let cpath = store.session_path(&corrupt_mid.id);
    store.append(&corrupt_mid.id, msg("first")).unwrap();
    let mut mid_contents = fs::read_to_string(&cpath).unwrap();
    store.append(&corrupt_mid.id, msg("second")).unwrap();
    let tail_contents = fs::read_to_string(&cpath).unwrap();
    let second_part = &tail_contents[mid_contents.len()..];
    mid_contents.push_str("{corrupt\n");
    mid_contents.push_str(second_part);
    fs::write(&cpath, mid_contents).unwrap();
    assert_eq!(
        store.load(&corrupt_mid.id).unwrap_err().kind,
        ErrorKind::Session
    );

    // 3. Missing record_ids must fail closed.
    let bad_ids = store.create().unwrap();
    let bpath = store.session_path(&bad_ids.id);
    store.append(&bad_ids.id, msg("entry")).unwrap();
    let mut val: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&bpath).unwrap().lines().nth(1).unwrap()).unwrap();
    val["record_ids"] = json!([]);
    let entry_line = fs::read_to_string(&bpath)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    fs::write(&bpath, format!("{entry_line}\n{val}\n")).unwrap();
    assert_eq!(
        store.load(&bad_ids.id).unwrap_err().kind,
        ErrorKind::Session
    );

    // 4. Payload hash mismatch must fail closed.
    let bad_hash = store.create().unwrap();
    let hpath = store.session_path(&bad_hash.id);
    store.append(&bad_hash.id, msg("entry")).unwrap();
    let raw_hash = fs::read_to_string(&hpath).unwrap();
    let mut lines: Vec<String> = raw_hash.lines().map(str::to_string).collect();
    let mut commit_val: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
    commit_val["payload_hash"] =
        json!("sha256:0000000000000000000000000000000000000000000000000000000000000000");
    lines[1] = commit_val.to_string();
    fs::write(&hpath, lines.join("\n") + "\n").unwrap();
    assert_eq!(
        store.load(&bad_hash.id).unwrap_err().kind,
        ErrorKind::Session
    );

    // 5. Converted bare JSONL loads cleanly through FileSessionStore.
    let bare = concat!(
        r#"{"id":"e1","v":2,"type":"message","message":{"role":"user","content":[{"type":"text","text":"legacy-ok"}]}}"#,
        "\n",
        r#"{"type":"leaf","leafId":"e1"}"#,
        "\n",
    );
    let converted = convert_bare_jsonl_to_committed("migrated", bare).unwrap();
    fs::write(store.session_path("migrated"), converted).unwrap();
    let loaded = store.load("migrated").unwrap();
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(loaded.commit_seq, CommitSeq::new(1));
    assert_eq!(loaded.leaf.as_deref(), Some("e1"));
}
