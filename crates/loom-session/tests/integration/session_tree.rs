use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ErrorKind, LoomError, Message};
use loom_session::{
    EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, Summarizer, session_tree,
    switch_leaf, switch_leaf_with_summary,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-tree-test-{}-{}",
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

    fn seen(&self) -> Vec<Message> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Summarizer for MockSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        self.seen.lock().unwrap().extend_from_slice(messages);
        Ok(self.response.clone())
    }
}

fn session_with(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session::from_entries("s", entries, leaf.map(str::to_string))
}

fn message_entry(id: &str, parent: Option<&str>, message: Message) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Message { message },
    )
}

fn line_count(store: &FileSessionStore, id: &str) -> usize {
    fs::read_to_string(store.session_path(id))
        .unwrap()
        .lines()
        .count()
}

fn seeded_session() -> (TempDir, FileSessionStore, String, Vec<String>) {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let mut ids = Vec::new();
    let u1 = store
        .append(
            &created.id,
            EntryKind::Message {
                message: Message::user("q1"),
            },
        )
        .unwrap();
    ids.push(u1.id.clone());
    let a1 = store
        .append(
            &created.id,
            EntryKind::Message {
                message: Message::assistant_text("r1"),
            },
        )
        .unwrap();
    ids.push(a1.id.clone());
    let u2 = store
        .append(
            &created.id,
            EntryKind::Message {
                message: Message::user("q2"),
            },
        )
        .unwrap();
    ids.push(u2.id.clone());
    let a2 = store
        .append(
            &created.id,
            EntryKind::Message {
                message: Message::assistant_text("r2"),
            },
        )
        .unwrap();
    ids.push(a2.id);
    (dir, store, created.id, ids)
}

#[test]
fn tree_marks_active_path_and_entry_metadata() {
    let session = session_with(
        vec![
            message_entry("u1", None, Message::user("  hello\n  world  ")),
            SessionEntry::new(
                "m1",
                Some("u1".into()),
                EntryKind::ModelChange {
                    model: "claude".into(),
                    provider: Some("anthropic".into()),
                },
            ),
            SessionEntry::new(
                "name1",
                Some("m1".into()),
                EntryKind::Custom {
                    data: serde_json::json!({"name": "my session"}),
                    namespace: Some("session".into()),
                },
            ),
            message_entry("a1", Some("name1"), Message::assistant_text("reply")),
            SessionEntry::new(
                "u2",
                Some("a1".into()),
                EntryKind::Message {
                    message: Message::user("branch"),
                },
            ),
            SessionEntry::new(
                "bs1",
                Some("u2".into()),
                EntryKind::BranchSummary {
                    summary: "abandoned\r\ntail".into(),
                    from_leaf: Some("u2".into()),
                },
            ),
            SessionEntry::new(
                "c1",
                Some("a1".into()),
                EntryKind::Compaction {
                    summary: "compacted branch".into(),
                    replaces_up_to: "a1".into(),
                    tokens_before: None,
                    first_kept_entry_id: Some("a1".into()),
                },
            ),
            SessionEntry::new(
                "u3",
                Some("c1".into()),
                EntryKind::Message {
                    message: Message::user("after compaction"),
                },
            ),
        ],
        Some("bs1"),
    );

    let tree = session_tree(&session).unwrap();
    assert_eq!(tree.leaf.as_deref(), Some("bs1"));
    assert_eq!(
        tree.active_path,
        vec!["u1", "m1", "name1", "a1", "u2", "bs1"]
    );
    assert_eq!(tree.nodes.len(), 8);

    let u1 = &tree.nodes[0];
    assert_eq!(u1.id, "u1");
    assert_eq!(u1.parent_id, None);
    assert_eq!(u1.kind, "message");
    assert_eq!(u1.role.as_deref(), Some("user"));
    assert_eq!(u1.label.as_deref(), Some("hello world"));
    assert_eq!(u1.summary, None);
    assert!(u1.on_path);

    let model = &tree.nodes[1];
    assert_eq!(model.kind, "model_change");
    assert_eq!(model.role, None);
    assert_eq!(model.label.as_deref(), Some("model: claude"));
    assert!(model.on_path);

    let name = &tree.nodes[2];
    assert_eq!(name.kind, "custom");
    assert_eq!(name.label.as_deref(), Some("my session"));
    assert!(name.on_path);

    let branch_summary = &tree.nodes[5];
    assert_eq!(branch_summary.kind, "branch_summary");
    assert_eq!(branch_summary.label.as_deref(), Some("abandoned tail"));
    assert_eq!(branch_summary.summary.as_deref(), Some("abandoned\r\ntail"));
    assert!(branch_summary.on_path);

    let compaction = &tree.nodes[6];
    assert_eq!(compaction.kind, "compaction");
    assert_eq!(compaction.summary.as_deref(), Some("compacted branch"));
    assert!(!compaction.on_path);
    assert_eq!(compaction.parent_id.as_deref(), Some("a1"));
    assert!(!tree.nodes[7].on_path);
}

#[test]
fn tree_of_empty_session_has_no_leaf_or_path() {
    let tree = session_tree(&session_with(Vec::new(), None)).unwrap();
    assert_eq!(tree.leaf, None);
    assert!(tree.active_path.is_empty());
    assert!(tree.nodes.is_empty());
}

#[test]
fn tree_labels_tool_results_thinking_and_prompt_snapshots() {
    let tool_result = Message::new(
        loom_core::Role::Tool,
        vec![
            loom_core::ContentBlock::ToolResult {
                tool_call_id: "call-1".into(),
                tool_name: Some("read".into()),
                content: vec![loom_core::ContentBlock::Text {
                    text: "file contents".into(),
                }],
                is_error: false,
                synthetic: false,
                failure: None,
            },
            loom_core::ContentBlock::ToolResult {
                tool_call_id: "call-2".into(),
                tool_name: Some("bash".into()),
                content: Vec::new(),
                is_error: true,
                synthetic: false,
                failure: None,
            },
        ],
    );
    let thinking = Message::new(
        loom_core::Role::Assistant,
        vec![loom_core::ContentBlock::Thinking {
            thinking: "consider the tree".into(),
            signature: None,
        }],
    );
    let session = session_with(
        vec![
            message_entry("t1", None, tool_result),
            message_entry("a1", Some("t1"), thinking),
            SessionEntry::new(
                "p1",
                Some("a1".into()),
                EntryKind::PromptSnapshot {
                    prompt: "very long system prompt".into(),
                    sections: vec![],
                    tools: vec![],
                    changed_sections: None,
                    tools_changed: false,
                },
            ),
        ],
        Some("p1"),
    );
    let tree = session_tree(&session).unwrap();
    assert_eq!(tree.nodes[0].label.as_deref(), Some("file contents"));
    assert_eq!(tree.nodes[1].label.as_deref(), Some("consider the tree"));
    assert_eq!(
        tree.nodes[2].label.as_deref(),
        Some("system prompt (0 sections)")
    );
    assert!(
        tree.nodes
            .iter()
            .all(|node| !node.label.as_deref().unwrap_or("").contains("very long"))
    );
}

#[test]
fn switch_leaf_is_append_only_and_rejects_unknown_targets() {
    let (dir, store, session_id, ids) = seeded_session();
    let before = line_count(&store, &session_id);

    let outcome = switch_leaf(&store, &session_id, &ids[2]).unwrap();
    assert_eq!(outcome.leaf, ids[2]);
    assert!(outcome.summary_entry.is_none());

    let loaded = store.load(&session_id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(ids[2].as_str()));
    assert_eq!(loaded.entries.len(), 4);
    assert_eq!(line_count(&store, &session_id), before + 1);
    assert_eq!(
        loaded.project().unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2")
        ]
    );
    // The abandoned tail remains addressable and append-only.
    assert_eq!(
        loaded.project_at(&ids[3]).unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
            Message::assistant_text("r2")
        ]
    );

    let lines_before_invalid = line_count(&store, &session_id);
    let err = switch_leaf(&store, &session_id, "missing-entry").unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("unknown session entry"));
    assert_eq!(line_count(&store, &session_id), lines_before_invalid);
    drop(dir);
}

#[test]
fn switch_leaf_with_summary_on_current_path_summarizes_tail() {
    let (_dir, store, session_id, ids) = seeded_session();
    let summarizer = MockSummarizer::new("switched summary");
    let outcome = block_on(switch_leaf_with_summary(
        &store,
        &session_id,
        &ids[1],
        &summarizer,
    ))
    .unwrap();

    assert_eq!(
        summarizer.seen(),
        vec![Message::user("q2"), Message::assistant_text("r2")]
    );
    let summary_entry = outcome.summary_entry.as_ref().unwrap();
    assert_eq!(summary_entry.parent_id.as_deref(), Some(ids[1].as_str()));
    assert_eq!(outcome.leaf, summary_entry.id);
    assert!(matches!(
        &summary_entry.kind,
        EntryKind::BranchSummary { summary, from_leaf }
            if summary == "switched summary" && from_leaf.as_deref() == Some(ids[3].as_str())
    ));

    let loaded = store.load(&session_id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(summary_entry.id.as_str()));
    assert_eq!(
        loaded.project().unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("[branch summary]\nswitched summary")
        ]
    );
}

#[test]
fn switch_leaf_with_summary_to_other_branch_summarizes_lca_tail() {
    let (dir, store, session_id, ids) = seeded_session();
    // Create an alternate branch from a1: a1 -> alt_u -> alt_a.
    store.fork(&session_id, &ids[1]).unwrap();
    let alt_u = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("alt q"),
            },
        )
        .unwrap();
    let alt_a = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::assistant_text("alt a"),
            },
        )
        .unwrap();
    let lines_before = line_count(&store, &session_id);

    let summarizer = MockSummarizer::new("alt summary");
    let outcome = block_on(switch_leaf_with_summary(
        &store,
        &session_id,
        &ids[3],
        &summarizer,
    ))
    .unwrap();

    assert_eq!(
        summarizer.seen(),
        vec![Message::user("alt q"), Message::assistant_text("alt a")]
    );
    let summary_entry = outcome.summary_entry.as_ref().unwrap();
    assert_eq!(summary_entry.parent_id.as_deref(), Some(ids[3].as_str()));
    assert_eq!(
        summary_entry.kind,
        EntryKind::BranchSummary {
            summary: "alt summary".into(),
            from_leaf: Some(alt_a.id.clone()),
        }
    );
    assert_ne!(alt_u.id, ids[2]);
    // One leaf pointer transition to the summary entry is all that was appended
    // beyond the prior branch entries.
    let loaded = store.load(&session_id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(summary_entry.id.as_str()));
    assert_eq!(line_count(&store, &session_id), lines_before + 2);
    assert_eq!(
        loaded.project().unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("q2"),
            Message::assistant_text("r2"),
            Message::user("[branch summary]\nalt summary")
        ]
    );

    // Original alternate branch stays intact.
    assert_eq!(
        loaded.project_at(&alt_a.id).unwrap(),
        vec![
            Message::user("q1"),
            Message::assistant_text("r1"),
            Message::user("alt q"),
            Message::assistant_text("alt a")
        ]
    );
    drop(dir);
}

#[test]
fn switch_leaf_summary_skips_same_leaf_descendant_and_unknown_target() {
    let (dir, store, session_id, ids) = seeded_session();
    let extended = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::assistant_text("r3"),
            },
        )
        .unwrap();

    // Target is already the leaf.
    let summarizer = MockSummarizer::new("should not be used");
    let outcome = block_on(switch_leaf_with_summary(
        &store,
        &session_id,
        &extended.id,
        &summarizer,
    ))
    .unwrap();
    assert!(outcome.summary_entry.is_none());
    assert_eq!(outcome.leaf, extended.id);
    assert!(summarizer.seen().is_empty());

    // Move away to an ancestor without a summary, then switch back to the
    // descendant: the abandoned branch from the current leaf has no tail.
    switch_leaf(&store, &session_id, &ids[1]).unwrap();
    let outcome = block_on(switch_leaf_with_summary(
        &store,
        &session_id,
        &extended.id,
        &summarizer,
    ))
    .unwrap();
    assert!(outcome.summary_entry.is_none());
    assert_eq!(outcome.leaf, extended.id);
    assert!(summarizer.seen().is_empty());

    let err = block_on(switch_leaf_with_summary(
        &store,
        &session_id,
        "not-an-entry",
        &summarizer,
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(summarizer.seen().is_empty());
    drop(dir);
}

#[test]
fn switch_leaf_with_compacted_abandoned_branch_keeps_summary_prefix() {
    let session = session_with(
        vec![
            message_entry("u1", None, Message::user("q1")),
            message_entry("a1", Some("u1"), Message::assistant_text("r1")),
            message_entry("u2", Some("a1"), Message::user("q2")),
            SessionEntry::new(
                "c1",
                Some("u2".into()),
                EntryKind::Compaction {
                    summary: "old summary".into(),
                    replaces_up_to: "u2".into(),
                    tokens_before: None,
                    first_kept_entry_id: Some("u2".into()),
                },
            ),
            message_entry("a2", Some("c1"), Message::assistant_text("r2")),
            message_entry("alt", Some("u1"), Message::user("alt")),
        ],
        Some("a2"),
    );
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    // Write the handcrafted session log directly as a commit envelope.
    let mut log = String::new();
    for entry in &session.entries {
        log.push_str(&entry.to_json_line());
        log.push('\n');
    }
    let commit = loom_session::CommitRecord::new(
        loom_core::CommitSeq::new(1),
        0,
        loom_session::DEFAULT_BRANCH_ID,
        Some("a2".to_string()),
        &session.entries,
        loom_session::DurabilityLevel::Process,
    );
    log.push_str(&commit.to_json_line());
    log.push('\n');
    fs::write(store.session_path(&created.id), log).unwrap();

    let summarizer = MockSummarizer::new("compacted branch summary");
    let outcome = block_on(switch_leaf_with_summary(
        &store,
        &created.id,
        "alt",
        &summarizer,
    ))
    .unwrap();

    assert_eq!(
        summarizer.seen(),
        vec![
            Message::user("[compaction summary]\nold summary"),
            Message::user("q2"),
            Message::assistant_text("r2")
        ]
    );
    assert_eq!(outcome.leaf, outcome.summary_entry.unwrap().id);
    assert_eq!(
        store.load(&created.id).unwrap().leaf.as_deref(),
        Some(outcome.leaf.as_str())
    );
}
