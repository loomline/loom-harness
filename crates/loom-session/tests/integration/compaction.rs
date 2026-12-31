use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ContentBlock, ErrorKind, LoomError, Message, Role};
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, FileSessionStore, Session, SessionEntry,
    SessionStore, Summarizer, compact_session, compact_session_forced,
    compact_session_with_options, estimate_message_tokens, estimate_tokens, needs_compaction,
    plan_compaction, plan_compaction_forced, plan_partial_compaction,
};
use serde_json::json;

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

fn padded(label: &str) -> String {
    format!("{label}:{}", "a".repeat(200))
}

#[test]
fn estimate_message_tokens_counts_text_thinking_tool_calls_and_results() {
    assert_eq!(estimate_message_tokens(&Message::user("")), 0);
    assert_eq!(estimate_message_tokens(&Message::user("abcd")), 1);
    assert_eq!(estimate_message_tokens(&Message::user("abcde")), 2);
    assert_eq!(estimate_message_tokens(&Message::user("12345")), 2);
    assert_eq!(estimate_message_tokens(&Message::system("abcdefgh")), 2);

    let thinking = Message::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                thinking: "abcdefg".to_string(),
                signature: Some("ignored signature".to_string()),
            },
            ContentBlock::text("abcdefgh"),
        ],
    );
    assert_eq!(estimate_message_tokens(&thinking), 4);

    // `{"a":1}` is 7 chars, "tool" is 4 chars => 11 chars => 3 tokens.
    let tool_call = Message::assistant(vec![ContentBlock::tool_call(
        "call-id-not-counted",
        "tool",
        json!({"a": 1}),
    )]);
    assert_eq!(estimate_message_tokens(&tool_call), 3);

    let nested_result = Message::tool_results(vec![ContentBlock::tool_result(
        "long-call-id-not-counted",
        Some("long-tool-name-not-counted".to_string()),
        vec![
            ContentBlock::text("abcdefgh"),
            ContentBlock::tool_result("nested-id", None, vec![ContentBlock::text("ijkl")], false),
        ],
        false,
    )]);
    assert_eq!(estimate_message_tokens(&nested_result), 3);

    let image = Message::new(Role::User, vec![ContentBlock::image("image/png", "AAAA")]);
    assert_eq!(estimate_message_tokens(&image), 1200);

    let hint = Message::new(Role::User, vec![ContentBlock::hint("abcdefgh")]);
    assert_eq!(estimate_message_tokens(&hint), 2);

    // `{"a":1}` is 7 chars, "custom" is 6 chars => 13 chars => 4 tokens.
    let custom = Message::new(
        Role::User,
        vec![ContentBlock::custom("custom", json!({"a": 1}))],
    );
    assert_eq!(estimate_message_tokens(&custom), 4);

    let messages = vec![
        Message::user("abcd"),
        Message::user("abcdefgh"),
        Message::user(""),
    ];
    assert_eq!(estimate_tokens(&messages), 3);
    assert_eq!(estimate_tokens(&[]), 0);
}

#[test]
fn media_blocks_estimate_flat_per_kind_tokens_including_nested_tool_results() {
    use loom_core::{MediaKind, MediaSource};

    let media = |kind: MediaKind| {
        ContentBlock::media(
            kind,
            "application/octet-stream",
            MediaSource::Base64 {
                data: "AAAA".to_string(),
            },
        )
    };
    let cases = [
        (MediaKind::Image, 1200),
        (MediaKind::Audio, 2000),
        (MediaKind::Video, 4000),
        (MediaKind::File, 1000),
    ];
    for (kind, tokens) in cases {
        let message = Message::new(Role::User, vec![media(kind)]);
        assert_eq!(estimate_message_tokens(&message), tokens, "{kind:?}");
    }

    // Media nested in a tool result contributes alongside its text.
    let nested = Message::tool_results(vec![ContentBlock::tool_result(
        "call-1",
        None,
        vec![
            ContentBlock::text("abcd"),
            media(MediaKind::Image),
            ContentBlock::tool_result("nested", None, vec![media(MediaKind::Audio)], false),
        ],
        false,
    )]);
    assert_eq!(
        estimate_message_tokens(&nested),
        1 + 1200 + 2000,
        "text 1 token + image + audio"
    );
}

#[test]
fn needs_compaction_threshold_and_reserve_ratio() {
    let config = CompactionConfig::new(1000);
    assert_eq!(config.context_window, 1000);
    assert_eq!(config.reserve_ratio, 0.2);
    assert_eq!(config.keep_turns, 2);

    let below_threshold = vec![Message::user("a".repeat(3196))];
    assert_eq!(estimate_tokens(&below_threshold), 799);
    assert!(!needs_compaction(&below_threshold, &config));

    let at_threshold = vec![Message::user("a".repeat(3200))];
    assert_eq!(estimate_tokens(&at_threshold), 800);
    assert!(needs_compaction(&at_threshold, &config));

    let over_threshold = vec![Message::user("a".repeat(3201))];
    assert_eq!(estimate_tokens(&over_threshold), 801);
    assert!(needs_compaction(&over_threshold, &config));

    let zero_window = CompactionConfig::new(0);
    assert!(!needs_compaction(&over_threshold, &zero_window));

    let mut half_reserve = CompactionConfig::new(1000);
    half_reserve.reserve_ratio = 0.5;
    let below_500 = vec![Message::user("a".repeat(1996))];
    assert_eq!(estimate_tokens(&below_500), 499);
    assert!(!needs_compaction(&below_500, &half_reserve));
    let at_500 = vec![Message::user("a".repeat(2000))];
    assert_eq!(estimate_tokens(&at_500), 500);
    assert!(needs_compaction(&at_500, &half_reserve));
    let over_500 = vec![Message::user("a".repeat(2001))];
    assert_eq!(estimate_tokens(&over_500), 501);
    assert!(needs_compaction(&over_500, &half_reserve));
}

fn three_turn_session() -> Session {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("u1", Some("s0"), Message::user(padded("u1"))),
        message_entry("a1", Some("u1"), Message::assistant_text(padded("a1"))),
        message_entry("u2", Some("a1"), Message::user(padded("u2"))),
        message_entry("a2", Some("u2"), Message::assistant_text(padded("a2"))),
        message_entry("u3", Some("a2"), Message::user(padded("u3"))),
        message_entry("a3", Some("u3"), Message::assistant_text(padded("a3"))),
    ];
    session_from(entries, Some("a3"))
}

#[test]
fn plan_compaction_summarizes_old_turns_and_keeps_recent() {
    let session = three_turn_session();
    let mut config = CompactionConfig::new(100);
    config.keep_turns = 1;

    let plan = plan_compaction(&session, &config).unwrap().unwrap();
    assert_eq!(plan.replaces_up_to, "a2");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u3"));
    assert_eq!(
        plan.messages_to_summarize,
        vec![
            Message::user(padded("u1")),
            Message::assistant_text(padded("a1")),
            Message::user(padded("u2")),
            Message::assistant_text(padded("a2")),
        ]
    );
    assert_eq!(
        plan.kept_messages,
        vec![
            Message::user(padded("u3")),
            Message::assistant_text(padded("a3")),
        ]
    );
    let projected_tokens = estimate_tokens(&session.project().unwrap());
    assert_eq!(plan.estimated_tokens, projected_tokens);
    assert!(plan.estimated_tokens > 80);
}

#[test]
fn plan_compaction_returns_none_when_not_needed_or_too_few_turns() {
    let session = three_turn_session();

    let mut keep_all = CompactionConfig::new(100);
    keep_all.keep_turns = 3;
    assert!(plan_compaction(&session, &keep_all).unwrap().is_none());

    let mut keep_more = CompactionConfig::new(100);
    keep_more.keep_turns = 5;
    assert!(plan_compaction(&session, &keep_more).unwrap().is_none());

    let mut large_window = CompactionConfig::new(100_000);
    large_window.keep_turns = 1;
    assert!(plan_compaction(&session, &large_window).unwrap().is_none());

    let sys_only = session_from(
        vec![message_entry("s0", None, Message::system("a".repeat(1000)))],
        Some("s0"),
    );
    let mut aggressive = CompactionConfig::new(1);
    aggressive.keep_turns = 0;
    aggressive.reserve_ratio = 0.0;
    assert!(plan_compaction(&sys_only, &aggressive).unwrap().is_none());

    let empty = session_from(vec![], None);
    assert!(plan_compaction(&empty, &aggressive).unwrap().is_none());
}

#[test]
fn plan_compaction_groups_leading_non_user_messages_into_first_turn() {
    let entries = vec![
        message_entry("s0", None, Message::system("sys")),
        message_entry("a0", Some("s0"), Message::assistant_text("a".repeat(400))),
        message_entry("u1", Some("a0"), Message::user("u1")),
        message_entry("a1", Some("u1"), Message::assistant_text("a1")),
    ];
    let s = session_from(entries, Some("a1"));
    let mut config = CompactionConfig::new(100);
    config.keep_turns = 1;

    let plan = plan_compaction(&s, &config).unwrap().unwrap();
    assert_eq!(plan.replaces_up_to, "a0");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u1"));
    assert_eq!(
        plan.messages_to_summarize,
        vec![Message::assistant_text("a".repeat(400))]
    );
    assert_eq!(
        plan.kept_messages,
        vec![Message::user("u1"), Message::assistant_text("a1")]
    );
}

#[test]
fn synthetic_summary_only_session_is_not_recompacted_with_keep_turns_zero() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let id = store.create().unwrap().id;
    store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("u1"),
            },
        )
        .unwrap();
    let a1 = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::assistant_text("a1"),
            },
        )
        .unwrap();
    store
        .append(
            &id,
            EntryKind::Compaction {
                summary: "s".repeat(500),
                replaces_up_to: a1.id.clone(),
                tokens_before: Some(5),
                first_kept_entry_id: None,
            },
        )
        .unwrap();
    let session = store.load(&id).unwrap();
    assert_eq!(
        session.project().unwrap(),
        vec![Message::user(format!(
            "[compaction summary]\n{}",
            "s".repeat(500)
        ))]
    );
    let config = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 0,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1)
    };

    assert!(
        plan_compaction_forced(&session, &config).unwrap().is_none(),
        "synthetic-only session must not be forced-compacted"
    );
    assert!(
        plan_partial_compaction(&session, &config, 1)
            .unwrap()
            .is_none(),
        "synthetic-only session must not be partially compacted"
    );

    let summarizer = MockSummarizer::new("SHOULD NOT BE USED");
    let forced = CompactionOptions {
        force: true,
        ..CompactionOptions::default()
    };
    assert!(
        block_on(compact_session_with_options(
            &store,
            &id,
            &config,
            &summarizer,
            &forced,
        ))
        .unwrap()
        .is_none()
    );
    let partial = CompactionOptions {
        partial_target_tokens: Some(1),
        ..CompactionOptions::default()
    };
    assert!(
        block_on(compact_session_with_options(
            &store,
            &id,
            &config,
            &summarizer,
            &partial,
        ))
        .unwrap()
        .is_none()
    );
    assert!(summarizer.seen().is_empty());
    let after = store.load(&id).unwrap();
    assert_eq!(after.entries.len(), 3);
    assert_eq!(after.leaf.as_deref(), Some(after.entries[2].id.as_str()));
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-compaction-test-{}-{}",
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

fn setup_three_turns(store: &FileSessionStore) -> (String, Vec<SessionEntry>) {
    let session = store.create().unwrap();
    let id = session.id;
    let entries = vec![
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::system("sys"),
                },
            )
            .unwrap(),
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::user(padded("u1")),
                },
            )
            .unwrap(),
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::assistant_text(padded("a1")),
                },
            )
            .unwrap(),
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::user(padded("u2")),
                },
            )
            .unwrap(),
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::assistant_text(padded("a2")),
                },
            )
            .unwrap(),
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::user(padded("u3")),
                },
            )
            .unwrap(),
        store
            .append(
                &id,
                EntryKind::Message {
                    message: Message::assistant_text(padded("a3")),
                },
            )
            .unwrap(),
    ];
    (id, entries)
}

#[test]
fn compact_session_appends_compaction_entry_and_projection_updates() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let (id, entries) = setup_three_turns(&store);
    let a2_id = entries[4].id.clone();
    let a3_id = entries[6].id.clone();

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let before = store.load(&id).unwrap();
    let tokens_before = estimate_tokens(&before.project().unwrap());

    let summarizer = MockSummarizer::new("CANNED SUMMARY");
    let entry = block_on(compact_session(&store, &id, &config, &summarizer))
        .unwrap()
        .unwrap();

    assert_eq!(entry.parent_id, Some(a3_id.clone()));
    match &entry.kind {
        EntryKind::Compaction {
            summary,
            replaces_up_to,
            tokens_before: recorded,
            first_kept_entry_id,
        } => {
            assert_eq!(summary, "CANNED SUMMARY");
            assert_eq!(replaces_up_to, &a2_id);
            assert_eq!(*recorded, Some(tokens_before));
            assert_eq!(first_kept_entry_id.as_deref(), Some(entries[5].id.as_str()));
        }
        other => panic!("expected compaction entry, got {other:?}"),
    }

    assert_eq!(
        summarizer.seen(),
        vec![
            Message::user(padded("u1")),
            Message::assistant_text(padded("a1")),
            Message::user(padded("u2")),
            Message::assistant_text(padded("a2")),
        ]
    );

    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.leaf, Some(entry.id.clone()));
    assert_eq!(
        loaded.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nCANNED SUMMARY"),
            Message::user(padded("u3")),
            Message::assistant_text(padded("a3")),
        ]
    );
}

#[test]
fn compact_session_rejects_empty_summary_without_appending() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let (id, entries) = setup_three_turns(&store);

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let summarizer = MockSummarizer::new("   \n ");
    match block_on(compact_session(&store, &id, &config, &summarizer)) {
        Err(LoomError {
            kind: ErrorKind::Session,
            message: msg,
            ..
        }) => {
            assert_eq!(msg, "summarizer returned an empty summary");
        }
        other => panic!("expected empty summary error, got {other:?}"),
    }
    assert!(!summarizer.seen().is_empty());

    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.entries.len(), entries.len());
    assert_eq!(loaded.leaf, Some(entries[6].id.clone()));
}

#[test]
fn compact_session_returns_none_when_not_needed() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let (id, entries) = setup_three_turns(&store);

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1_000_000)
    };
    let summarizer = MockSummarizer::new("SHOULD NOT BE USED");
    let result = block_on(compact_session(&store, &id, &config, &summarizer)).unwrap();
    assert!(result.is_none());
    assert!(summarizer.seen().is_empty());
    assert_eq!(store.load(&id).unwrap().entries.len(), entries.len());
}

#[test]
fn second_compaction_does_not_resummarize_only_synthetic_summary() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let (id, entries) = setup_three_turns(&store);

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let first = block_on(compact_session(
        &store,
        &id,
        &config,
        &MockSummarizer::new("FIRST"),
    ))
    .unwrap()
    .unwrap();

    let second_summarizer = MockSummarizer::new("SECOND");
    let second = block_on(compact_session(&store, &id, &config, &second_summarizer)).unwrap();
    assert!(
        second.is_none(),
        "a lone synthetic summary must not count as a turn to re-summarize"
    );
    assert!(second_summarizer.seen().is_empty());
    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.entries.len(), entries.len() + 1);
    assert_eq!(loaded.leaf, Some(first.id.clone()));
    assert_eq!(
        loaded.project().unwrap(),
        vec![
            Message::user("[compaction summary]\nFIRST"),
            Message::user(padded("u3")),
            Message::assistant_text(padded("a3")),
        ]
    );
}
#[test]
fn forced_compaction_ignores_threshold() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let (id, entries) = setup_three_turns(&store);

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1_000_000)
    };
    let session = store.load(&id).unwrap();
    assert!(plan_compaction(&session, &config).unwrap().is_none());
    let plan = plan_compaction_forced(&session, &config).unwrap().unwrap();
    assert_eq!(plan.replaces_up_to, entries[4].id);

    let too_few_turns = CompactionConfig {
        keep_turns: 3,
        keep_recent_tokens: 20_000,
        ..config.clone()
    };
    assert!(
        plan_compaction_forced(&session, &too_few_turns)
            .unwrap()
            .is_none()
    );

    let summarizer = MockSummarizer::new("FORCED");
    let entry = block_on(compact_session_forced(&store, &id, &config, &summarizer))
        .unwrap()
        .unwrap();
    match entry.kind {
        EntryKind::Compaction { summary, .. } => assert_eq!(summary, "FORCED"),
        other => panic!("expected compaction entry, got {other:?}"),
    }
}

#[test]
fn branch_summary_does_not_count_as_a_user_turn_boundary() {
    let entries = vec![
        message_entry("u0", None, Message::user("q0")),
        message_entry("a0", Some("u0"), Message::assistant_text("r0")),
        message_entry("u1", Some("a0"), Message::user("q1")),
        message_entry("a1", Some("u1"), Message::assistant_text("r1")),
        SessionEntry::new(
            "bs",
            Some("a1".to_string()),
            EntryKind::BranchSummary {
                summary: "old branch".into(),
                from_leaf: None,
            },
        ),
        message_entry("u2", Some("bs"), Message::user("q2")),
        message_entry("a2", Some("u2"), Message::assistant_text("r2")),
    ];
    let session = session_from(entries, Some("a2"));
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 2,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1000)
    };
    let plan = plan_compaction_forced(&session, &config)
        .unwrap()
        .expect("plan");
    assert_eq!(
        plan.messages_to_summarize,
        vec![Message::user("q0"), Message::assistant_text("r0")],
        "keep_turns=2 must summarize only the first user turn"
    );
    assert!(plan.kept_messages.contains(&Message::user("q1")));
    assert!(plan.kept_messages.contains(&Message::user("q2")));
}

#[test]
fn compaction_summary_preamble_does_not_create_extra_turn() {
    let entries = vec![
        message_entry("u0", None, Message::user("q0")),
        message_entry("a0", Some("u0"), Message::assistant_text("r0")),
        SessionEntry::new(
            "comp",
            Some("a0".to_string()),
            EntryKind::Compaction {
                summary: "earlier".into(),
                replaces_up_to: "a0".into(),
                tokens_before: None,
                first_kept_entry_id: Some("u1".into()),
            },
        ),
        message_entry("u1", Some("comp"), Message::user("q1")),
        message_entry("a1", Some("u1"), Message::assistant_text("r1")),
    ];
    let session = session_from(entries, Some("a1"));
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1000)
    };
    assert!(
        plan_compaction_forced(&session, &config).unwrap().is_none(),
        "a synthetic summary must not count as a turn to re-summarize"
    );
}

#[test]
fn keep_turns_preserves_trailing_unanswered_user_turn_without_consuming_budget() {
    let entries = vec![
        message_entry("u1", None, Message::user("u1")),
        message_entry("a1", Some("u1"), Message::assistant_text("a1")),
        message_entry("u2", Some("a1"), Message::user("u2")),
        message_entry("a2", Some("u2"), Message::assistant_text("a2")),
        message_entry("u3", Some("a2"), Message::user("u3")),
    ];
    let session = session_from(entries, Some("u3"));

    // keep_turns=1 with 2 completed turns + trailing unanswered u3 must keep
    // [u2, a2] verbatim plus trailing u3, summarizing only [u1, a1].
    let config = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1)
    };
    let plan = plan_compaction(&session, &config).unwrap().expect("plan");
    assert_eq!(plan.replaces_up_to, "a1");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u2"));
    assert_eq!(
        plan.messages_to_summarize,
        vec![Message::user("u1"), Message::assistant_text("a1")]
    );
    assert_eq!(
        plan.kept_messages,
        vec![
            Message::user("u2"),
            Message::assistant_text("a2"),
            Message::user("u3"),
        ]
    );

    // keep_turns=2 with 2 completed turns + trailing unanswered u3:
    // non-forced planning keeps both completed turns verbatim, while forced
    // compaction (overflow recovery / manual `/compact`) falls back to
    // summarizing the oldest completed turn so the session can recover.
    let keep_two = CompactionConfig {
        keep_turns: 2,
        ..config.clone()
    };
    assert!(plan_compaction(&session, &keep_two).unwrap().is_none());
    let forced = plan_compaction_forced(&session, &keep_two)
        .unwrap()
        .expect("forced compaction falls back to compacting oldest turn on overflow");
    assert_eq!(forced.replaces_up_to, "a1");
    assert_eq!(forced.first_kept_entry_id.as_deref(), Some("u2"));
    assert_eq!(
        forced.kept_messages,
        vec![
            Message::user("u2"),
            Message::assistant_text("a2"),
            Message::user("u3"),
        ]
    );

    // keep_turns=0 summarizes both completed turns and keeps trailing u3.
    let keep_zero = CompactionConfig {
        keep_turns: 0,
        ..config
    };
    let plan = plan_compaction(&session, &keep_zero)
        .unwrap()
        .expect("plan");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u3"));
    assert_eq!(plan.kept_messages, vec![Message::user("u3")]);
    assert_eq!(plan.messages_to_summarize.len(), 4);
}

#[test]
fn keep_turns_completed_transcript_and_single_unanswered_user_turn() {
    let completed = session_from(
        vec![
            message_entry("u1", None, Message::user("u1")),
            message_entry("a1", Some("u1"), Message::assistant_text("a1")),
            message_entry("u2", Some("a1"), Message::user("u2")),
            message_entry("a2", Some("u2"), Message::assistant_text("a2")),
        ],
        Some("a2"),
    );
    let config = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(1)
    };
    let plan = plan_compaction(&completed, &config).unwrap().expect("plan");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u2"));
    assert_eq!(
        plan.messages_to_summarize,
        vec![Message::user("u1"), Message::assistant_text("a1")]
    );
    assert_eq!(
        plan.kept_messages,
        vec![Message::user("u2"), Message::assistant_text("a2")]
    );

    let single_user = session_from(
        vec![message_entry("u1", None, Message::user("u1"))],
        Some("u1"),
    );
    assert!(plan_compaction(&single_user, &config).unwrap().is_none());
    assert!(
        plan_compaction_forced(&single_user, &config)
            .unwrap()
            .is_none()
    );
}

#[test]
fn interleaved_notifications_branch_summary_and_extension_content_never_create_orphan_cuts_or_turns()
 {
    use loom_core::MessageProvenance;
    use loom_session::{ExtensionContentVisibility, SubagentNotificationKind};

    let entries = vec![
        message_entry("u1", None, Message::user("first task")),
        message_entry("a1", Some("u1"), Message::assistant_text("done 1")),
        message_entry("u2", Some("a1"), Message::user("second task")),
        message_entry(
            "a2_call",
            Some("u2"),
            Message::assistant(vec![ContentBlock::tool_call(
                "call-open",
                "read",
                serde_json::json!({"path": "a.rs"}),
            )]),
        ),
        SessionEntry::new(
            "sub_notif",
            Some("a2_call".to_string()),
            EntryKind::SubagentNotification {
                child_session_id: "child-1".to_string(),
                kind: SubagentNotificationKind::Completed,
                text: "x".repeat(400),
                definition: None,
                tool_use_id: None,
                usage: None,
            },
        ),
        SessionEntry::new(
            "task_notif",
            Some("sub_notif".to_string()),
            EntryKind::TaskNotification {
                task_id: "task-1".to_string(),
                kind: "completed".to_string(),
                text: "y".repeat(400),
                summary: None,
                artifact_ref: None,
            },
        ),
        SessionEntry::new(
            "ext_content",
            Some("task_notif".to_string()),
            EntryKind::ExtensionContent {
                extension: "ext-a".to_string(),
                custom_type: "note".to_string(),
                visibility: ExtensionContentVisibility::ModelOnly,
                provenance: MessageProvenance {
                    source: "ext:ext-a".to_string(),
                    trust: loom_core::ContextTrust::Untrusted,
                    kind: "note".to_string(),
                },
                content: vec![ContentBlock::text("z".repeat(400))],
            },
        ),
        SessionEntry::new(
            "branch_sum",
            Some("ext_content".to_string()),
            EntryKind::BranchSummary {
                summary: "b".repeat(400),
                from_leaf: Some("root".to_string()),
            },
        ),
        message_entry(
            "t2_res",
            Some("branch_sum"),
            Message::tool_results(vec![ContentBlock::tool_result(
                "call-open",
                Some("read".to_string()),
                vec![ContentBlock::text("file contents")],
                false,
            )]),
        ),
        message_entry("a2_done", Some("t2_res"), Message::assistant_text("done 2")),
    ];
    let session = session_from(entries, Some("a2_done"));

    // Token-budget walk lands inside the interleaved notifications between `call-open`
    // and its `ToolResult`. It must skip the entire open span and cut at `a2_done`.
    let budget_cfg = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 1,
        keep_recent_tokens: 150,
        ..CompactionConfig::new(1)
    };
    let plan = plan_compaction_forced(&session, &budget_cfg)
        .unwrap()
        .expect("token budget plan");
    assert_eq!(plan.first_kept_entry_id.as_deref(), Some("a2_done"));
    assert!(
        !plan.kept_messages.iter().any(|m| m.role == Role::Tool),
        "kept suffix must never start with or orphan a tool result"
    );

    // Turn-count mode must treat all interleaved notifications/branch summary/extension
    // content as part of turn 2 (not separate user turns), leaving exactly 2 turns.
    let turn_cfg = CompactionConfig {
        reserve_ratio: 0.0,
        keep_turns: 1,
        keep_recent_tokens: 0,
        ..CompactionConfig::new(1)
    };
    let turn_plan = plan_compaction_forced(&session, &turn_cfg)
        .unwrap()
        .expect("turn plan");
    assert_eq!(turn_plan.first_kept_entry_id.as_deref(), Some("u2"));
    assert_eq!(turn_plan.messages_to_summarize.len(), 2);
}

#[test]
fn compaction_config_budget_delegates_to_context_budget() {
    let config = CompactionConfig::new(200_000)
        .with_max_output_tokens(Some(64_000))
        .with_safety_margin_tokens(512);
    let budget = config.context_budget();
    assert_eq!(config.reserve_tokens(), budget.output_reserve());
    assert_eq!(config.reserve_tokens(), 64_512);
    assert_eq!(config.input_budget(), budget.input_limit());
    assert_eq!(config.input_budget(), 135_488);

    let below = vec![Message::user("a")];
    assert!(!loom_session::needs_compaction_with_usage(
        &below,
        &config,
        Some(135_487)
    ));
    assert!(loom_session::needs_compaction_with_usage(
        &below,
        &config,
        Some(135_488)
    ));
}
