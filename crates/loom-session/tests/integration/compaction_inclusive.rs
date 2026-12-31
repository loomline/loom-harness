use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ContentBlock, LoomError, Message};
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, FileSessionStore, Session, SessionEntry,
    SessionStore, Summarizer, compact_session_with_options, needs_compaction_with_usage,
    plan_compaction, plan_compaction_forced, plan_partial_compaction,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-compaction-v2-test-{}-{}",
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

/// Four user turns, each user+assistant message 400 chars = 100 tokens, so
/// each turn is 200 tokens and the whole transcript is 800 tokens.
fn four_turn_session() -> Session {
    let text = "x".repeat(400);
    let entries = vec![
        message_entry("u1", None, Message::user(text.clone())),
        message_entry("a1", Some("u1"), Message::assistant_text(text.clone())),
        message_entry("u2", Some("a1"), Message::user(text.clone())),
        message_entry("a2", Some("u2"), Message::assistant_text(text.clone())),
        message_entry("u3", Some("a2"), Message::user(text.clone())),
        message_entry("a3", Some("u3"), Message::assistant_text(text.clone())),
        message_entry("u4", Some("a3"), Message::user(text.clone())),
        message_entry("a4", Some("u4"), Message::assistant_text(text.clone())),
    ];
    session_from(entries, Some("a4"))
}

fn append_message(store: &FileSessionStore, id: &str, message: Message) -> String {
    store.append(id, EntryKind::Message { message }).unwrap().id
}

struct CapturingSummarizer {
    seen: Mutex<Vec<Message>>,
    instructions: Mutex<Vec<Option<String>>>,
    response: String,
}

impl CapturingSummarizer {
    fn new(response: impl Into<String>) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            instructions: Mutex::new(Vec::new()),
            response: response.into(),
        }
    }

    fn seen(&self) -> Vec<Message> {
        self.seen.lock().unwrap().clone()
    }

    fn instructions(&self) -> Vec<Option<String>> {
        self.instructions.lock().unwrap().clone()
    }
}

#[async_trait]
impl Summarizer for CapturingSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        self.seen.lock().unwrap().extend_from_slice(messages);
        self.instructions.lock().unwrap().push(None);
        Ok(self.response.clone())
    }

    async fn summarize_with_instructions(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
    ) -> Result<String, LoomError> {
        self.seen.lock().unwrap().extend_from_slice(messages);
        self.instructions
            .lock()
            .unwrap()
            .push(instructions.map(str::to_string));
        Ok(self.response.clone())
    }
}

struct OnlySummarize {
    response: String,
}

#[async_trait]
impl Summarizer for OnlySummarize {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        assert!(!messages.is_empty());
        Ok(self.response.clone())
    }
}

#[test]
fn compacted_first_kept_entry_id_is_recorded_and_projection_is_inclusive() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let padded = |label: &str| format!("{label}:{}", "a".repeat(200));
    append_message(&store, &id, Message::user(padded("u1")));
    append_message(&store, &id, Message::assistant_text(padded("a1")));
    append_message(&store, &id, Message::user(padded("u2")));
    append_message(&store, &id, Message::assistant_text(padded("a2")));
    let u3_id = append_message(&store, &id, Message::user(padded("u3")));
    append_message(&store, &id, Message::assistant_text(padded("a3")));

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let summarizer = CapturingSummarizer::new("SUM");
    let entry = block_on(compact_session_with_options(
        &store,
        &id,
        &config,
        &summarizer,
        &CompactionOptions::default(),
    ))
    .unwrap()
    .unwrap();

    match &entry.kind {
        EntryKind::Compaction {
            first_kept_entry_id,
            ..
        } => assert_eq!(first_kept_entry_id.as_deref(), Some(u3_id.as_str())),
        other => panic!("expected compaction entry, got {other:?}"),
    }

    let loaded = store.load(&id).unwrap();
    // Inclusive boundary keeps the `u3` entry itself plus everything after it.
    assert_eq!(
        loaded.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nSUM"),
            Message::user(padded("u3")),
            Message::assistant_text(padded("a3")),
        ]
    );
}

#[test]
fn partial_plan_picks_minimal_prefix_to_reach_target() {
    let session = four_turn_session();
    let mut config = CompactionConfig::new(1_000_000);
    config.keep_turns = 1;

    let plan = plan_partial_compaction(&session, &config, 500)
        .unwrap()
        .unwrap();
    assert_eq!(plan.replaces_up_to, "a2");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u3"));
    assert_eq!(plan.messages_to_summarize.len(), 4);
    assert_eq!(plan.kept_messages.len(), 4);
    assert_eq!(plan.kept_messages[0], session.project().unwrap()[4]);
    assert_eq!(plan.estimated_tokens, 800);

    let plan = plan_partial_compaction(&session, &config, 300)
        .unwrap()
        .unwrap();
    assert_eq!(plan.replaces_up_to, "a3");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u4"));
    assert_eq!(plan.messages_to_summarize.len(), 6);
    assert_eq!(plan.kept_messages.len(), 2);

    // Even a generous target still summarizes at least one whole turn.
    let plan = plan_partial_compaction(&session, &config, 100_000)
        .unwrap()
        .unwrap();
    assert_eq!(plan.replaces_up_to, "a1");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u2"));
    assert_eq!(plan.messages_to_summarize.len(), 2);
    assert_eq!(plan.kept_messages.len(), 6);
}

#[test]
fn partial_plan_falls_back_when_keep_turns_exceeds_target() {
    let session = four_turn_session();
    let mut config = CompactionConfig::new(1_000_000);
    config.keep_turns = 1;

    // Keeping the last turn alone (200 tokens) is above target 100.
    let plan = plan_partial_compaction(&session, &config, 100)
        .unwrap()
        .unwrap();
    assert_eq!(plan.replaces_up_to, "a3");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u4"));
    assert_eq!(plan.messages_to_summarize.len(), 6);
    assert_eq!(plan.kept_messages.len(), 2);
}

#[test]
fn partial_plan_returns_none_when_no_turns_older_than_keep_turns() {
    let session = four_turn_session();
    let mut keep_all = CompactionConfig::new(1_000_000);
    keep_all.keep_turns = 4;
    assert!(
        plan_partial_compaction(&session, &keep_all, 1)
            .unwrap()
            .is_none()
    );

    let mut keep_more = CompactionConfig::new(1_000_000);
    keep_more.keep_turns = 9;
    assert!(
        plan_partial_compaction(&session, &keep_more, 1)
            .unwrap()
            .is_none()
    );

    let empty = session_from(vec![], None);
    let mut zero = CompactionConfig::new(1_000_000);
    zero.keep_turns = 0;
    assert!(plan_partial_compaction(&empty, &zero, 0).unwrap().is_none());
}

#[test]
fn needs_compaction_with_usage_prefers_reported_tokens_and_falls_back() {
    let config = CompactionConfig::new(1000);
    let small = vec![Message::user("hi")];
    let large = vec![Message::user("a".repeat(3201))];

    // Unified with `ContextBudget::needs_compaction`: input_limit = 800, compacts at >= 800.
    assert!(!needs_compaction_with_usage(&large, &config, Some(799)));
    assert!(needs_compaction_with_usage(&small, &config, Some(800)));
    assert!(needs_compaction_with_usage(&small, &config, Some(801)));
    assert!(!needs_compaction_with_usage(&small, &config, Some(0)));

    // Without usage, falls back to the character estimate.
    assert!(needs_compaction_with_usage(&large, &config, None));
    assert!(!needs_compaction_with_usage(&small, &config, None));

    // Zero window disables compaction even with huge reported usage.
    let zero = CompactionConfig::new(0);
    assert!(!needs_compaction_with_usage(&large, &zero, Some(1_000_000)));
    assert!(!needs_compaction_with_usage(&large, &zero, None));
}

#[test]
fn options_instructions_reach_summarizer_and_default_method_delegates() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    append_message(&store, &id, Message::user("u1".repeat(100)));
    append_message(&store, &id, Message::assistant_text("a1".repeat(100)));
    append_message(&store, &id, Message::user("u2".repeat(100)));
    append_message(&store, &id, Message::assistant_text("a2".repeat(100)));

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1_000_000)
    };
    let options = CompactionOptions {
        force: true,
        instructions: Some("focus on failing tests".to_string()),
        partial_target_tokens: None,
    };
    let summarizer = CapturingSummarizer::new("WITH INSTRUCTIONS");
    let entry = block_on(compact_session_with_options(
        &store,
        &id,
        &config,
        &summarizer,
        &options,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(
        summarizer.instructions(),
        vec![Some("focus on failing tests".to_string())]
    );
    assert_eq!(summarizer.seen().len(), 2);
    match entry.kind {
        EntryKind::Compaction { summary, .. } => assert_eq!(summary, "WITH INSTRUCTIONS"),
        other => panic!("expected compaction entry, got {other:?}"),
    }

    let messages = vec![Message::user("branch")];
    let fallback = OnlySummarize {
        response: "DEFAULT".to_string(),
    };
    let summary =
        block_on(fallback.summarize_with_instructions(&messages, Some("ignored"))).unwrap();
    assert_eq!(summary, "DEFAULT");
}

#[test]
fn options_partial_target_compacts_minimal_prefix() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let text = "x".repeat(400);
    let mut ids = Vec::new();
    for idx in 0..4 {
        ids.push(append_message(
            &store,
            &id,
            Message::user(format!("{idx}{text}")),
        ));
        ids.push(append_message(
            &store,
            &id,
            Message::assistant_text(text.clone()),
        ));
    }
    let u4_id = ids[6].clone();

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1_000_000)
    };
    let options = CompactionOptions {
        force: false,
        instructions: None,
        partial_target_tokens: Some(300),
    };
    let summarizer = CapturingSummarizer::new("PARTIAL");
    let entry = block_on(compact_session_with_options(
        &store,
        &id,
        &config,
        &summarizer,
        &options,
    ))
    .unwrap()
    .unwrap();
    match &entry.kind {
        EntryKind::Compaction {
            summary,
            first_kept_entry_id,
            ..
        } => {
            assert_eq!(summary, "PARTIAL");
            assert_eq!(first_kept_entry_id.as_deref(), Some(u4_id.as_str()));
        }
        other => panic!("expected compaction entry, got {other:?}"),
    }
    assert_eq!(summarizer.seen().len(), 6);
}

fn single_turn_with_tools() -> Session {
    let text = "x".repeat(400);
    let tool_result = |id: &str| {
        Message::tool_results(vec![ContentBlock::tool_result(
            id,
            Some("echo".to_string()),
            vec![ContentBlock::text(text.clone())],
            false,
        )])
    };
    session_from(
        vec![
            message_entry("u1", None, Message::user(text.clone())),
            message_entry("a1", Some("u1"), Message::assistant_text(text.clone())),
            message_entry("t1", Some("a1"), tool_result("c1")),
            message_entry("a2", Some("t1"), Message::assistant_text(text.clone())),
            message_entry("t2", Some("a2"), tool_result("c2")),
            message_entry("a3", Some("t2"), Message::assistant_text(text.clone())),
        ],
        Some("a3"),
    )
}

#[test]
fn token_budget_compaction_splits_single_oversized_turn() {
    let session = single_turn_with_tools();
    let mut config = CompactionConfig::new(600);
    config.keep_turns = 2;
    config.keep_recent_tokens = 250;

    let plan = plan_compaction(&session, &config).unwrap().unwrap();
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("a2"));
    assert_eq!(plan.replaces_up_to, "t1");
    assert!(plan.is_split_turn);
    assert!(plan.messages_to_summarize.is_empty());
    assert_eq!(plan.turn_prefix_messages.len(), 3);
    assert_eq!(plan.turn_prefix_messages[0], Message::user("x".repeat(400)));
    assert_eq!(plan.kept_messages.len(), 3);
    assert_eq!(
        plan.kept_messages[0],
        Message::assistant_text("x".repeat(400))
    );
    assert_eq!(plan.estimated_tokens, 600);

    // A single turn can compact even when keep_turns is larger than the turn
    // count; the token budget drives the cut instead of whole-turn counting.
    config.keep_turns = 10;
    let forced = plan_compaction_forced(&session, &config).unwrap().unwrap();
    assert_eq!(forced.first_kept_entry_id.as_deref(), Some("a2"));
    assert!(forced.is_split_turn);
}

#[test]
fn token_budget_compaction_cut_never_lands_on_tool_results() {
    let text = "x".repeat(400);
    let session = session_from(
        vec![
            message_entry("u1", None, Message::user(text.clone())),
            message_entry("a1", Some("u1"), Message::assistant_text(text.clone())),
            message_entry(
                "t1",
                Some("a1"),
                Message::tool_results(vec![ContentBlock::tool_result(
                    "c1",
                    None,
                    vec![ContentBlock::text(text.clone())],
                    false,
                )]),
            ),
        ],
        Some("t1"),
    );
    let mut config = CompactionConfig::new(1_000_000);
    config.keep_recent_tokens = 100;
    // Backward scan exceeds the budget on the tool result (t1); the nearest
    // valid cut at or after it falls back to the last valid cut, which is the
    // assistant message a1.
    let plan = plan_compaction_forced(&session, &config).unwrap().unwrap();
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("a1"));
    assert!(plan.is_split_turn);
    assert_eq!(plan.turn_prefix_messages, vec![Message::user(text)]);
}

#[test]
fn token_budget_compaction_with_history_keeps_prior_turns_as_history() {
    let text = "x".repeat(400);
    let tool_result = |id: &str| {
        Message::tool_results(vec![ContentBlock::tool_result(
            id,
            Some("echo".to_string()),
            vec![ContentBlock::text(text.clone())],
            false,
        )])
    };
    let session = session_from(
        vec![
            message_entry("u0", None, Message::user(text.clone())),
            message_entry("a0", Some("u0"), Message::assistant_text(text.clone())),
            message_entry("u1", Some("a0"), Message::user(text.clone())),
            message_entry("a1", Some("u1"), Message::assistant_text(text.clone())),
            message_entry("t1", Some("a1"), tool_result("c1")),
            message_entry("a2", Some("t1"), Message::assistant_text(text.clone())),
            message_entry("t2", Some("a2"), tool_result("c2")),
            message_entry("a3", Some("t2"), Message::assistant_text(text.clone())),
        ],
        Some("a3"),
    );
    let mut config = CompactionConfig::new(1_000_000);
    config.keep_recent_tokens = 250;
    let plan = plan_compaction_forced(&session, &config).unwrap().unwrap();
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("a2"));
    assert_eq!(plan.replaces_up_to, "t1");
    assert!(plan.is_split_turn);
    assert_eq!(plan.messages_to_summarize.len(), 2);
    assert_eq!(plan.turn_prefix_messages.len(), 3);
    assert_eq!(plan.messages_to_summarize[0], Message::user(text.clone()));
    assert_eq!(plan.turn_prefix_messages[0], Message::user(text));
}

struct SplitSummarizer {
    calls: Mutex<Vec<(&'static str, Vec<Message>)>>,
}

impl SplitSummarizer {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Summarizer for SplitSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(("summarize", messages.to_vec()));
        Ok("HISTORY SUMMARY".to_string())
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        _instructions: Option<&str>,
        _cancel: &loom_core::CancellationToken,
    ) -> Result<String, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(("history", messages.to_vec()));
        Ok("HISTORY SUMMARY".to_string())
    }

    async fn summarize_turn_prefix_with_cancel(
        &self,
        messages: &[Message],
        _instructions: Option<&str>,
        _cancel: &loom_core::CancellationToken,
    ) -> Result<String, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(("prefix", messages.to_vec()));
        Ok("PREFIX SUMMARY".to_string())
    }
}

#[test]
fn split_turn_compaction_merges_history_and_turn_prefix_summaries() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let text = "x".repeat(400);
    let tool_result = |call: &str| {
        Message::tool_results(vec![ContentBlock::tool_result(
            call,
            Some("echo".to_string()),
            vec![ContentBlock::text(text.clone())],
            false,
        )])
    };
    append_message(&store, &id, Message::user(text.clone()));
    append_message(&store, &id, Message::assistant_text(text.clone()));
    append_message(&store, &id, tool_result("c1"));
    let a2 = append_message(&store, &id, Message::assistant_text(text.clone()));
    append_message(&store, &id, tool_result("c2"));
    append_message(&store, &id, Message::assistant_text(text.clone()));

    let mut config = CompactionConfig::new(1_000_000);
    config.keep_recent_tokens = 250;
    let summarizer = SplitSummarizer::new();
    let entry = block_on(compact_session_with_options(
        &store,
        &id,
        &config,
        &summarizer,
        &CompactionOptions {
            force: true,
            instructions: None,
            partial_target_tokens: None,
        },
    ))
    .unwrap()
    .unwrap();
    match &entry.kind {
        EntryKind::Compaction {
            summary,
            first_kept_entry_id,
            ..
        } => {
            assert_eq!(
                summary,
                "No prior history.\n\n---\n\n**Turn Context (split turn):**\n\nPREFIX SUMMARY"
            );
            assert_eq!(first_kept_entry_id.as_deref(), Some(a2.as_str()));
        }
        other => panic!("expected compaction entry, got {other:?}"),
    }
    let calls = summarizer.calls.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        1,
        "{:?}",
        calls.iter().map(|c| c.0).collect::<Vec<_>>()
    );
    assert_eq!(calls[0].0, "prefix");
    assert_eq!(calls[0].1.len(), 3);
    let projected = store.load(&id).unwrap().project().unwrap();
    assert!(projected[0]
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if text.contains("Turn Context (split turn)"))));
    assert_eq!(projected.len(), 4);
}

#[test]
fn split_turn_compaction_with_prior_history_calls_both_summaries() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let text = "x".repeat(400);
    append_message(&store, &id, Message::user(text.clone()));
    append_message(&store, &id, Message::assistant_text(text.clone()));
    append_message(&store, &id, Message::user(text.clone()));
    append_message(&store, &id, Message::assistant_text(text.clone()));
    append_message(
        &store,
        &id,
        Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            None,
            vec![ContentBlock::text(text.clone())],
            false,
        )]),
    );
    let a2 = append_message(&store, &id, Message::assistant_text(text.clone()));
    append_message(
        &store,
        &id,
        Message::tool_results(vec![ContentBlock::tool_result(
            "c2",
            None,
            vec![ContentBlock::text(text.clone())],
            false,
        )]),
    );
    append_message(&store, &id, Message::assistant_text(text.clone()));

    let mut config = CompactionConfig::new(1_000_000);
    config.keep_recent_tokens = 250;
    let summarizer = SplitSummarizer::new();
    let entry = block_on(compact_session_with_options(
        &store,
        &id,
        &config,
        &summarizer,
        &CompactionOptions {
            force: true,
            instructions: None,
            partial_target_tokens: None,
        },
    ))
    .unwrap()
    .unwrap();
    match &entry.kind {
        EntryKind::Compaction {
            summary,
            first_kept_entry_id,
            ..
        } => {
            assert_eq!(
                summary,
                "HISTORY SUMMARY\n\n---\n\n**Turn Context (split turn):**\n\nPREFIX SUMMARY"
            );
            assert_eq!(first_kept_entry_id.as_deref(), Some(a2.as_str()));
        }
        other => panic!("expected compaction entry, got {other:?}"),
    }
    let calls = summarizer.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "history");
    assert_eq!(calls[0].1.len(), 2);
    assert_eq!(calls[1].0, "prefix");
    assert_eq!(calls[1].1.len(), 3);
}
