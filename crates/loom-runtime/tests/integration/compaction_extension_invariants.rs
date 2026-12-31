use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::{CompactionHandler, CompactionRequest};
use loom_core::{
    CancellationToken, CompactionTrigger, ErrorKind, Hook, HookRegistry, LoomError, Message,
    Middleware, MiddlewareContext, MiddlewareRegistry, Next,
};
use loom_runtime::session::compaction::{MiddlewareRegistryResolver, RuntimeCompactionHandler};
use loom_session::{CompactionConfig, EntryKind, SessionStore, Summarizer};
use loom_testing::MemorySessionStore;

struct RecordingSummaryHook {
    trace: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
    behavior: HookBehavior,
}

enum HookBehavior {
    Claim(String),
    Pass,
    Fail(String),
    Cancel(CancellationToken),
}

#[async_trait]
impl Hook for RecordingSummaryHook {
    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.behavior {
            HookBehavior::Claim(text) => {
                self.trace
                    .lock()
                    .unwrap()
                    .push("hook:compact_summary".to_string());
                Ok(Some(text.clone()))
            }
            HookBehavior::Pass => {
                self.trace
                    .lock()
                    .unwrap()
                    .push("hook:compact_summary".to_string());
                Ok(None)
            }
            HookBehavior::Fail(msg) => {
                self.trace.lock().unwrap().push("hook:err".to_string());
                Err(LoomError::new(ErrorKind::Internal, msg.clone()))
            }
            HookBehavior::Cancel(cancel) => {
                self.trace.lock().unwrap().push("hook:cancel".to_string());
                cancel.cancel();
                Err(LoomError::cancel())
            }
        }
    }
}

struct TracingCompactionMiddleware {
    label: String,
    trace: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for TracingCompactionMiddleware {
    fn name(&self) -> &str {
        &self.label
    }

    async fn compaction(
        &self,
        _ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}:enter", self.label));
        let result = next.call(messages).await??;
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}:exit", self.label));
        Ok(format!("[{}:{result}]", self.label))
    }
}

struct SplitAwareSummarizer {
    trace: Arc<Mutex<Vec<String>>>,
    history_calls: Arc<AtomicUsize>,
    prefix_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Summarizer for SplitAwareSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.history_calls.fetch_add(1, Ordering::SeqCst);
        self.trace
            .lock()
            .unwrap()
            .push("summarizer:history".to_string());
        Ok("llm-history".to_string())
    }

    async fn summarize_turn_prefix_with_cancel(
        &self,
        _messages: &[Message],
        _instructions: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.prefix_calls.fetch_add(1, Ordering::SeqCst);
        self.trace
            .lock()
            .unwrap()
            .push("summarizer:turn_prefix".to_string());
        Ok("llm-turn-prefix".to_string())
    }
}

fn latest_compaction_summary(store: &dyn SessionStore, session_id: &str) -> String {
    store
        .load(session_id)
        .unwrap()
        .current_path()
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Compaction { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("compaction entry expected")
}

fn seed_split_turn_session(store: &dyn SessionStore, session_id: &str) {
    for msg in [
        Message::user("earlier turn question with enough text to summarize"),
        Message::assistant_text("earlier turn reply with enough text to summarize"),
        Message::user("split turn user prompt with enough words to exceed tiny keep budget"),
        Message::assistant_text("split turn kept assistant reply"),
    ] {
        store
            .append(session_id, EntryKind::Message { message: msg })
            .unwrap();
    }
}

fn two_layer_middleware_resolver(trace: &Arc<Mutex<Vec<String>>>) -> MiddlewareRegistryResolver {
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(TracingCompactionMiddleware {
        label: "outer".to_string(),
        trace: Arc::clone(trace),
    }));
    registry.add(Arc::new(TracingCompactionMiddleware {
        label: "inner".to_string(),
        trace: Arc::clone(trace),
    }));
    Arc::new(move || registry.clone())
}

#[tokio::test]
async fn split_turn_compaction_routes_history_and_turn_prefix_through_onion_and_hook() {
    let store = Arc::new(MemorySessionStore::new());
    let mut cfg = CompactionConfig::new(1000);
    cfg.keep_turns = 1;
    cfg.keep_recent_tokens = 1;

    // 1. Claimed summary covers both history and split turn prefix inside the onion.
    let s1 = store.create().unwrap();
    seed_split_turn_session(store.as_ref(), &s1.id);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let history_calls = Arc::new(AtomicUsize::new(0));
    let prefix_calls = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingSummaryHook {
        trace: Arc::clone(&trace),
        calls: Arc::clone(&hook_calls),
        behavior: HookBehavior::Claim("hook-claimed".to_string()),
    }));
    let handler = RuntimeCompactionHandler::new(
        store.clone(),
        s1.id.clone(),
        cfg.clone(),
        Arc::new(SplitAwareSummarizer {
            trace: Arc::clone(&trace),
            history_calls: Arc::clone(&history_calls),
            prefix_calls: Arc::clone(&prefix_calls),
        }),
    )
    .with_hooks(hooks)
    .with_middlewares(two_layer_middleware_resolver(&trace));

    handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("split turn compaction should succeed");
    assert_eq!(
        *trace.lock().unwrap(),
        vec![
            "outer:enter",
            "inner:enter",
            "hook:compact_summary",
            "inner:exit",
            "outer:exit",
            "outer:enter",
            "inner:enter",
            "hook:compact_summary",
            "inner:exit",
            "outer:exit",
        ]
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
    assert_eq!(history_calls.load(Ordering::SeqCst), 0);
    assert_eq!(prefix_calls.load(Ordering::SeqCst), 0);
    let summary = latest_compaction_summary(store.as_ref(), &s1.id);
    assert!(summary.contains("[outer:[inner:hook-claimed]]"));
    assert!(summary.contains("**Turn Context (split turn):**"));

    // 2. Unclaimed hook delegates history to summarize and turn prefix to summarize_turn_prefix_with_cancel.
    let s2 = store.create().unwrap();
    seed_split_turn_session(store.as_ref(), &s2.id);
    let fb_trace = Arc::new(Mutex::new(Vec::new()));
    let fb_hook_calls = Arc::new(AtomicUsize::new(0));
    let fb_history_calls = Arc::new(AtomicUsize::new(0));
    let fb_prefix_calls = Arc::new(AtomicUsize::new(0));
    let mut fb_hooks = HookRegistry::new();
    fb_hooks.add(Arc::new(RecordingSummaryHook {
        trace: Arc::clone(&fb_trace),
        calls: Arc::clone(&fb_hook_calls),
        behavior: HookBehavior::Pass,
    }));
    let fb_handler = RuntimeCompactionHandler::new(
        store.clone(),
        s2.id.clone(),
        cfg,
        Arc::new(SplitAwareSummarizer {
            trace: Arc::clone(&fb_trace),
            history_calls: Arc::clone(&fb_history_calls),
            prefix_calls: Arc::clone(&fb_prefix_calls),
        }),
    )
    .with_hooks(fb_hooks)
    .with_middlewares(two_layer_middleware_resolver(&fb_trace));

    fb_handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("split turn fallback compaction should succeed");
    assert_eq!(
        *fb_trace.lock().unwrap(),
        vec![
            "outer:enter",
            "inner:enter",
            "hook:compact_summary",
            "summarizer:history",
            "inner:exit",
            "outer:exit",
            "outer:enter",
            "inner:enter",
            "hook:compact_summary",
            "summarizer:turn_prefix",
            "inner:exit",
            "outer:exit",
        ]
    );
    assert_eq!(fb_hook_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fb_history_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fb_prefix_calls.load(Ordering::SeqCst), 1);
    let fb_summary = latest_compaction_summary(store.as_ref(), &s2.id);
    assert!(fb_summary.contains("[outer:[inner:llm-history]]"));
    assert!(fb_summary.contains("[outer:[inner:llm-turn-prefix]]"));
}

#[tokio::test]
async fn compact_summary_error_fails_open_inside_onion_while_cancellation_aborts_without_fallback()
{
    let store = Arc::new(MemorySessionStore::new());
    let mut cfg = CompactionConfig::new(1000);
    cfg.keep_turns = 1;

    // 1. Hook error fails open to LLM summarizer inside the compaction middleware onion.
    let s1 = store.create().unwrap();
    for msg in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store
            .append(&s1.id, EntryKind::Message { message: msg })
            .unwrap();
    }
    let trace = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let history_calls = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingSummaryHook {
        trace: Arc::clone(&trace),
        calls: Arc::clone(&hook_calls),
        behavior: HookBehavior::Fail("hook exploded".to_string()),
    }));
    let handler = RuntimeCompactionHandler::new(
        store.clone(),
        s1.id.clone(),
        cfg.clone(),
        Arc::new(SplitAwareSummarizer {
            trace: Arc::clone(&trace),
            history_calls: Arc::clone(&history_calls),
            prefix_calls: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .with_hooks(hooks)
    .with_middlewares(two_layer_middleware_resolver(&trace));

    handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("fail-open compact.summary error must fall back to LLM summarizer");
    assert_eq!(
        *trace.lock().unwrap(),
        vec![
            "outer:enter",
            "inner:enter",
            "hook:err",
            "summarizer:history",
            "inner:exit",
            "outer:exit",
        ]
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    assert_eq!(history_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        latest_compaction_summary(store.as_ref(), &s1.id),
        "[outer:[inner:llm-history]]"
    );

    // 2. Cancellation inside compact.summary aborts cleanly without falling back to LLM.
    let s2 = store.create().unwrap();
    for msg in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store
            .append(&s2.id, EntryKind::Message { message: msg })
            .unwrap();
    }
    let leaf_before = store.load(&s2.id).unwrap().leaf;
    let cancel = CancellationToken::new();
    let cancel_trace = Arc::new(Mutex::new(Vec::new()));
    let cancel_hook_calls = Arc::new(AtomicUsize::new(0));
    let cancel_llm_calls = Arc::new(AtomicUsize::new(0));
    let mut cancel_hooks = HookRegistry::new();
    cancel_hooks.add(Arc::new(RecordingSummaryHook {
        trace: Arc::clone(&cancel_trace),
        calls: Arc::clone(&cancel_hook_calls),
        behavior: HookBehavior::Cancel(cancel.clone()),
    }));
    let cancel_handler = RuntimeCompactionHandler::new(
        store.clone(),
        s2.id.clone(),
        cfg,
        Arc::new(SplitAwareSummarizer {
            trace: Arc::clone(&cancel_trace),
            history_calls: Arc::clone(&cancel_llm_calls),
            prefix_calls: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .with_hooks(cancel_hooks)
    .with_middlewares(two_layer_middleware_resolver(&cancel_trace));

    let err = cancel_handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert_eq!(cancel_hook_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        cancel_llm_calls.load(Ordering::SeqCst),
        0,
        "cancelled compact.summary must not fall back to LLM summarizer"
    );
    assert_eq!(store.load(&s2.id).unwrap().leaf, leaf_before);
}

#[cfg(feature = "extensions")]
mod extension_compaction_invariants {
    use std::sync::Arc;

    use async_trait::async_trait;
    use loom_artifacts::BlobStore;
    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::{
        CancellationToken, CompactionTrigger, ContentBlock, LoomError, MediaKind, MediaSource,
        Message, Role,
    };
    use loom_ext::abi::{
        AbiCompactionHandler, AbiCompactionRequest, AbiCompactionResult, AbiExecutionScope,
    };
    use loom_resources::{BoundedSkillLoadCache, SkillCacheKey, SkillLoadCache};
    use loom_runtime::session::compaction::AbiCompactionHandlerAdapter;
    use loom_session::{EntryKind, SessionStore};
    use loom_testing::{MemoryBlobStore, MemorySessionStore};
    use serde_json::json;

    struct FnCompaction<F>(F);

    #[async_trait]
    impl<F> AbiCompactionHandler for FnCompaction<F>
    where
        F: Fn(AbiCompactionRequest) -> Option<Vec<Message>> + Send + Sync,
    {
        async fn compact(
            &self,
            request: AbiCompactionRequest,
            _scope: &AbiExecutionScope,
            _cancel: &CancellationToken,
        ) -> Result<AbiCompactionResult, LoomError> {
            Ok(AbiCompactionResult {
                messages: (self.0)(request),
            })
        }
    }

    fn adapter_with<F>(
        store: Arc<dyn SessionStore>,
        session_id: &str,
        cache: Option<Arc<dyn SkillLoadCache>>,
        f: F,
    ) -> AbiCompactionHandlerAdapter
    where
        F: Fn(AbiCompactionRequest) -> Option<Vec<Message>> + Send + Sync + 'static,
    {
        let sid = session_id.to_string();
        let mut adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(FnCompaction(f)),
            store,
            Arc::new(move || AbiExecutionScope::root(sid.clone())),
        );
        if let Some(cache) = cache {
            adapter = adapter.with_skill_cache(cache);
        }
        adapter
    }

    #[tokio::test]
    async fn unchanged_compacted_and_prompt_snapshot_only_sessions_are_no_ops() {
        let store = Arc::new(MemorySessionStore::new());
        let cache = Arc::new(BoundedSkillLoadCache::new());
        let key = SkillCacheKey::new("demo", "digest", 0, 1024);

        // 1. Already partially compacted session returned unchanged -> Ok(None), cache preserved.
        let s_partial = store.create().unwrap();
        let e1 = store
            .append(
                &s_partial.id,
                EntryKind::Message {
                    message: Message::user("u1"),
                },
            )
            .unwrap();
        let e2 = store
            .append(
                &s_partial.id,
                EntryKind::Message {
                    message: Message::user("u2"),
                },
            )
            .unwrap();
        store
            .append(
                &s_partial.id,
                EntryKind::Compaction {
                    summary: "prior summary".to_string(),
                    replaces_up_to: e1.id,
                    tokens_before: Some(10),
                    first_kept_entry_id: Some(e2.id),
                },
            )
            .unwrap();
        let leaf_partial = store.load(&s_partial.id).unwrap().leaf;
        cache.record(key.clone());
        let partial_adapter =
            adapter_with(store.clone(), &s_partial.id, Some(cache.clone()), |req| {
                Some(req.messages)
            });
        assert_eq!(
            partial_adapter
                .compact(CompactionRequest::new(
                    CompactionTrigger::Manual,
                    &CancellationToken::new()
                ))
                .await
                .unwrap(),
            None
        );
        assert_eq!(store.load(&s_partial.id).unwrap().leaf, leaf_partial);
        assert!(cache.contains(&key));

        // 2. Already fully compacted session returned unchanged -> Ok(None), cache preserved.
        let s_full = store.create().unwrap();
        let f1 = store
            .append(
                &s_full.id,
                EntryKind::Message {
                    message: Message::user("u1"),
                },
            )
            .unwrap();
        store
            .append(
                &s_full.id,
                EntryKind::Compaction {
                    summary: "only summary".to_string(),
                    replaces_up_to: f1.id,
                    tokens_before: Some(5),
                    first_kept_entry_id: None,
                },
            )
            .unwrap();
        let leaf_full = store.load(&s_full.id).unwrap().leaf;
        cache.record(key.clone());
        let full_adapter = adapter_with(store.clone(), &s_full.id, Some(cache.clone()), |req| {
            Some(req.messages)
        });
        assert_eq!(
            full_adapter
                .compact(CompactionRequest::new(
                    CompactionTrigger::Manual,
                    &CancellationToken::new()
                ))
                .await
                .unwrap(),
            None
        );
        assert_eq!(store.load(&s_full.id).unwrap().leaf, leaf_full);
        assert!(cache.contains(&key));

        // 3. PromptSnapshot-only session (non-empty path, empty projection) returning [] -> Ok(None).
        let s_prompt = store.create().unwrap();
        store
            .append(
                &s_prompt.id,
                EntryKind::PromptSnapshot {
                    prompt: "system prompt".to_string(),
                    sections: Vec::new(),
                    tools: Vec::new(),
                    changed_sections: None,
                    tools_changed: false,
                },
            )
            .unwrap();
        let leaf_prompt = store.load(&s_prompt.id).unwrap().leaf;
        cache.record(key.clone());
        let prompt_adapter =
            adapter_with(store.clone(), &s_prompt.id, Some(cache.clone()), |req| {
                assert!(req.messages.is_empty());
                Some(Vec::new())
            });
        assert_eq!(
            prompt_adapter
                .compact(CompactionRequest::new(
                    CompactionTrigger::Manual,
                    &CancellationToken::new()
                ))
                .await
                .unwrap(),
            None
        );
        assert_eq!(store.load(&s_prompt.id).unwrap().leaf, leaf_prompt);
        assert!(cache.contains(&key));
    }

    #[tokio::test]
    async fn extension_compaction_rejects_split_tool_call_and_tool_result_suffixes() {
        let store = Arc::new(MemorySessionStore::new());

        // 1. Kept suffix starting at Role::Tool without its Assistant ToolCall.
        let s1 = store.create().unwrap();
        for msg in [
            Message::user("u1"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::tool_call(
                    "call_1",
                    "read",
                    json!({"path": "a"}),
                )],
            ),
            Message::new(
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "call_1",
                    Some("read".to_string()),
                    vec![ContentBlock::text("contents")],
                    false,
                )],
            ),
        ] {
            store
                .append(&s1.id, EntryKind::Message { message: msg })
                .unwrap();
        }
        let leaf1 = store.load(&s1.id).unwrap().leaf;
        let a1 = adapter_with(store.clone(), &s1.id, None, |req| {
            Some(vec![
                Message::user("summary"),
                req.messages.last().unwrap().clone(),
            ])
        });
        assert!(
            a1.compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new()
            ))
            .await
            .is_err()
        );
        assert_eq!(store.load(&s1.id).unwrap().leaf, leaf1);

        // 2. Kept suffix starting at mixed User(Text + ToolResult) without its ToolCall.
        let s2 = store.create().unwrap();
        for msg in [
            Message::user("u1"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::tool_call(
                    "call_2",
                    "read",
                    json!({"path": "b"}),
                )],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("interleaved note"),
                    ContentBlock::tool_result(
                        "call_2",
                        Some("read".to_string()),
                        vec![ContentBlock::text("contents")],
                        false,
                    ),
                ],
            ),
        ] {
            store
                .append(&s2.id, EntryKind::Message { message: msg })
                .unwrap();
        }
        let leaf2 = store.load(&s2.id).unwrap().leaf;
        let a2 = adapter_with(store.clone(), &s2.id, None, |req| {
            Some(vec![
                Message::user("summary"),
                req.messages.last().unwrap().clone(),
            ])
        });
        assert!(
            a2.compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new()
            ))
            .await
            .is_err()
        );
        assert_eq!(store.load(&s2.id).unwrap().leaf, leaf2);

        // 3. Kept suffix starting at User("between") followed by orphaned Role::Tool.
        let s3 = store.create().unwrap();
        for msg in [
            Message::user("u1"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::tool_call(
                    "call_3",
                    "read",
                    json!({"path": "c"}),
                )],
            ),
            Message::user("between"),
            Message::new(
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "call_3",
                    Some("read".to_string()),
                    vec![ContentBlock::text("contents")],
                    false,
                )],
            ),
        ] {
            store
                .append(&s3.id, EntryKind::Message { message: msg })
                .unwrap();
        }
        let leaf3 = store.load(&s3.id).unwrap().leaf;
        let a3 = adapter_with(store.clone(), &s3.id, None, |req| {
            Some(vec![
                Message::user("summary"),
                req.messages[2].clone(),
                req.messages[3].clone(),
            ])
        });
        assert!(
            a3.compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new()
            ))
            .await
            .is_err()
        );
        assert_eq!(store.load(&s3.id).unwrap().leaf, leaf3);
    }

    #[tokio::test]
    async fn extension_compaction_enforces_strict_summary_allowlist_and_boundaries() {
        let store = Arc::new(MemorySessionStore::new());
        let blobs = Arc::new(MemoryBlobStore::new());
        let artifact = blobs.put(b"img".to_vec()).await.unwrap();

        let s = store.create().unwrap();
        for msg in [
            Message::user("u1"),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ] {
            store
                .append(&s.id, EntryKind::Message { message: msg })
                .unwrap();
        }
        let leaf = store.load(&s.id).unwrap().leaf;

        // Every invalid summary / truncation / non-replacing shape must fail closed.
        let invalid_cases: Vec<(&str, Vec<Message>)> = vec![
            ("empty list", vec![]),
            ("whitespace-only summary", vec![Message::user("   \n\t  ")]),
            (
                "prefix-only whitespace summary",
                vec![
                    Message::user("[compaction summary]\n   "),
                    Message::assistant_text("a2"),
                ],
            ),
            (
                "edited assistant tail with kept_len == 0",
                vec![
                    Message::user("summary"),
                    Message::assistant_text("edited a2"),
                ],
            ),
            (
                "assistant-only summary",
                vec![Message::assistant_text("summary as assistant")],
            ),
            (
                "thinking block in summary",
                vec![Message::new(
                    Role::User,
                    vec![
                        ContentBlock::text("summary"),
                        ContentBlock::thinking("hidden thought"),
                    ],
                )],
            ),
            (
                "hint block in summary",
                vec![Message::new(
                    Role::User,
                    vec![ContentBlock::text("summary"), ContentBlock::hint("nudge")],
                )],
            ),
            (
                "pure truncation of multiple kept entries",
                vec![Message::user("u2"), Message::assistant_text("a2")],
            ),
            (
                "pure truncation of single assistant tail",
                vec![Message::assistant_text("a2")],
            ),
            (
                "prepending summary while keeping all uncompacted entries",
                vec![
                    Message::user("prepended summary"),
                    Message::user("u1"),
                    Message::assistant_text("a1"),
                    Message::user("u2"),
                    Message::assistant_text("a2"),
                ],
            ),
        ];

        for (label, output) in invalid_cases {
            let candidate = output.clone();
            let adapter =
                adapter_with(store.clone(), &s.id, None, move |_| Some(candidate.clone()));
            assert!(
                adapter
                    .compact(CompactionRequest::new(
                        CompactionTrigger::Manual,
                        &CancellationToken::new()
                    ))
                    .await
                    .is_err(),
                "case `{label}` must fail closed"
            );
            assert_eq!(
                store.load(&s.id).unwrap().leaf,
                leaf,
                "case `{label}` must not persist an entry"
            );
        }

        // Pure truncation of a single media User message at the tail also fails closed.
        let s_media = store.create().unwrap();
        let media_msg = Message::new(
            Role::User,
            vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Artifact(artifact),
                name: Some("pic.png".to_string()),
            }],
        );
        store
            .append(
                &s_media.id,
                EntryKind::Message {
                    message: Message::user("old"),
                },
            )
            .unwrap();
        store
            .append(
                &s_media.id,
                EntryKind::Message {
                    message: media_msg.clone(),
                },
            )
            .unwrap();
        let leaf_media = store.load(&s_media.id).unwrap().leaf;
        let media_adapter = adapter_with(store.clone(), &s_media.id, None, move |_| {
            Some(vec![media_msg.clone()])
        });
        assert!(
            media_adapter
                .compact(CompactionRequest::new(
                    CompactionTrigger::Manual,
                    &CancellationToken::new()
                ))
                .await
                .is_err()
        );
        assert_eq!(store.load(&s_media.id).unwrap().leaf, leaf_media);

        // Single-message User text summary whose text collides with the last backed
        // User message performs a clean full replacement (no "[extension compaction]").
        let s_collide = store.create().unwrap();
        store
            .append(
                &s_collide.id,
                EntryKind::Message {
                    message: Message::user("turn 1"),
                },
            )
            .unwrap();
        store
            .append(
                &s_collide.id,
                EntryKind::Message {
                    message: Message::assistant_text("reply 1"),
                },
            )
            .unwrap();
        let last_entry = store
            .append(
                &s_collide.id,
                EntryKind::Message {
                    message: Message::user("done"),
                },
            )
            .unwrap();
        let collide_adapter = adapter_with(store.clone(), &s_collide.id, None, |_| {
            Some(vec![Message::user("done")])
        });
        let replaced = collide_adapter
            .compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new(),
            ))
            .await
            .unwrap()
            .expect("colliding single-message user summary must succeed");
        let loaded = store.load(&s_collide.id).unwrap();
        assert_eq!(replaced, loaded.project().unwrap());
        assert_eq!(replaced, vec![Message::user("[compaction summary]\ndone")]);
        match &loaded.current_path().unwrap().last().unwrap().kind {
            EntryKind::Compaction {
                summary,
                replaces_up_to,
                first_kept_entry_id,
                ..
            } => {
                assert_eq!(summary, "done");
                assert_eq!(replaces_up_to, &last_entry.id);
                assert_eq!(*first_kept_entry_id, None);
            }
            other => panic!("expected EntryKind::Compaction, got {other:?}"),
        }
    }
}
