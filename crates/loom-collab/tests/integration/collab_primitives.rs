use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::FileBlobStore;
use loom_collab::{
    ApprovalGateOutcome, ApprovalGateRequest, BOARD_POINTER_NAMESPACE, BoardFilter, BoardPointer,
    BoardPost, BoardStore, FileBoardStore, FileMilestoneIndex, HandoffDescriptor, MemoryBoardStore,
    MemoryMilestoneIndex, MentionTarget, MilestoneArtifactStore, SharedBoardService,
    approval_gate_to_interaction, find_board_pointers, parse_approval_gate_resolution,
    parse_mentions, parse_mentions_with_groups, record_board_pointer,
};
use loom_core::{InteractionKind, InteractionResolution, LoomError, Message};
use loom_session::{
    CompactionConfig, EntryKind, FileSessionStore, SessionStore, Summarizer, compact_session_forced,
};
use serde_json::json;
use tempfile::TempDir;

struct FixedSummarizer;

#[async_trait]
impl Summarizer for FixedSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("summary text".to_string())
    }
}

#[test]
fn mention_parser_ignores_emails_and_handles_groups_and_all() {
    let mentions = parse_mentions(
        "Hello @alice, ping @all and ignore a@b.com foo.bar@example.org plus (@bob). Dup @alice!",
    );
    assert_eq!(
        mentions,
        vec![
            MentionTarget::Member("alice".to_string()),
            MentionTarget::All,
            MentionTarget::Member("bob".to_string()),
        ]
    );

    let mut groups = std::collections::BTreeSet::new();
    groups.insert("reviewers".to_string());
    let with_groups = parse_mentions_with_groups("@reviewers check @worker-1 @all", &groups);
    assert_eq!(
        with_groups,
        vec![
            MentionTarget::Group("reviewers".to_string()),
            MentionTarget::Member("worker-1".to_string()),
            MentionTarget::All,
        ]
    );
}

#[tokio::test]
async fn file_board_store_validates_board_id_and_persists_posts_and_cursors() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(FileBoardStore::new(dir.path()));

    for bad in ["", ".", "..", "../escape", "a/b", "a\\b", ".hidden", "a..b"] {
        assert!(
            store.latest_seq(bad).await.is_err(),
            "expected reject for `{bad}`"
        );
    }

    let service = SharedBoardService::new(store.clone());
    service.register_member("scope-1", "coord").unwrap();
    service
        .register_group("scope-1", "workers", ["w1", "w2"])
        .unwrap();
    service.register_member("scope-1", "verifier").unwrap();

    type WakeRecord = (u64, Vec<String>);
    let woken: Arc<Mutex<Vec<WakeRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let woken_clone = Arc::clone(&woken);
    service.set_wake_hook(Some(Arc::new(
        move |post: &BoardPost, targets: &[String]| {
            woken_clone
                .lock()
                .unwrap()
                .push((post.seq, targets.to_vec()));
        },
    )));

    let p1 = service
        .post(
            "scope-1",
            "coord",
            "Kickoff @workers please sync (no email mail@example.com)",
            vec![],
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(p1.seq, 1);
    assert_eq!(
        p1.mentions,
        vec![MentionTarget::Group("workers".to_string())]
    );
    assert_eq!(p1.recipients, vec!["w1".to_string(), "w2".to_string()]);

    let p2 = service
        .post(
            "scope-1",
            "w1",
            "Ready for @verifier and @coord",
            vec![],
            Some(p1.seq),
            BTreeMap::from([("phase".to_string(), json!("check"))]),
        )
        .await
        .unwrap();
    assert_eq!(p2.seq, 2);

    let p3 = service
        .post(
            "scope-1",
            "verifier",
            "Status update for @all",
            vec![],
            Some(p2.seq),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(p3.seq, 3);

    // Self-mentions are excluded from wake callbacks.
    let wake_log = woken.lock().unwrap().clone();
    assert_eq!(
        wake_log,
        vec![
            (1, vec!["w1".to_string(), "w2".to_string()]),
            (2, vec!["coord".to_string(), "verifier".to_string()]),
            (
                3,
                vec!["coord".to_string(), "w1".to_string(), "w2".to_string()],
            ),
        ]
    );

    // Unread cursor and "New" divider calculation.
    service.set_cursor("scope-1", "w2", 1).await.unwrap();
    let view = service
        .posts_for_member("scope-1", "w2", &BoardFilter::default())
        .await
        .unwrap();
    assert_eq!(view.latest_seq, 3);
    assert_eq!(view.unread_count, 2);
    assert_eq!(view.unread_from_seq, Some(2));
    assert_eq!(view.posts.len(), 3);

    // Search/filter queries.
    let filtered = service
        .list_posts(
            "scope-1",
            &BoardFilter {
                query: Some("kickoff".to_string()),
                ..BoardFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].seq, 1);

    let by_mention = service
        .list_posts(
            "scope-1",
            &BoardFilter {
                mention: Some("@verifier".to_string()),
                ..BoardFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(by_mention.len(), 1);
    assert_eq!(by_mention[0].seq, 2);

    // Mention adjacency edges exclude self-loops.
    let edges = service.mention_adjacency("scope-1").await.unwrap();
    assert!(
        edges
            .iter()
            .any(|e| e.from == "coord" && e.to == "w1" && e.count == 1)
    );
    assert!(
        edges
            .iter()
            .any(|e| e.from == "coord" && e.to == "w2" && e.count == 1)
    );
    assert!(
        edges
            .iter()
            .any(|e| e.from == "w1" && e.to == "verifier" && e.count == 1)
    );
    assert!(
        edges
            .iter()
            .any(|e| e.from == "verifier" && e.to == "w1" && e.count == 1)
    );
    assert!(edges.iter().all(|e| e.from != e.to));

    // Reload from disk to confirm durable JSONL + atomic cursor JSON.
    let reloaded = FileBoardStore::new(dir.path());
    assert_eq!(reloaded.latest_seq("scope-1").await.unwrap(), 3);
    assert_eq!(
        reloaded
            .get_cursor("scope-1", "w2")
            .await
            .unwrap()
            .unwrap()
            .last_read_seq,
        1
    );
    assert!(dir.path().join("boards/scope-1.jsonl").is_file());
    assert!(dir.path().join("boards/scope-1.cursors.json").is_file());
}

#[tokio::test]
async fn board_posts_do_not_interfere_with_coordinator_compact_or_fork() {
    let dir = TempDir::new().unwrap();
    let sessions = FileSessionStore::new(dir.path().join("sessions"));
    let board_store = Arc::new(FileBoardStore::new(dir.path()));
    let board = SharedBoardService::new(board_store);

    let session = sessions.create().unwrap();
    let pointer = BoardPointer {
        board_id: "board-alpha".to_string(),
        scope_id: "scope-alpha".to_string(),
        title: "Alpha coordination".to_string(),
        created_at_ms: 1_700_000_000_000,
    };
    let pointer_entry = record_board_pointer(&sessions, &session.id, &pointer).unwrap();
    // Idempotent per board_id.
    let pointer_entry_again = record_board_pointer(&sessions, &session.id, &pointer).unwrap();
    assert_eq!(pointer_entry.id, pointer_entry_again.id);
    assert_eq!(
        match &pointer_entry.kind {
            EntryKind::Custom { namespace, .. } => namespace.as_deref(),
            _ => None,
        },
        Some(BOARD_POINTER_NAMESPACE)
    );

    let e1 = sessions
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("turn 1"),
            },
        )
        .unwrap();
    let e2 = sessions
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::assistant_text("reply 1"),
            },
        )
        .unwrap();
    let e3 = sessions
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("turn 2"),
            },
        )
        .unwrap();
    let expected_leaf = e3.id.clone();

    // Append board posts while coordinator compacts and forks.
    board
        .post(
            "board-alpha",
            "coord",
            "post 1",
            vec![],
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let after_post = sessions.load(&session.id).unwrap();
    assert_eq!(after_post.leaf.as_deref(), Some(expected_leaf.as_str()));

    let forked = sessions
        .fork_checked(
            &session.id,
            Some(&expected_leaf),
            &e1.id,
            Some(EntryKind::Message {
                message: Message::user("branched turn"),
            }),
        )
        .unwrap();
    assert!(forked.is_some());

    // Restore to e3 and run compaction while appending another board post.
    sessions.set_leaf(&session.id, &e3.id).unwrap();
    board
        .post(
            "board-alpha",
            "worker",
            "post 2",
            vec![],
            Some(1),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let compacted = compact_session_forced(
        &sessions,
        &session.id,
        &CompactionConfig {
            reserve_ratio: 0.2,
            keep_turns: 1,
            keep_recent_tokens: 0,
            ..CompactionConfig::new(1_000)
        },
        &FixedSummarizer,
    )
    .await
    .unwrap();
    assert!(compacted.is_some());

    let loaded = sessions.load(&session.id).unwrap();
    assert_eq!(find_board_pointers(&loaded), vec![pointer]);
    assert_ne!(e2.id, e1.id);
    assert_eq!(
        board
            .list_posts("board-alpha", &BoardFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn milestone_artifact_store_versions_and_reads_from_file_blob_store() {
    let dir = TempDir::new().unwrap();
    let blobs = Arc::new(FileBlobStore::for_dir(dir.path().join("blobs")));
    let index = Arc::new(FileMilestoneIndex::new(dir.path()));
    let store = MilestoneArtifactStore::new(blobs, index);

    let v1 = store
        .put_text(
            "scope-a",
            "spec",
            "document",
            "draft v1",
            Some("architect".to_string()),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let v2 = store
        .put_text(
            "scope-a",
            "spec",
            "document",
            "final v2",
            Some("reviewer".to_string()),
            BTreeMap::from([("approved".to_string(), json!(true))]),
        )
        .await
        .unwrap();
    let other = store
        .put_bytes(
            "scope-a",
            "summary",
            "report",
            b"binary-ish report".to_vec(),
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap();

    assert_eq!(v1.version, 1);
    assert_eq!(v2.version, 2);
    assert_eq!(other.version, 1);
    assert_eq!(
        store
            .get_latest("scope-a", "spec")
            .unwrap()
            .unwrap()
            .version,
        2
    );
    assert_eq!(
        store.get_version("scope-a", "spec", 1).unwrap().unwrap().id,
        v1.id
    );
    assert_eq!(store.list_history("scope-a", "spec").unwrap().len(), 2);
    let latest = store.list_latest("scope-a").unwrap();
    assert_eq!(latest.len(), 2);
    assert_eq!(latest[0].name, "spec");
    assert_eq!(latest[0].version, 2);
    assert_eq!(latest[1].name, "summary");

    let content = store.read_content(&v2).await.unwrap();
    assert_eq!(content, b"final v2");

    // Memory index matches same versioning contract.
    let mem_store = MilestoneArtifactStore::new(
        Arc::new(FileBlobStore::for_dir(dir.path().join("blobs-mem"))),
        Arc::new(MemoryMilestoneIndex::new()),
    );
    let mv1 = mem_store
        .put_text("s1", "plan", "text", "one", None, BTreeMap::new())
        .await
        .unwrap();
    let mv2 = mem_store
        .put_text("s1", "plan", "text", "two", None, BTreeMap::new())
        .await
        .unwrap();
    assert_eq!((mv1.version, mv2.version), (1, 2));
}

#[test]
fn approval_gate_round_trips_through_pending_interaction() {
    let req = ApprovalGateRequest {
        gate_id: "gate-1".to_string(),
        scope_id: "scope-1".to_string(),
        title: "Review Scope".to_string(),
        summary: "Confirm milestone plan before proceeding.".to_string(),
        artifact_refs: vec!["milestone:spec@v2".to_string()],
        options: vec![],
    };
    let interaction = approval_gate_to_interaction(&req);
    assert_eq!(interaction.id, "gate-1");
    assert_eq!(
        interaction.source_label.as_deref(),
        Some("approval_gate:scope-1")
    );
    match &interaction.kind {
        InteractionKind::UserInput {
            prompt, options, ..
        } => {
            assert!(prompt.contains("Review Scope"));
            assert!(prompt.contains("milestone:spec@v2"));
            assert_eq!(options, &vec!["approve", "reject", "request_revision"]);
        }
        other => panic!("expected UserInput, got {other:?}"),
    }

    assert_eq!(
        parse_approval_gate_resolution(&InteractionResolution::approved()).unwrap(),
        ApprovalGateOutcome::Approved
    );
    assert_eq!(
        parse_approval_gate_resolution(&InteractionResolution::denied(Some("nope".into())))
            .unwrap(),
        ApprovalGateOutcome::Rejected
    );
    assert_eq!(
        parse_approval_gate_resolution(&InteractionResolution::answered("approve")).unwrap(),
        ApprovalGateOutcome::Approved
    );
    assert_eq!(
        parse_approval_gate_resolution(&InteractionResolution::answered("reject")).unwrap(),
        ApprovalGateOutcome::Rejected
    );
    assert_eq!(
        parse_approval_gate_resolution(&InteractionResolution::answered(
            "revise: clarify edge cases"
        ))
        .unwrap(),
        ApprovalGateOutcome::RevisionRequested {
            feedback: "clarify edge cases".to_string()
        }
    );
    assert!(parse_approval_gate_resolution(&InteractionResolution::answered("   ")).is_err());
}

#[test]
fn handoff_descriptor_validates_and_round_trips_json() {
    let desc = HandoffDescriptor {
        from_session_id: "sess-1".to_string(),
        scope_id: "scope-1".to_string(),
        summary: "Hand off after phase 1".to_string(),
        constraints: vec!["keep API stable".to_string()],
        state_refs: vec!["blob:abc".to_string()],
        board_id: Some("board-1".to_string()),
        milestone_names: vec!["spec".to_string()],
        profile: Some("coordinator".to_string()),
        metadata: BTreeMap::from([("round".to_string(), json!(2))]),
    };
    desc.validate().unwrap();
    let encoded = serde_json::to_string(&desc).unwrap();
    let decoded: HandoffDescriptor = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, desc);

    let bad = HandoffDescriptor {
        board_id: Some("../bad".to_string()),
        ..desc
    };
    assert!(bad.validate().is_err());

    // Sanity check memory board store is also object-safe.
    let _dyn_store: Arc<dyn BoardStore> = Arc::new(MemoryBoardStore::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posts_for_member_returns_atomic_snapshot_under_concurrent_appends() {
    async fn assert_consistent(store: Arc<dyn BoardStore>, board_id: &str, total: usize) {
        let service = Arc::new(SharedBoardService::new(store));
        service.set_cursor(board_id, "reader", 5).await.unwrap();

        let writer = Arc::clone(&service);
        let board_for_writer = board_id.to_string();
        let write_task = tokio::spawn(async move {
            for i in 0..total {
                writer
                    .post(
                        &board_for_writer,
                        "worker",
                        format!("post {i}"),
                        vec![],
                        None,
                        BTreeMap::new(),
                    )
                    .await
                    .unwrap();
            }
        });

        let reader = Arc::clone(&service);
        let board_for_reader = board_id.to_string();
        let read_task = tokio::spawn(async move {
            let mut snapshots = 0usize;
            loop {
                let view = reader
                    .posts_for_member(&board_for_reader, "reader", &BoardFilter::default())
                    .await
                    .unwrap();
                let last_seq = view.posts.last().map_or(0, |post| post.seq);
                assert!(
                    last_seq <= view.latest_seq,
                    "snapshot saw post seq {last_seq} > latest_seq {}",
                    view.latest_seq
                );
                assert_eq!(view.posts.len() as u64, view.latest_seq);
                let expected_unread: Vec<u64> = view
                    .posts
                    .iter()
                    .filter(|post| post.seq > 5)
                    .map(|post| post.seq)
                    .collect();
                assert_eq!(view.unread_count, expected_unread.len());
                assert_eq!(view.unread_from_seq, expected_unread.first().copied());
                snapshots += 1;
                if view.latest_seq as usize >= total && snapshots >= 2 {
                    break;
                }
            }
        });

        write_task.await.unwrap();
        read_task.await.unwrap();
    }

    assert_consistent(Arc::new(MemoryBoardStore::new()), "mem-board", 80).await;
    let dir = TempDir::new().unwrap();
    assert_consistent(Arc::new(FileBoardStore::new(dir.path())), "file-board", 40).await;
}
