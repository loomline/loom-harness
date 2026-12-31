use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::{CompactionHandler, CompactionRequest};
use loom_core::{
    CancellationToken, CompactionTrigger, Hook, HookRegistry, LoomError, Message, Middleware,
    MiddlewareContext, MiddlewareRegistry, Next,
};
use loom_runtime::session::compaction::{MiddlewareRegistryResolver, RuntimeCompactionHandler};
use loom_session::{CompactionConfig, EntryKind, SessionStore, Summarizer};
use loom_testing::MemorySessionStore;

struct RecordingCompactSummaryHook {
    trace: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
    claim: Option<String>,
}

#[async_trait]
impl Hook for RecordingCompactSummaryHook {
    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.trace
            .lock()
            .unwrap()
            .push("hook:compact_summary".to_string());
        Ok(self.claim.clone())
    }
}

struct RecordingCompactionMiddleware {
    label: String,
    trace: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
    short_circuit: Option<String>,
}

#[async_trait]
impl Middleware for RecordingCompactionMiddleware {
    fn name(&self) -> &str {
        &self.label
    }

    async fn compaction(
        &self,
        _ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}:enter", self.label));
        if let Some(summary) = &self.short_circuit {
            self.trace
                .lock()
                .unwrap()
                .push(format!("{}:short_circuit", self.label));
            return Ok(summary.clone());
        }
        let inner = next.call(messages).await??;
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}:exit", self.label));
        Ok(format!("[{}:{inner}]", self.label))
    }
}

struct RecordingSummarizer {
    trace: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
    text: String,
}

#[async_trait]
impl Summarizer for RecordingSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.trace
            .lock()
            .unwrap()
            .push("summarizer:llm".to_string());
        Ok(self.text.clone())
    }
}

fn seed_two_turns(store: &dyn SessionStore, session_id: &str) {
    for msg in [
        Message::user("old user question"),
        Message::assistant_text("old assistant reply"),
        Message::user("recent user question"),
        Message::assistant_text("recent assistant reply"),
    ] {
        store
            .append(session_id, EntryKind::Message { message: msg })
            .unwrap();
    }
}

fn latest_compaction_summary(store: &dyn SessionStore, session_id: &str) -> String {
    let session = store.load(session_id).unwrap();
    session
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

#[tokio::test]
async fn runtime_compaction_middleware_onion_wraps_claimed_summary_hook() {
    let store = Arc::new(MemorySessionStore::new());
    let created = store.create().unwrap();
    seed_two_turns(store.as_ref(), &created.id);

    let trace = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let outer_calls = Arc::new(AtomicUsize::new(0));
    let inner_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls = Arc::new(AtomicUsize::new(0));

    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingCompactSummaryHook {
        trace: Arc::clone(&trace),
        calls: Arc::clone(&hook_calls),
        claim: Some("claimed-by-hook".to_string()),
    }));

    let mut middlewares = MiddlewareRegistry::new();
    middlewares.add(Arc::new(RecordingCompactionMiddleware {
        label: "outer".to_string(),
        trace: Arc::clone(&trace),
        calls: Arc::clone(&outer_calls),
        short_circuit: None,
    }));
    middlewares.add(Arc::new(RecordingCompactionMiddleware {
        label: "inner".to_string(),
        trace: Arc::clone(&trace),
        calls: Arc::clone(&inner_calls),
        short_circuit: None,
    }));
    let resolver: MiddlewareRegistryResolver = Arc::new(move || middlewares.clone());

    let mut cfg = CompactionConfig::new(1000);
    cfg.keep_turns = 1;
    let handler = RuntimeCompactionHandler::new(
        store.clone(),
        created.id.clone(),
        cfg.clone(),
        Arc::new(RecordingSummarizer {
            trace: Arc::clone(&trace),
            calls: Arc::clone(&llm_calls),
            text: "llm-fallback".to_string(),
        }),
    )
    .with_hooks(hooks)
    .with_middlewares(resolver);

    let replaced = handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("compaction should produce replacement messages");
    assert_eq!(
        *trace.lock().unwrap(),
        vec![
            "outer:enter",
            "inner:enter",
            "hook:compact_summary",
            "inner:exit",
            "outer:exit",
        ]
    );
    assert_eq!(outer_calls.load(Ordering::SeqCst), 1);
    assert_eq!(inner_calls.load(Ordering::SeqCst), 1);
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        llm_calls.load(Ordering::SeqCst),
        0,
        "claimed compact.summary must not invoke fallback LLM summarizer"
    );
    assert_eq!(
        latest_compaction_summary(store.as_ref(), &created.id),
        "[outer:[inner:claimed-by-hook]]"
    );
    assert_eq!(
        replaced,
        store.load(&created.id).unwrap().project().unwrap()
    );

    // Unclaimed hook falls back to LLM summarizer inside the same middleware onion.
    let fallback_session = store.create().unwrap();
    seed_two_turns(store.as_ref(), &fallback_session.id);
    let fb_trace = Arc::new(Mutex::new(Vec::new()));
    let fb_hook_calls = Arc::new(AtomicUsize::new(0));
    let fb_llm_calls = Arc::new(AtomicUsize::new(0));
    let mut fb_hooks = HookRegistry::new();
    fb_hooks.add(Arc::new(RecordingCompactSummaryHook {
        trace: Arc::clone(&fb_trace),
        calls: Arc::clone(&fb_hook_calls),
        claim: None,
    }));
    let mut fb_mws = MiddlewareRegistry::new();
    fb_mws.add(Arc::new(RecordingCompactionMiddleware {
        label: "outer".to_string(),
        trace: Arc::clone(&fb_trace),
        calls: Arc::new(AtomicUsize::new(0)),
        short_circuit: None,
    }));
    fb_mws.add(Arc::new(RecordingCompactionMiddleware {
        label: "inner".to_string(),
        trace: Arc::clone(&fb_trace),
        calls: Arc::new(AtomicUsize::new(0)),
        short_circuit: None,
    }));
    let fb_handler = RuntimeCompactionHandler::new(
        store.clone(),
        fallback_session.id.clone(),
        cfg.clone(),
        Arc::new(RecordingSummarizer {
            trace: Arc::clone(&fb_trace),
            calls: Arc::clone(&fb_llm_calls),
            text: "llm-fallback".to_string(),
        }),
    )
    .with_hooks(fb_hooks)
    .with_middlewares(Arc::new(move || fb_mws.clone()));

    fb_handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("fallback compaction should succeed");
    assert_eq!(
        *fb_trace.lock().unwrap(),
        vec![
            "outer:enter",
            "inner:enter",
            "hook:compact_summary",
            "summarizer:llm",
            "inner:exit",
            "outer:exit",
        ]
    );
    assert_eq!(fb_hook_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fb_llm_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        latest_compaction_summary(store.as_ref(), &fallback_session.id),
        "[outer:[inner:llm-fallback]]"
    );

    // Outer middleware short-circuit bypasses both compact.summary hook and LLM summarizer.
    let sc_session = store.create().unwrap();
    seed_two_turns(store.as_ref(), &sc_session.id);
    let sc_trace = Arc::new(Mutex::new(Vec::new()));
    let sc_hook_calls = Arc::new(AtomicUsize::new(0));
    let sc_llm_calls = Arc::new(AtomicUsize::new(0));
    let mut sc_hooks = HookRegistry::new();
    sc_hooks.add(Arc::new(RecordingCompactSummaryHook {
        trace: Arc::clone(&sc_trace),
        calls: Arc::clone(&sc_hook_calls),
        claim: Some("never-reached".to_string()),
    }));
    let mut sc_mws = MiddlewareRegistry::new();
    sc_mws.add(Arc::new(RecordingCompactionMiddleware {
        label: "cache".to_string(),
        trace: Arc::clone(&sc_trace),
        calls: Arc::new(AtomicUsize::new(0)),
        short_circuit: Some("cached-summary".to_string()),
    }));
    let sc_handler = RuntimeCompactionHandler::new(
        store.clone(),
        sc_session.id.clone(),
        cfg,
        Arc::new(RecordingSummarizer {
            trace: Arc::clone(&sc_trace),
            calls: Arc::clone(&sc_llm_calls),
            text: "never-reached-llm".to_string(),
        }),
    )
    .with_hooks(sc_hooks)
    .with_middlewares(Arc::new(move || sc_mws.clone()));

    sc_handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("short-circuit compaction should succeed");
    assert_eq!(
        *sc_trace.lock().unwrap(),
        vec!["cache:enter", "cache:short_circuit"]
    );
    assert_eq!(sc_hook_calls.load(Ordering::SeqCst), 0);
    assert_eq!(sc_llm_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        latest_compaction_summary(store.as_ref(), &sc_session.id),
        "cached-summary"
    );
}

#[cfg(feature = "extensions")]
mod extension_compaction_suffix_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use loom_artifacts::BlobStore;
    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::{
        AgentEndReason, CancellationToken, CompactionTrigger, ContentBlock, LoomError, MediaKind,
        MediaSource, Message, ModelEvent, Role,
    };
    use loom_ext::abi::{
        AbiCompactionHandler, AbiCompactionRequest, AbiCompactionResult, AbiExecutionScope,
        AbiManifest, COMPACTION_REGISTER, ExtensionContribution, ExtensionOrigin,
        HostServiceRouter, parse_abi_manifest_toml,
    };
    use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
    use loom_ext_host::{NativeExtension, StaticRustAdapter};
    use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
    use loom_runtime::session::compaction::AbiCompactionHandlerAdapter;
    use loom_runtime::{
        CompactionSettings, EnvKeys, ProviderModelConfig, ProviderSettings, RuntimeConfig,
        RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths, build_catalog, no_env,
        resolve_model,
    };
    use loom_session::{EntryKind, SessionStore};
    use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
    use serde_json::json;

    struct SuffixKeepingCompaction {
        summary_text: String,
        keep_tail: usize,
        remaining_runs: Option<std::sync::atomic::AtomicUsize>,
    }

    impl SuffixKeepingCompaction {
        fn new(summary_text: impl Into<String>, keep_tail: usize) -> Self {
            Self {
                summary_text: summary_text.into(),
                keep_tail,
                remaining_runs: None,
            }
        }

        fn once(summary_text: impl Into<String>, keep_tail: usize) -> Self {
            Self {
                summary_text: summary_text.into(),
                keep_tail,
                remaining_runs: Some(std::sync::atomic::AtomicUsize::new(1)),
            }
        }
    }

    #[async_trait]
    impl AbiCompactionHandler for SuffixKeepingCompaction {
        async fn compact(
            &self,
            request: AbiCompactionRequest,
            _scope: &AbiExecutionScope,
            _cancel: &CancellationToken,
        ) -> Result<AbiCompactionResult, LoomError> {
            if let Some(remaining) = &self.remaining_runs
                && remaining
                    .fetch_update(
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                        |n| n.checked_sub(1),
                    )
                    .is_err()
            {
                return Ok(AbiCompactionResult { messages: None });
            }
            let cut = request.messages.len().saturating_sub(self.keep_tail);
            let mut out = vec![Message::user(self.summary_text.clone())];
            out.extend_from_slice(&request.messages[cut..]);
            Ok(AbiCompactionResult {
                messages: Some(out),
            })
        }
    }

    struct StaticCompactionExt {
        id: String,
        handler: Arc<dyn AbiCompactionHandler>,
    }

    #[async_trait]
    impl NativeExtension for StaticCompactionExt {
        fn id(&self) -> &str {
            &self.id
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension(&self.id)
        }

        fn manifest(&self) -> AbiManifest {
            let toml = format!(
                "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [\"{COMPACTION_REGISTER}\"]\n",
                self.id
            );
            parse_abi_manifest_toml(&toml).unwrap()
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contribution = ExtensionContribution::new(self.id(), self.origin());
            contribution.compaction_handler = Some(Arc::clone(&self.handler));
            Ok(contribution)
        }
    }

    fn extension_spec_for(ext: Arc<dyn NativeExtension>) -> ExtensionHostSpec {
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
        let specs = adapter.extension_specs();
        ExtensionHostSpec::new()
            .with_adapter(adapter)
            .with_source(Arc::new(InMemoryRuntimeSource::new(specs)))
    }

    #[tokio::test]
    async fn extension_compaction_preserves_kept_tool_and_media_suffix_across_projection() {
        let store = Arc::new(MemorySessionStore::new());
        let blobs = Arc::new(MemoryBlobStore::new());
        let artifact = blobs.put(b"png-bytes".to_vec()).await.unwrap();
        let created = store.create().unwrap();
        let session_id = created.id.clone();

        let old_user = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("old prompt to summarize"),
                },
            )
            .unwrap();
        let old_assistant = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::assistant_text("old reply to summarize"),
                },
            )
            .unwrap();
        let kept_tool_call_msg = Message::new(
            Role::Assistant,
            vec![ContentBlock::tool_call(
                "call_1",
                "inspect",
                json!({ "path": "src/lib.rs" }),
            )],
        );
        let kept_tool_call = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: kept_tool_call_msg.clone(),
                },
            )
            .unwrap();
        let kept_tool_result_msg = Message::new(
            Role::Tool,
            vec![ContentBlock::tool_result(
                "call_1",
                Some("inspect".to_string()),
                vec![ContentBlock::text("fn kept() {}")],
                false,
            )],
        );
        let _kept_tool_result = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: kept_tool_result_msg.clone(),
                },
            )
            .unwrap();
        let kept_media_msg = Message::new(
            Role::User,
            vec![
                ContentBlock::text("kept screenshot"),
                ContentBlock::Media {
                    kind: MediaKind::Image,
                    media_type: "image/png".to_string(),
                    source: MediaSource::Artifact(artifact.clone()),
                    name: Some("screen.png".to_string()),
                },
            ],
        );
        let _kept_media = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: kept_media_msg.clone(),
                },
            )
            .unwrap();

        let scope_session_id = session_id.clone();
        let adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(SuffixKeepingCompaction::new("summary of earlier turns", 3)),
            store.clone(),
            Arc::new(move || AbiExecutionScope::root(scope_session_id.clone())),
        );

        let immediate = adapter
            .compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new(),
            ))
            .await
            .unwrap()
            .expect("extension compaction must return replacement messages");

        let persisted = store.load(&session_id).unwrap();
        let reprojected = persisted.project().unwrap();

        // Immediate replacement and subsequent session.project() must match identically.
        assert_eq!(immediate, reprojected);
        assert_eq!(reprojected.len(), 4);
        assert_eq!(
            reprojected[0],
            Message::user("[compaction summary]\nsummary of earlier turns")
        );
        assert_eq!(reprojected[1], kept_tool_call_msg);
        assert_eq!(reprojected[2], kept_tool_result_msg);
        assert_eq!(reprojected[3], kept_media_msg);

        // Verify persisted compaction metadata records inclusive first_kept_entry_id
        // and replaces_up_to pointing at the last replaced entry (not the leaf).
        let compaction_entry = persisted
            .current_path()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .expect("compaction entry must be persisted");
        match &compaction_entry.kind {
            EntryKind::Compaction {
                summary,
                replaces_up_to,
                first_kept_entry_id,
                ..
            } => {
                assert_eq!(summary, "summary of earlier turns");
                assert_eq!(replaces_up_to, &old_assistant.id);
                assert_ne!(replaces_up_to, &old_user.id);
                assert_eq!(
                    first_kept_entry_id.as_deref(),
                    Some(kept_tool_call.id.as_str())
                );
            }
            other => panic!("expected EntryKind::Compaction, got {other:?}"),
        }

        // End-to-end RuntimeSession check: run extension compaction inside a
        // live turn (emitting ContextReplaced on turn 1), then verify turn 2's
        // session.project() sends the exact same kept tool pair and media.
        let live_created = store.create().unwrap();
        let live_id = live_created.id.clone();
        for msg in [
            Message::user("live old prompt"),
            Message::assistant_text("live old reply"),
            kept_tool_call_msg.clone(),
            kept_tool_result_msg.clone(),
            kept_media_msg.clone(),
        ] {
            store
                .append(&live_id, EntryKind::Message { message: msg })
                .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut config = RuntimeConfig {
            model: Some("test-model".to_string()),
            provider: Some("fake".to_string()),
            compaction: Some(CompactionSettings {
                reserve_ratio: Some(0.2),
                keep_turns: Some(1),
                keep_recent_tokens: Some(1000),
            }),
            ..RuntimeConfig::default()
        };
        config.providers.insert(
            "fake".to_string(),
            ProviderSettings {
                kind: "openai".to_string(),
                models: vec![ProviderModelConfig {
                    id: "test-model".to_string(),
                    context_window: Some(4096),
                    max_output_tokens: Some(1024),
                    ..ProviderModelConfig::default()
                }],
                ..ProviderSettings::default()
            },
        );
        let catalog = build_catalog(&config);
        let env_keys = EnvKeys::new("", "", "");
        let resolved = resolve_model(&config, &catalog, &env_keys, "test-model", &no_env).unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant_text("turn 1 reply"))],
            vec![ModelEvent::Message(Message::assistant_text("turn 2 reply"))],
        ]));
        let mut session = RuntimeSession::resume(
            SessionPaths::new(dir.path(), ".loom"),
            config,
            resolved,
            &live_id,
            Some(provider.clone()),
            SessionOptions::new()
                .with_session_store(store.clone())
                .with_blob_store(blobs)
                .with_extension_host_spec(extension_spec_for(Arc::new(StaticCompactionExt {
                    id: "ext-suffix".to_string(),
                    // Keep [kept_tool_call, kept_tool_result, kept_media, turn1_user_prompt]
                    handler: Arc::new(SuffixKeepingCompaction::once("live ext summary", 4)),
                }))),
            RuntimeHooks::new(),
        )
        .unwrap();

        assert_eq!(
            session
                .run_turn("turn 1 follow up", CancellationToken::new(), &mut |_| {})
                .await
                .unwrap(),
            AgentEndReason::Completed
        );
        assert_eq!(
            session
                .run_turn("turn 2 follow up", CancellationToken::new(), &mut |_| {})
                .await
                .unwrap(),
            AgentEndReason::Completed
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        // Both turn 1 (immediate ContextReplaced) and turn 2 (reprojected from
        // persisted EntryKind::Compaction) must carry the summary + kept tool
        // call + kept tool result + kept media intact.
        for (turn_idx, req) in requests.iter().enumerate() {
            let sent = &req.messages;
            assert!(
                sent.iter().any(|m| m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::Text { text } if text.contains("live ext summary")
                ))),
                "turn {} missing summary: {sent:?}",
                turn_idx + 1
            );
            assert!(
                sent.iter().any(|m| m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::ToolCall { id, name, .. } if id == "call_1" && name == "inspect"
                ))),
                "turn {} missing kept ToolCall: {sent:?}",
                turn_idx + 1
            );
            assert!(
                sent.iter().any(|m| m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == "call_1"
                ))),
                "turn {} missing kept ToolResult: {sent:?}",
                turn_idx + 1
            );
            assert!(
                sent.iter().any(|m| m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::Media {
                        kind: MediaKind::Image,
                        ..
                    }
                ))),
                "turn {} missing kept Media: {sent:?}",
                turn_idx + 1
            );
        }
        session.shutdown();
    }

    #[tokio::test]
    async fn extension_compaction_single_summary_prefixed_summary_and_fail_closed_edge_cases() {
        let store = Arc::new(MemorySessionStore::new());

        // 1. Single-summary full replacement sets first_kept_entry_id: None and replaces_up_to: leaf.
        let s1 = store.create().unwrap();
        let _u1 = store
            .append(
                &s1.id,
                EntryKind::Message {
                    message: Message::user("turn 1"),
                },
            )
            .unwrap();
        let a1 = store
            .append(
                &s1.id,
                EntryKind::Message {
                    message: Message::assistant_text("reply 1"),
                },
            )
            .unwrap();
        let s1_id = s1.id.clone();
        let full_adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(SuffixKeepingCompaction::new("full replacement summary", 0)),
            store.clone(),
            Arc::new(move || AbiExecutionScope::root(s1_id.clone())),
        );
        let replaced = full_adapter
            .compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new(),
            ))
            .await
            .unwrap()
            .expect("full replacement must succeed");
        let loaded = store.load(&s1.id).unwrap();
        assert_eq!(replaced, loaded.project().unwrap());
        assert_eq!(
            replaced,
            vec![Message::user(
                "[compaction summary]\nfull replacement summary"
            )]
        );
        match &loaded.current_path().unwrap().last().unwrap().kind {
            EntryKind::Compaction {
                summary,
                replaces_up_to,
                first_kept_entry_id,
                ..
            } => {
                assert_eq!(summary, "full replacement summary");
                assert_eq!(replaces_up_to, &a1.id);
                assert_eq!(*first_kept_entry_id, None);
            }
            other => panic!("expected Compaction entry, got {other:?}"),
        }

        // 2. Summary already carrying "[compaction summary]\n" is not double-prefixed,
        // and re-summarizing while keeping all backed entries preserves replaces_up_to.
        let s2 = store.create().unwrap();
        let _e1 = store
            .append(
                &s2.id,
                EntryKind::Message {
                    message: Message::user("first"),
                },
            )
            .unwrap();
        let e2 = store
            .append(
                &s2.id,
                EntryKind::Message {
                    message: Message::assistant_text("second"),
                },
            )
            .unwrap();
        let e3 = store
            .append(
                &s2.id,
                EntryKind::Message {
                    message: Message::user("kept tail"),
                },
            )
            .unwrap();
        let s2_id = s2.id.clone();
        let prefixed_adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(SuffixKeepingCompaction::new(
                "[compaction summary]\nno double prefix",
                1,
            )),
            store.clone(),
            Arc::new(move || AbiExecutionScope::root(s2_id.clone())),
        );
        let first_pass = prefixed_adapter
            .compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new(),
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first_pass,
            vec![
                Message::user("[compaction summary]\nno double prefix"),
                Message::user("kept tail"),
            ]
        );
        let s2_id_second = s2.id.clone();
        let resummarize_adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(SuffixKeepingCompaction::new("refined summary", 1)),
            store.clone(),
            Arc::new(move || AbiExecutionScope::root(s2_id_second.clone())),
        );
        let second_pass = resummarize_adapter
            .compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new(),
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            second_pass,
            vec![
                Message::user("[compaction summary]\nrefined summary"),
                Message::user("kept tail"),
            ]
        );
        let s2_loaded = store.load(&s2.id).unwrap();
        match &s2_loaded.current_path().unwrap().last().unwrap().kind {
            EntryKind::Compaction {
                summary,
                replaces_up_to,
                first_kept_entry_id,
                ..
            } => {
                assert_eq!(summary, "refined summary");
                assert_eq!(replaces_up_to, &e2.id);
                assert_eq!(first_kept_entry_id.as_deref(), Some(e3.id.as_str()));
            }
            other => panic!("expected Compaction entry, got {other:?}"),
        }

        // 3. Unmatched structured message outside the kept suffix fails closed without persisting.
        struct FabricatedStructuredCompaction;
        #[async_trait]
        impl AbiCompactionHandler for FabricatedStructuredCompaction {
            async fn compact(
                &self,
                request: AbiCompactionRequest,
                _scope: &AbiExecutionScope,
                _cancel: &CancellationToken,
            ) -> Result<AbiCompactionResult, LoomError> {
                Ok(AbiCompactionResult {
                    messages: Some(vec![
                        Message::user("summary"),
                        Message::new(
                            Role::Assistant,
                            vec![ContentBlock::tool_call(
                                "fabricated",
                                "bash",
                                json!({"cmd": "ls"}),
                            )],
                        ),
                        request.messages.last().unwrap().clone(),
                    ]),
                })
            }
        }
        let s3 = store.create().unwrap();
        store
            .append(
                &s3.id,
                EntryKind::Message {
                    message: Message::user("u1"),
                },
            )
            .unwrap();
        store
            .append(
                &s3.id,
                EntryKind::Message {
                    message: Message::user("u2"),
                },
            )
            .unwrap();
        let leaf_before = store.load(&s3.id).unwrap().leaf;
        let s3_id = s3.id.clone();
        let bad_adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(FabricatedStructuredCompaction),
            store.clone(),
            Arc::new(move || AbiExecutionScope::root(s3_id.clone())),
        );
        let err = bad_adapter
            .compact(CompactionRequest::new(
                CompactionTrigger::Manual,
                &CancellationToken::new(),
            ))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("structured"),
            "unexpected error: {}",
            err.message
        );
        assert_eq!(store.load(&s3.id).unwrap().leaf, leaf_before);

        // 4. Returning the exact backed transcript unchanged is a clean no-op.
        struct NoOpCompaction;
        #[async_trait]
        impl AbiCompactionHandler for NoOpCompaction {
            async fn compact(
                &self,
                request: AbiCompactionRequest,
                _scope: &AbiExecutionScope,
                _cancel: &CancellationToken,
            ) -> Result<AbiCompactionResult, LoomError> {
                Ok(AbiCompactionResult {
                    messages: Some(request.messages),
                })
            }
        }
        let s3_id_noop = s3.id.clone();
        let noop_adapter = AbiCompactionHandlerAdapter::new(
            Arc::new(NoOpCompaction),
            store.clone(),
            Arc::new(move || AbiExecutionScope::root(s3_id_noop.clone())),
        );
        assert_eq!(
            noop_adapter
                .compact(CompactionRequest::new(
                    CompactionTrigger::Manual,
                    &CancellationToken::new()
                ))
                .await
                .unwrap(),
            None
        );
        assert_eq!(store.load(&s3.id).unwrap().leaf, leaf_before);
    }
}
