use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ErrorKind, LoomError, Message};
use loom_session::{
    EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    Summarizer, append_branch_summary, branch_messages_within_budget, branch_since,
    fork_with_summary, fork_with_summary_with_budget, summarize_branch,
    summarize_branch_with_budget,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-branch-test-{}-{}",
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

fn session_from(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session::from_entries("s", entries, leaf.map(str::to_string))
}

fn linear_session() -> Session {
    session_from(
        vec![
            message_entry("u1", None, Message::user("q1")),
            message_entry("a1", Some("u1"), Message::assistant_text("r1")),
            message_entry("u2", Some("a1"), Message::user("q2")),
            message_entry("a2", Some("u2"), Message::assistant_text("r2")),
        ],
        Some("a2"),
    )
}

struct MockSummarizer {
    seen: Mutex<Vec<Message>>,
    response: String,
}

impl MockSummarizer {
    fn new(response: impl Into<String>) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            response: response.into(),
        }
    }
}

#[async_trait]
impl Summarizer for MockSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        self.seen.lock().unwrap().extend_from_slice(messages);
        Ok(self.response.clone())
    }
}

#[test]
fn branch_since_returns_messages_strictly_after_ancestor() {
    let session = linear_session();
    assert_eq!(
        branch_since(&session, "a1").unwrap(),
        vec![Message::user("q2"), Message::assistant_text("r2")]
    );
    assert_eq!(
        branch_since(&session, "u1").unwrap(),
        vec![
            Message::assistant_text("r1"),
            Message::user("q2"),
            Message::assistant_text("r2"),
        ]
    );
    // Ancestor is the leaf: empty branch.
    assert_eq!(branch_since(&session, "a2").unwrap(), Vec::<Message>::new());
}

#[test]
fn branch_since_errors_for_unknown_or_off_path_ancestor() {
    let mut entries = linear_session().entries;
    entries.push(message_entry("u3", Some("a1"), Message::user("other")));
    let session = session_from(entries, Some("a2"));

    for ancestor in ["ghost", "u3"] {
        match branch_since(&session, ancestor) {
            Err(LoomError {
                kind: ErrorKind::Session,
                message: msg,
                ..
            }) => {
                assert!(msg.contains(ancestor), "{msg}");
                assert!(msg.contains("not on path"), "{msg}");
            }
            other => panic!("expected session error, got {other:?}"),
        }
    }
}

#[test]
fn branch_since_projects_branch_summaries_and_compaction_boundaries() {
    let entries = vec![
        message_entry("u1", None, Message::user("q1")),
        SessionEntry::new(
            "b1",
            Some("u1".to_string()),
            EntryKind::BranchSummary {
                summary: "earlier work".to_string(),
                from_leaf: None,
            },
        ),
        message_entry("a1", Some("b1"), Message::assistant_text("r1")),
        SessionEntry::new(
            "c1",
            Some("a1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "b1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("a1".to_string()),
            },
        ),
        message_entry("u2", Some("c1"), Message::user("q2")),
    ];
    let session = session_from(entries, Some("u2"));
    assert_eq!(
        branch_since(&session, "u1").unwrap(),
        vec![
            Message::user("[compaction summary]\nS"),
            Message::assistant_text("r1"),
            Message::user("q2"),
        ]
    );
}

#[test]
fn summarize_branch_uses_branch_messages_and_rejects_empty() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q1"),
            },
        )
        .unwrap();
    store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("r1"),
            },
        )
        .unwrap();
    let a1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("r2"),
            },
        )
        .unwrap();

    let summarizer = MockSummarizer::new("BRANCH SUMMARY");
    let summary = block_on(summarize_branch(&store, &id, &u1.id, &summarizer)).unwrap();
    assert_eq!(summary, "BRANCH SUMMARY");
    assert_eq!(
        *summarizer.seen.lock().unwrap(),
        vec![Message::assistant_text("r1"), Message::assistant_text("r2")]
    );

    // Ancestor is the leaf: no branch messages.
    let summarizer = MockSummarizer::new("UNUSED");
    match block_on(summarize_branch(&store, &id, &a1.id, &summarizer)) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert_eq!(msg, "no branch messages to summarize"),
        other => panic!("expected empty branch error, got {other:?}"),
    }
    assert!(summarizer.seen.lock().unwrap().is_empty());

    // Empty summary is rejected.
    let empty = MockSummarizer::new("   ");
    match block_on(summarize_branch(&store, &id, &u1.id, &empty)) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert_eq!(msg, "summarizer returned an empty summary"),
        other => panic!("expected empty summary error, got {other:?}"),
    }
}

#[test]
fn append_branch_summary_verifies_from_leaf_and_appends() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("q1"),
            },
        )
        .unwrap();

    let entry = append_branch_summary(&store, &id, "did work", Some(&u1.id)).unwrap();
    assert_eq!(entry.parent_id.as_deref(), Some(u1.id.as_str()));
    assert_eq!(
        entry.kind,
        EntryKind::BranchSummary {
            summary: "did work".to_string(),
            from_leaf: Some(u1.id.clone()),
        }
    );

    let none = append_branch_summary(&store, &id, "no origin", None).unwrap();
    assert_eq!(
        none.kind,
        EntryKind::BranchSummary {
            summary: "no origin".to_string(),
            from_leaf: None,
        }
    );
    assert_eq!(none.parent_id.as_deref(), Some(entry.id.as_str()));

    let before = store.load(&id).unwrap().entries.len();
    match append_branch_summary(&store, &id, "bad", Some("ghost")) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert!(msg.contains("ghost"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    assert_eq!(store.load(&id).unwrap().entries.len(), before);
}

fn append_messages(store: &FileSessionStore, id: &str, messages: &[Message]) -> Vec<SessionEntry> {
    messages
        .iter()
        .map(|message| {
            store
                .append(
                    id,
                    EntryKind::Message {
                        message: message.clone(),
                    },
                )
                .unwrap()
        })
        .collect()
}

/// Simulates a concurrent branch switch in the window between `load` and the
/// subsequent append by moving the leaf after returning the loaded snapshot.
struct ForkOnLoadStore {
    inner: FileSessionStore,
    fork_target: EntryId,
    mutated: Mutex<bool>,
}

impl SessionStore for ForkOnLoadStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        let session = self.inner.load(id)?;
        let mutate = {
            let mut mutated = self.mutated.lock().unwrap();
            let was_mutated = *mutated;
            *mutated = true;
            !was_mutated
        };
        if mutate {
            self.inner.fork(id, &self.fork_target)?;
        }
        Ok(session)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.inner.append_transaction(id, decide)
    }
}

#[test]
fn append_branch_summary_rejects_concurrent_leaf_change() {
    let tmp = TempDir::new();
    let inner = FileSessionStore::new(tmp.path().join("sessions"));
    let id = inner.create().unwrap().id;
    let entries = append_messages(
        &inner,
        &id,
        &[
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
        ],
    );
    let u1 = &entries[0];
    let store = ForkOnLoadStore {
        inner,
        fork_target: u1.id.clone(),
        mutated: Mutex::new(false),
    };

    let error = append_branch_summary(&store, &id, "stale summary", Some(&u1.id))
        .expect_err("concurrent leaf change must abort the summary append");
    assert_eq!(error.kind, ErrorKind::Session, "{error:?}");
    let after = store.inner.load(&id).unwrap();
    assert_eq!(after.leaf.as_deref(), Some(u1.id.as_str()));
    assert_eq!(after.entries.len(), entries.len());
    assert!(
        after
            .entries
            .iter()
            .all(|entry| !matches!(entry.kind, EntryKind::BranchSummary { .. })),
        "stale summary must not be appended at the new leaf: {:?}",
        after.entries
    );
}

#[test]
fn fork_with_summary_attaches_summary_under_fork_point_and_projects_it() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    let entries = append_messages(
        &store,
        &id,
        &[
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
            Message::assistant_text("r2"),
        ],
    );
    let a1 = &entries[1];
    let a2 = &entries[3];

    let summarizer = MockSummarizer::new("ABANDONED WORK");
    let outcome = block_on(fork_with_summary(&store, &id, &a1.id, &summarizer)).unwrap();
    assert_eq!(
        *summarizer.seen.lock().unwrap(),
        vec![Message::user("q2"), Message::assistant_text("r2")]
    );
    let summary_entry = outcome.summary_entry.clone().expect("summary entry");
    assert_eq!(summary_entry.parent_id.as_deref(), Some(a1.id.as_str()));
    assert_eq!(
        summary_entry.kind,
        EntryKind::BranchSummary {
            summary: "ABANDONED WORK".to_string(),
            from_leaf: Some(a2.id.clone()),
        }
    );
    assert_eq!(outcome.leaf, summary_entry.id);

    let reloaded = store.load(&id).unwrap();
    assert_eq!(reloaded.leaf.as_deref(), Some(summary_entry.id.as_str()));
    let fork_children = reloaded.children(Some(&a1.id));
    assert_eq!(fork_children.len(), 2);
    assert_eq!(fork_children[1].id, summary_entry.id);
    assert_eq!(
        reloaded.project().unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("[branch summary]\nABANDONED WORK"),
        ]
    );
}

#[test]
fn fork_with_summary_at_current_leaf_skips_summary() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    let entries = append_messages(
        &store,
        &id,
        &[Message::user("q1"), Message::assistant_text("r1")],
    );
    let a1 = &entries[1];
    let before = store.load(&id).unwrap();

    let summarizer = MockSummarizer::new("UNUSED");
    let outcome = block_on(fork_with_summary(&store, &id, &a1.id, &summarizer)).unwrap();
    assert!(outcome.summary_entry.is_none());
    assert_eq!(outcome.leaf, a1.id);
    assert!(summarizer.seen.lock().unwrap().is_empty());
    let reloaded = store.load(&id).unwrap();
    assert_eq!(reloaded.entries, before.entries);
    assert_eq!(reloaded.leaf.as_deref(), Some(a1.id.as_str()));
}

#[test]
fn fork_with_summary_errors_for_unknown_entry() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    append_messages(
        &store,
        &id,
        &[Message::user("q1"), Message::assistant_text("r1")],
    );
    let before = store.load(&id).unwrap();

    let summarizer = MockSummarizer::new("UNUSED");
    match block_on(fork_with_summary(&store, &id, "ghost", &summarizer)) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert!(msg.contains("ghost"), "{msg}"),
        other => panic!("expected session error, got {other:?}"),
    }
    assert!(summarizer.seen.lock().unwrap().is_empty());
    assert_eq!(store.load(&id).unwrap(), before);
}

#[test]
fn fork_with_summary_empty_summary_errors_without_moving_leaf() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    let entries = append_messages(
        &store,
        &id,
        &[
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
        ],
    );
    let u1 = &entries[0];
    let before = store.load(&id).unwrap();

    let summarizer = MockSummarizer::new("   ");
    match block_on(fork_with_summary(&store, &id, &u1.id, &summarizer)) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => assert_eq!(msg, "summarizer returned an empty summary"),
        other => panic!("expected empty summary error, got {other:?}"),
    }
    assert_eq!(
        *summarizer.seen.lock().unwrap(),
        vec![Message::assistant_text("r1"), Message::user("q2")]
    );
    assert_eq!(store.load(&id).unwrap(), before);
}

struct FailingAppendStore {
    inner: FileSessionStore,
}

impl SessionStore for FailingAppendStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<loom_session::SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        if matches!(kind, EntryKind::BranchSummary { .. }) {
            return Err(LoomError::session("injected append failure"));
        }
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &loom_session::EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &loom_session::EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }
}

#[test]
fn fork_with_summary_append_failure_leaves_leaf_unchanged() {
    let tmp = TempDir::new();
    let root = tmp.path().join("sessions");
    let inner = FileSessionStore::new(root);
    let id = inner.create().unwrap().id;
    let entries = append_messages(
        &inner,
        &id,
        &[
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
            Message::assistant_text("r2"),
        ],
    );
    let a1 = &entries[1];
    let a2 = &entries[3];
    let store = FailingAppendStore { inner };

    let summarizer = MockSummarizer::new("ABANDONED WORK");
    let error = block_on(fork_with_summary(&store, &id, &a1.id, &summarizer)).unwrap_err();
    assert!(error.to_string().contains("injected append failure"));
    let reloaded = store.load(&id).unwrap();
    assert_eq!(reloaded.leaf.as_deref(), Some(a2.id.as_str()));
    assert_eq!(reloaded.entries.len(), entries.len());
    assert_eq!(
        reloaded.project().unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
            Message::assistant_text("r2"),
        ]
    );
}

#[test]
fn fork_with_summary_skips_summary_when_tail_has_no_messages() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    let u1 = append_messages(&store, &id, &[Message::user("q1")])
        .pop()
        .unwrap();
    let leaf_change = store
        .append(
            &id,
            EntryKind::ModelChange {
                model: "m".to_string(),
                provider: None,
            },
        )
        .unwrap();
    let before = store.load(&id).unwrap();
    assert_eq!(before.leaf.as_deref(), Some(leaf_change.id.as_str()));

    let summarizer = MockSummarizer::new("UNUSED");
    let outcome = block_on(fork_with_summary(&store, &id, &u1.id, &summarizer)).unwrap();
    assert!(outcome.summary_entry.is_none());
    assert_eq!(outcome.leaf, u1.id);
    assert!(summarizer.seen.lock().unwrap().is_empty());
    let after = store.load(&id).unwrap();
    assert_eq!(after.entries, before.entries);
    assert_eq!(after.leaf.as_deref(), Some(u1.id.as_str()));
}

struct MutatingSummarizer {
    store: std::sync::Arc<FileSessionStore>,
    id: String,
}

#[async_trait]
impl Summarizer for MutatingSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.store.append(
            &self.id,
            EntryKind::Message {
                message: Message::user("concurrent"),
            },
        )?;
        Ok("summary".to_string())
    }
}

#[test]
fn fork_with_summary_rejects_concurrent_branch_change() {
    let tmp = TempDir::new();
    let store = std::sync::Arc::new(FileSessionStore::new(tmp.path().join("sessions")));
    let id = store.create().unwrap().id;
    let entries = append_messages(
        &store,
        &id,
        &[
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
        ],
    );
    let u1 = &entries[0];
    let summarizer = MutatingSummarizer {
        store: store.clone(),
        id: id.clone(),
    };
    let error = block_on(fork_with_summary(store.as_ref(), &id, &u1.id, &summarizer))
        .expect_err("concurrent branch change must abort the fork");
    assert_eq!(error.kind, ErrorKind::Session, "{error:?}");
    let after = store.load(&id).unwrap();
    assert!(
        after
            .entries
            .iter()
            .all(|entry| !matches!(entry.kind, EntryKind::BranchSummary { .. })),
        "stale summary must not be appended: {:?}",
        after.entries
    );
    let path = after.current_path().unwrap();
    assert!(path.iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::Message { message } if message == &Message::user("concurrent")
    )));
}

#[test]
fn branch_messages_within_budget_keeps_newest_messages_in_order() {
    let text = "x".repeat(400);
    let messages = vec![
        Message::user(format!("u1{text}")),
        Message::assistant_text(format!("a1{text}")),
        Message::user(format!("u2{text}")),
        Message::assistant_text(format!("a2{text}")),
    ];
    // Each message is ~100 tokens; only the newest two fit in 250.
    assert_eq!(
        branch_messages_within_budget(&messages, Some(250)),
        vec![messages[2].clone(), messages[3].clone()]
    );
    assert_eq!(branch_messages_within_budget(&messages, Some(0)), messages);
    assert_eq!(branch_messages_within_budget(&messages, None), messages);
    assert!(branch_messages_within_budget(&messages, Some(50)).is_empty());
}

#[test]
fn branch_messages_within_budget_keeps_leading_summary_within_grace() {
    let text = "x".repeat(400);
    let messages = vec![
        Message::user("[compaction summary]\nold"),
        Message::user(format!("u1{text}")),
        Message::assistant_text(format!("a1{text}")),
    ];
    // Newest two messages take ~201 tokens of a 220 budget; the tiny summary
    // still fits inside the 90% grace threshold.
    let selected = branch_messages_within_budget(&messages, Some(220));
    assert_eq!(
        selected,
        vec![
            Message::user("[compaction summary]\nold"),
            messages[1].clone(),
            messages[2].clone(),
        ]
    );
}

#[test]
fn summarize_branch_with_budget_trims_messages_and_fork_uses_budget() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    let text = "x".repeat(400);
    let entries = append_messages(
        &store,
        &id,
        &[
            Message::user(format!("u1{text}")),
            Message::assistant_text(format!("a1{text}")),
            Message::user(format!("u2{text}")),
            Message::assistant_text(format!("a2{text}")),
        ],
    );
    let u1 = &entries[0];

    let summarizer = MockSummarizer::new("TRIMMED");
    let summary = block_on(summarize_branch_with_budget(
        &store,
        &id,
        &u1.id,
        Some(250),
        &summarizer,
    ))
    .unwrap();
    assert_eq!(summary, "TRIMMED");
    assert_eq!(
        *summarizer.seen.lock().unwrap(),
        vec![
            Message::user(format!("u2{text}")),
            Message::assistant_text(format!("a2{text}")),
        ]
    );

    let a1 = &entries[1];
    let summarizer = MockSummarizer::new("FORK TRIMMED");
    let outcome = block_on(fork_with_summary_with_budget(
        &store,
        &id,
        &a1.id,
        Some(250),
        &summarizer,
    ))
    .unwrap();
    assert!(outcome.summary_entry.is_some());
    assert_eq!(
        *summarizer.seen.lock().unwrap(),
        vec![
            Message::user(format!("u2{text}")),
            Message::assistant_text(format!("a2{text}")),
        ]
    );
}

#[test]
fn budget_excluding_all_branch_messages_uses_placeholder_summary() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    let text = "x".repeat(400);
    let entries = append_messages(
        &store,
        &id,
        &[
            Message::user(format!("u1{text}")),
            Message::assistant_text(format!("a1{text}")),
            Message::user(format!("u2{text}")),
            Message::assistant_text(format!("a2{text}")),
        ],
    );
    let u1 = &entries[0];
    let a1 = &entries[1];
    let a2 = &entries[3];

    // Every tail message is ~100 tokens, so a 50-token budget filters all of
    // them out even though the abandoned branch itself is non-empty.
    let summarizer = MockSummarizer::new("UNUSED");
    let summary = block_on(summarize_branch_with_budget(
        &store,
        &id,
        &u1.id,
        Some(50),
        &summarizer,
    ))
    .unwrap();
    assert_eq!(summary, "No content to summarize");
    assert!(summarizer.seen.lock().unwrap().is_empty());

    let outcome = block_on(fork_with_summary_with_budget(
        &store,
        &id,
        &a1.id,
        Some(50),
        &summarizer,
    ))
    .unwrap();
    let summary_entry = outcome.summary_entry.expect("placeholder summary entry");
    assert_eq!(summary_entry.parent_id.as_deref(), Some(a1.id.as_str()));
    assert_eq!(
        summary_entry.kind,
        EntryKind::BranchSummary {
            summary: "No content to summarize".to_string(),
            from_leaf: Some(a2.id.clone()),
        }
    );
    assert_eq!(outcome.leaf, summary_entry.id);
    assert!(summarizer.seen.lock().unwrap().is_empty());
}
