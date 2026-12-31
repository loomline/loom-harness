mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_compaction::{CompactionHandler, CompactionRequest};
use loom_core::{
    AgentEndReason, CancellationToken, CompactionTrigger, LoomError, ModelEvent, PermissionMode,
};
use loom_runtime::{CompactionSettings, RuntimeHooks};
use loom_session::{EntryKind, Summarizer};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, bypass_config};

struct StubSummarizer;

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[loom_core::Message]) -> Result<String, LoomError> {
        Ok("compaction summary".to_string())
    }
}

struct CountingCompactionHandler {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CompactionHandler for CountingCompactionHandler {
    async fn compact(
        &self,
        _request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<loom_core::Message>>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

fn text_events(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(loom_core::Message::assistant_text(
        text,
    ))]
}

#[tokio::test]
async fn metadata_prefix_and_tree_helpers_append_entries() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![text_events("ok")]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        RuntimeHooks::new(),
    );
    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    assert_eq!(session.session_name().unwrap(), None);
    let name_entry = session.set_session_name("alpha").unwrap();
    assert!(!name_entry.is_empty());
    assert_eq!(session.session_name().unwrap().as_deref(), Some("alpha"));
    session.set_session_name("beta").unwrap();
    assert_eq!(session.session_name().unwrap().as_deref(), Some("beta"));
    session.clear_session_name().unwrap();
    assert_eq!(session.session_name().unwrap(), None);

    assert!(session.session_labels().unwrap().is_empty());
    session.add_session_label("one").unwrap();
    session.add_session_label("two").unwrap();
    assert_eq!(session.session_labels().unwrap(), vec!["one", "two"]);
    session.remove_session_label("one").unwrap();
    assert_eq!(session.session_labels().unwrap(), vec!["two"]);

    assert!(session.session_metadata("host").unwrap().is_empty());
    session
        .set_session_metadata("host", "k", json!({"n": 1}))
        .unwrap();
    assert_eq!(
        session.session_metadata("host").unwrap().get("k"),
        Some(&json!({"n": 1}))
    );
    session.remove_session_metadata("host", "k").unwrap();
    assert!(session.session_metadata("host").unwrap().is_empty());

    let tree = session.tree().unwrap();
    assert!(tree.leaf.is_some());
    assert!(!tree.active_path.is_empty());
    assert_eq!(tree.leaf, tree.active_path.last().cloned());
    assert!(
        tree.nodes
            .iter()
            .any(|node| node.on_path && node.kind == "message")
    );
    assert!(
        tree.nodes
            .iter()
            .any(|node| node.kind == "session_metadata")
    );
}

#[tokio::test]
async fn branch_switch_and_fork_use_session_layer_and_summarizer() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_events("first reply"),
        text_events("second reply"),
    ]));
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        bypass_config("gpt-4o-mini"),
        env.resolved(&bypass_config("gpt-4o-mini"), "gpt-4o-mini"),
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    session
        .run_turn("first", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let entries = env.store.entries(session.session_id()).unwrap();
    let first_user_id = entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == loom_core::Role::User => {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .unwrap();

    let summary = session.fork(&first_user_id).await.unwrap();
    assert_eq!(summary.as_deref(), Some("compaction summary"));
    let entries = env.store.entries(session.session_id()).unwrap();
    assert!(entries.iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::BranchSummary { summary, .. } if summary == "compaction summary"
    )));
    let projected = session.project().unwrap();
    assert!(projected.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text.contains("compaction summary")))
    }));

    let summary = session.switch_leaf(&first_user_id, false).await.unwrap();
    assert!(summary.is_none());
    let latest = session.load_session().unwrap();
    assert_eq!(latest.leaf.as_deref(), Some(first_user_id.as_str()));
}

#[tokio::test]
async fn manual_compaction_appends_entry_and_honors_cancellation() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_events("first reply"),
        text_events("second reply"),
    ]));
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    for prompt in ["first", "second"] {
        session
            .run_turn(prompt, CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(session.compact_with_cancel(true, cancel).await.is_err());
    assert!(session.compact(true).await.unwrap().is_some());
    let session_after = session.load_session().unwrap();
    let compaction = session_after
        .current_path()
        .unwrap()
        .into_iter()
        .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
        .cloned()
        .expect("compaction entry");
    assert!(matches!(compaction.kind, EntryKind::Compaction { .. }));
    let projected = session.project().unwrap();
    assert!(projected.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text.contains("compaction summary")))
    }));
    assert!(session.compact(true).await.unwrap().is_none());
}

#[tokio::test]
async fn permission_mode_setter_validates() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        RuntimeHooks::new(),
    );
    assert!(
        session
            .set_permission_mode(PermissionMode::new("custom-mode"))
            .is_err()
    );
    assert_eq!(session.permission_mode().as_str(), "bypass");
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DONT_ASK))
        .unwrap();
    assert_eq!(session.permission_mode().as_str(), "dont-ask");

    let error = session.switch_model("   ").unwrap_err();
    assert!(!error.to_string().is_empty());
}

#[tokio::test]
async fn explicit_compaction_handler_is_used_by_middleware_configuration() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![text_events("ok")]));
    let calls = Arc::new(AtomicUsize::new(0));
    let hooks = RuntimeHooks::new().with_compaction_handler(Arc::new(CountingCompactionHandler {
        calls: calls.clone(),
    }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );
    let reason = session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn run_command_expands_skill_with_directory_and_args() {
    let env = TestEnv::new();
    let skill_dir = env.config_dir.join("skills").join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review\n---\nCheck scripts/check.sh.\n",
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        RuntimeHooks::new(),
    );
    let expected_dir = std::fs::canonicalize(&skill_dir).unwrap();
    let expanded = session.run_command("review", "src/main.rs").await.unwrap();
    assert!(
        expanded.contains(&format!("Skill directory: {}", expected_dir.display())),
        "{expanded}"
    );
    assert!(expanded.contains("Check scripts/check.sh."), "{expanded}");
    assert!(
        expanded.ends_with("\n\nArguments:\nsrc/main.rs"),
        "{expanded}"
    );
}

#[tokio::test]
async fn post_commit_compaction_cancellation_completes_cleanly_without_compact_failed() {
    use std::sync::Mutex;

    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::{Hook, HookEvent, Message};
    use loom_resources::{BoundedSkillLoadCache, SkillCacheKey, SkillLoadCache};
    use loom_runtime::RuntimeCompactionHandler;
    use loom_session::{
        CommitReceipt, DurabilityLevel, EntryId, Session, SessionEntry, SessionStore,
        SessionSummary, WriterLease,
    };

    struct PostCommitCancelStore {
        inner: Arc<dyn SessionStore>,
        cancel_on_compaction_commit: Mutex<Option<CancellationToken>>,
    }

    impl PostCommitCancelStore {
        fn new(inner: Arc<dyn SessionStore>) -> Self {
            Self {
                inner,
                cancel_on_compaction_commit: Mutex::new(None),
            }
        }

        fn arm(&self, cancel: CancellationToken) {
            *self.cancel_on_compaction_commit.lock().unwrap() = Some(cancel);
        }

        fn maybe_fire(&self, kind: &EntryKind) {
            if matches!(kind, EntryKind::Compaction { .. })
                && let Some(cancel) = self.cancel_on_compaction_commit.lock().unwrap().take()
            {
                cancel.cancel();
            }
        }
    }

    impl SessionStore for PostCommitCancelStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<Session, LoomError> {
            self.inner.load(id)
        }
        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }
        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            let entry = self.inner.append(id, kind)?;
            self.maybe_fire(&entry.kind);
            Ok(entry)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            let entry = self.inner.append_from(id, parent_id, kind)?;
            self.maybe_fire(&entry.kind);
            Ok(entry)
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
            build: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
        ) -> Result<Option<SessionEntry>, LoomError> {
            let entry = self.inner.append_transaction(id, build)?;
            if let Some(ref committed) = entry {
                self.maybe_fire(&committed.kind);
            }
            Ok(entry)
        }
        fn commit_batch(
            &self,
            id: &str,
            lease: Option<&WriterLease>,
            branch_id: &str,
            kinds: Vec<EntryKind>,
            parent_id: Option<&EntryId>,
            expected_revision: Option<loom_core::CommitSeq>,
            durability: DurabilityLevel,
        ) -> Result<CommitReceipt, LoomError> {
            let receipt = self.inner.commit_batch(
                id,
                lease,
                branch_id,
                kinds,
                parent_id,
                expected_revision,
                durability,
            )?;
            for entry in &receipt.entries {
                self.maybe_fire(&entry.kind);
            }
            Ok(receipt)
        }
        fn supports_writer_leases(&self) -> bool {
            self.inner.supports_writer_leases()
        }
        fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
            self.inner.acquire_writer(id)
        }
        fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
            self.inner.release_writer(lease)
        }
        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
    }

    struct RecordingCompactHook {
        events: Arc<Mutex<Vec<HookEvent>>>,
    }

    #[async_trait]
    impl Hook for RecordingCompactHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(
                event,
                HookEvent::CompactAfter { .. } | HookEvent::CompactFailed { .. }
            ) {
                self.events.lock().unwrap().push(event.clone());
            }
            Ok(())
        }
    }

    // 1. Direct `RuntimeCompactionHandler` with `run_before_hook = true`.
    let base_store = Arc::new(loom_testing::MemorySessionStore::new());
    let wrapped_store = Arc::new(PostCommitCancelStore::new(base_store.clone()));
    let created = wrapped_store.create().unwrap();
    for msg in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        wrapped_store
            .append(&created.id, EntryKind::Message { message: msg })
            .unwrap();
    }
    let handler_events = Arc::new(Mutex::new(Vec::new()));
    let mut handler_hooks = loom_core::HookRegistry::new();
    handler_hooks.add(Arc::new(RecordingCompactHook {
        events: handler_events.clone(),
    }));
    let skill_cache = Arc::new(BoundedSkillLoadCache::new());
    let cache_key = SkillCacheKey::new("demo", "digest", 0, 1024);
    skill_cache.record(cache_key.clone());
    let mut compaction_cfg = loom_session::CompactionConfig::new(1000);
    compaction_cfg.keep_turns = 1;
    let handler = RuntimeCompactionHandler::new(
        wrapped_store.clone(),
        created.id.clone(),
        compaction_cfg,
        Arc::new(StubSummarizer),
    )
    .with_hooks(handler_hooks)
    .with_skill_cache(skill_cache.clone());

    let cancel = CancellationToken::new();
    wrapped_store.arm(cancel.clone());
    let projected = handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .expect("post-commit cancellation must complete committed compaction cleanly")
        .expect("compacted projection must be returned");
    assert!(cancel.is_cancelled());
    assert!(
        !skill_cache.contains(&cache_key),
        "skill_load_cache must be cleared"
    );
    assert!(
        projected.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            loom_core::ContentBlock::Text { text } if text.contains("compaction summary")
        ))),
        "returned projection must include committed compaction summary"
    );
    let recorded = handler_events.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|e| matches!(e, HookEvent::CompactFailed { .. })),
        "committed compaction must NOT emit CompactFailed: {recorded:?}"
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { .. }))
            .count(),
        1,
        "committed compaction must emit CompactAfter: {recorded:?}"
    );

    // 2. End-to-end `RuntimeSession::compact_with_cancel`.
    let env = TestEnv::new();
    let session_store = Arc::new(PostCommitCancelStore::new(env.store.clone()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_events("first reply"),
        text_events("second reply"),
    ]));
    let session_events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(RecordingCompactHook {
        events: session_events.clone(),
    }));
    let session_skill_cache = Arc::new(BoundedSkillLoadCache::new());
    session_skill_cache.record(cache_key.clone());
    hooks = hooks.with_skill_load_cache(session_skill_cache.clone());
    let options = env
        .options()
        .without_extensions()
        .with_session_store(session_store.clone())
        .with_summarizer(Arc::new(StubSummarizer));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();
    for prompt in ["first", "second"] {
        session
            .run_turn(prompt, CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
    }
    let session_cancel = CancellationToken::new();
    session_store.arm(session_cancel.clone());
    let committed_entry = session
        .compact_with_cancel(true, session_cancel.clone())
        .await
        .expect("RuntimeSession::compact_with_cancel must succeed once committed")
        .expect("committed compaction entry must be returned");
    assert!(session_cancel.is_cancelled());
    assert!(matches!(committed_entry.kind, EntryKind::Compaction { .. }));
    assert!(!session_skill_cache.contains(&cache_key));
    let session_recorded = session_events.lock().unwrap().clone();
    assert!(
        !session_recorded
            .iter()
            .any(|e| matches!(e, HookEvent::CompactFailed { .. })),
        "session compaction must NOT emit CompactFailed after commit: {session_recorded:?}"
    );
    assert_eq!(
        session_recorded
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { .. }))
            .count(),
        1,
        "session compaction must emit CompactAfter after commit: {session_recorded:?}"
    );
    let live_projected = session.project().unwrap();
    assert!(
        live_projected
            .iter()
            .any(|m| m.content.iter().any(|b| matches!(
                b,
                loom_core::ContentBlock::Text { text } if text.contains("compaction summary")
            )))
    );
}

#[tokio::test]
async fn cache_clearing_compaction_handler_forwards_request_and_threshold() {
    use loom_compaction::CompactionRequest;
    use loom_resources::{BoundedSkillLoadCache, SkillCacheKey, SkillLoadCache};
    use loom_runtime::CacheClearingCompactionHandler;

    struct CaptureCompaction {
        seen_trigger: std::sync::Mutex<Option<CompactionTrigger>>,
        seen_instructions: std::sync::Mutex<Option<String>>,
        seen_cancelled: std::sync::Mutex<Option<bool>>,
        return_some: std::sync::atomic::AtomicBool,
        threshold_result: bool,
    }

    #[async_trait]
    impl CompactionHandler for CaptureCompaction {
        async fn compact(
            &self,
            request: CompactionRequest<'_>,
        ) -> Result<Option<Vec<loom_core::Message>>, LoomError> {
            *self.seen_trigger.lock().unwrap() = Some(request.trigger);
            *self.seen_instructions.lock().unwrap() = request.instructions.map(str::to_string);
            *self.seen_cancelled.lock().unwrap() = Some(request.cancel.is_cancelled());
            if self.return_some.load(Ordering::SeqCst) {
                Ok(Some(vec![loom_core::Message::user("summary")]))
            } else {
                Ok(None)
            }
        }

        fn should_compact_threshold(&self, estimated_tokens: usize) -> bool {
            self.threshold_result && estimated_tokens > 10
        }
    }

    let inner = Arc::new(CaptureCompaction {
        seen_trigger: std::sync::Mutex::new(None),
        seen_instructions: std::sync::Mutex::new(None),
        seen_cancelled: std::sync::Mutex::new(None),
        return_some: std::sync::atomic::AtomicBool::new(false),
        threshold_result: true,
    });
    let cache = Arc::new(BoundedSkillLoadCache::new());
    let key = SkillCacheKey::new("demo", "digest", 0, 100);
    cache.record(key.clone());
    let wrapper = CacheClearingCompactionHandler::new(inner.clone(), cache.clone());

    assert!(!wrapper.should_compact_threshold(5));
    assert!(wrapper.should_compact_threshold(42));

    let cancel = CancellationToken::new();
    let none_out = wrapper
        .compact(
            CompactionRequest::new(CompactionTrigger::Manual, &cancel)
                .with_instructions(Some("keep errors")),
        )
        .await
        .unwrap();
    assert!(none_out.is_none());
    assert!(cache.contains(&key));
    assert_eq!(
        *inner.seen_trigger.lock().unwrap(),
        Some(CompactionTrigger::Manual)
    );
    assert_eq!(
        inner.seen_instructions.lock().unwrap().as_deref(),
        Some("keep errors")
    );
    assert_eq!(*inner.seen_cancelled.lock().unwrap(), Some(false));

    inner.return_some.store(true, Ordering::SeqCst);
    cancel.cancel();
    let some_out = wrapper
        .compact(CompactionRequest::new(
            CompactionTrigger::Overflow { attempt: 2 },
            &cancel,
        ))
        .await
        .unwrap();
    assert!(some_out.is_some());
    assert!(!cache.contains(&key));
    assert_eq!(
        *inner.seen_trigger.lock().unwrap(),
        Some(CompactionTrigger::Overflow { attempt: 2 })
    );
    assert_eq!(*inner.seen_cancelled.lock().unwrap(), Some(true));
}
