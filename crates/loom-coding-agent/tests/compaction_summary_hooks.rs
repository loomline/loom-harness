use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_coding_agent::compaction::CodingCompactionHandler;
use loom_coding_agent::config::{
    CompactionSettings, Config, ModelOverride, ResolvedModel, build_catalog, resolve_model_with_env,
};
use loom_coding_agent::host::{CodingHostAssembly, CodingHostOptions};
use loom_coding_agent::session::SessionOptions;
use loom_compaction::{CompactionHandler, CompactionRequest};
use loom_core::{
    AgentEndReason, CancellationToken, CompactionTrigger, ContentBlock, ErrorKind, Hook,
    HookRegistry, LoomError, Message, Middleware, MiddlewareContext, MiddlewareRegistry,
    ModelEvent, Next,
};
use loom_session::{CompactionConfig, EntryKind, SessionStore, Summarizer};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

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

fn seed_turns(store: &dyn SessionStore, session_id: &str) {
    for msg in [
        Message::user("first user turn"),
        Message::assistant_text("first assistant reply"),
        Message::user("second user turn"),
        Message::assistant_text("second assistant reply"),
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

fn test_host_config(context_window: usize) -> (Config, ResolvedModel) {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        compaction: Some(CompactionSettings {
            reserve_ratio: Some(0.0),
            keep_turns: Some(1),
            keep_recent_tokens: None,
        }),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(context_window),
            max_output_tokens: Some(context_window.min(128)),
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    (config, resolved)
}

#[tokio::test]
async fn coding_compaction_handler_wraps_claimed_summary_inside_middleware_onion() {
    let store = Arc::new(MemorySessionStore::new());
    let created = store.create().unwrap();
    seed_turns(store.as_ref(), &created.id);

    let trace = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let outer_calls = Arc::new(AtomicUsize::new(0));
    let inner_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls = Arc::new(AtomicUsize::new(0));

    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingCompactSummaryHook {
        trace: Arc::clone(&trace),
        calls: Arc::clone(&hook_calls),
        claim: Some("coding-claimed".to_string()),
    }));

    let mut middlewares = MiddlewareRegistry::new();
    middlewares.add(Arc::new(RecordingCompactionMiddleware {
        label: "outer".to_string(),
        trace: Arc::clone(&trace),
        calls: Arc::clone(&outer_calls),
    }));
    middlewares.add(Arc::new(RecordingCompactionMiddleware {
        label: "inner".to_string(),
        trace: Arc::clone(&trace),
        calls: Arc::clone(&inner_calls),
    }));

    let mut cfg = CompactionConfig::new(1000);
    cfg.keep_turns = 1;
    let handler = CodingCompactionHandler::new(
        store.clone(),
        created.id.clone(),
        cfg.clone(),
        Arc::new(RecordingSummarizer {
            trace: Arc::clone(&trace),
            calls: Arc::clone(&llm_calls),
            text: "llm-fallback".to_string(),
        }),
    )
    .with_middlewares(middlewares)
    .with_hooks(hooks);

    let replaced = handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Manual,
            &CancellationToken::new(),
        ))
        .await
        .unwrap()
        .expect("compaction should produce replacement");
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
    assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        latest_compaction_summary(store.as_ref(), &created.id),
        "[outer:[inner:coding-claimed]]"
    );
    assert_eq!(
        replaced,
        store.load(&created.id).unwrap().project().unwrap()
    );

    // When compact.summary returns None, fallback LLM summarizer still runs inside the onion.
    let fb_session = store.create().unwrap();
    seed_turns(store.as_ref(), &fb_session.id);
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
    }));
    fb_mws.add(Arc::new(RecordingCompactionMiddleware {
        label: "inner".to_string(),
        trace: Arc::clone(&fb_trace),
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    let fb_handler = CodingCompactionHandler::new(
        store.clone(),
        fb_session.id.clone(),
        cfg,
        Arc::new(RecordingSummarizer {
            trace: Arc::clone(&fb_trace),
            calls: Arc::clone(&fb_llm_calls),
            text: "llm-fallback".to_string(),
        }),
    )
    .with_middlewares(fb_mws)
    .with_hooks(fb_hooks);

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
        latest_compaction_summary(store.as_ref(), &fb_session.id),
        "[outer:[inner:llm-fallback]]"
    );
}

#[tokio::test]
async fn coding_host_session_runs_compact_summary_inside_middleware_onion_across_all_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let expected_onion = vec![
        "outer:enter".to_string(),
        "inner:enter".to_string(),
        "hook:compact_summary".to_string(),
        "inner:exit".to_string(),
        "outer:exit".to_string(),
    ];

    // 1. Manual compaction through CodingHostSession.
    {
        let store = Arc::new(MemorySessionStore::new());
        let trace = Arc::new(Mutex::new(Vec::new()));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let outer_calls = Arc::new(AtomicUsize::new(0));
        let inner_calls = Arc::new(AtomicUsize::new(0));
        let llm_calls = Arc::new(AtomicUsize::new(0));

        let (config, resolved) = test_host_config(4096);
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let options = CodingHostOptions::from_session(
            SessionOptions::new()
                .without_extensions()
                .with_session_store(store.clone())
                .with_blob_store(Arc::new(MemoryBlobStore::new()))
                .with_summarizer(Arc::new(RecordingSummarizer {
                    trace: Arc::clone(&trace),
                    calls: Arc::clone(&llm_calls),
                    text: "unused-manual-llm".to_string(),
                })),
        );
        let mut prepared =
            CodingHostAssembly::new(dir.path(), config, resolved, Some(provider), options)
                .prepare()
                .unwrap();
        prepared
            .hooks
            .hooks
            .add(Arc::new(RecordingCompactSummaryHook {
                trace: Arc::clone(&trace),
                calls: Arc::clone(&hook_calls),
                claim: Some("manual-claimed".to_string()),
            }));
        prepared
            .hooks
            .extra_middlewares
            .push(Arc::new(RecordingCompactionMiddleware {
                label: "outer".to_string(),
                trace: Arc::clone(&trace),
                calls: Arc::clone(&outer_calls),
            }));
        prepared
            .hooks
            .extra_middlewares
            .push(Arc::new(RecordingCompactionMiddleware {
                label: "inner".to_string(),
                trace: Arc::clone(&trace),
                calls: Arc::clone(&inner_calls),
            }));
        let mut session = prepared.start().unwrap();
        let session_id = session.session_id().to_string();
        seed_turns(session.store().as_ref(), &session_id);

        let entry = session
            .compact(true)
            .await
            .unwrap()
            .expect("manual compaction should persist entry");
        let summary = match &entry.kind {
            EntryKind::Compaction { summary, .. } => summary.as_str(),
            other => panic!("expected EntryKind::Compaction, got {other:?}"),
        };
        assert_eq!(summary, "[outer:[inner:manual-claimed]]");
        assert_eq!(*trace.lock().unwrap(), expected_onion);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(outer_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner_calls.load(Ordering::SeqCst), 1);
        assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
        session.shutdown();
    }

    // 2. Threshold compaction during CodingHostSession::run_turn.
    {
        let store = Arc::new(MemorySessionStore::new());
        let trace = Arc::new(Mutex::new(Vec::new()));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let outer_calls = Arc::new(AtomicUsize::new(0));
        let inner_calls = Arc::new(AtomicUsize::new(0));
        let llm_calls = Arc::new(AtomicUsize::new(0));

        let (config, resolved) = test_host_config(1);
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("after threshold compact"),
        )]]));
        let options = CodingHostOptions::from_session(
            SessionOptions::new()
                .without_extensions()
                .with_session_store(store.clone())
                .with_blob_store(Arc::new(MemoryBlobStore::new()))
                .with_summarizer(Arc::new(RecordingSummarizer {
                    trace: Arc::clone(&trace),
                    calls: Arc::clone(&llm_calls),
                    text: "unused-threshold-llm".to_string(),
                })),
        );
        let mut prepared = CodingHostAssembly::new(
            dir.path(),
            config,
            resolved,
            Some(provider.clone()),
            options,
        )
        .prepare()
        .unwrap();
        prepared.hooks = prepared.hooks.without_hard_input_limit();
        prepared
            .hooks
            .hooks
            .add(Arc::new(RecordingCompactSummaryHook {
                trace: Arc::clone(&trace),
                calls: Arc::clone(&hook_calls),
                claim: Some("threshold-claimed".to_string()),
            }));
        prepared
            .hooks
            .extra_middlewares
            .push(Arc::new(RecordingCompactionMiddleware {
                label: "outer".to_string(),
                trace: Arc::clone(&trace),
                calls: Arc::clone(&outer_calls),
            }));
        prepared
            .hooks
            .extra_middlewares
            .push(Arc::new(RecordingCompactionMiddleware {
                label: "inner".to_string(),
                trace: Arc::clone(&trace),
                calls: Arc::clone(&inner_calls),
            }));
        let mut session = prepared.start().unwrap();
        let session_id = session.session_id().to_string();
        seed_turns(session.store().as_ref(), &session_id);

        let reason = session
            .run_turn("trigger threshold", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert_eq!(*trace.lock().unwrap(), expected_onion);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(outer_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner_calls.load(Ordering::SeqCst), 1);
        assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            latest_compaction_summary(store.as_ref(), &session_id),
            "[outer:[inner:threshold-claimed]]"
        );
        let sent = &provider.requests()[0].messages;
        assert!(sent.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::Text { text } if text.contains("[outer:[inner:threshold-claimed]]")
        ))));
        session.shutdown();
    }

    // 3. Overflow compaction during CodingHostSession::run_turn.
    {
        let store = Arc::new(MemorySessionStore::new());
        let trace = Arc::new(Mutex::new(Vec::new()));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let outer_calls = Arc::new(AtomicUsize::new(0));
        let inner_calls = Arc::new(AtomicUsize::new(0));
        let llm_calls = Arc::new(AtomicUsize::new(0));

        let (config, resolved) = test_host_config(100_000);
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Error(LoomError::new(
                ErrorKind::ContextOverflow,
                "context length exceeded",
            ))],
            vec![ModelEvent::Message(Message::assistant_text(
                "recovered after overflow",
            ))],
        ]));
        let options = CodingHostOptions::from_session(
            SessionOptions::new()
                .without_extensions()
                .with_session_store(store.clone())
                .with_blob_store(Arc::new(MemoryBlobStore::new()))
                .with_summarizer(Arc::new(RecordingSummarizer {
                    trace: Arc::clone(&trace),
                    calls: Arc::clone(&llm_calls),
                    text: "unused-overflow-llm".to_string(),
                })),
        );
        let mut prepared = CodingHostAssembly::new(
            dir.path(),
            config,
            resolved,
            Some(provider.clone()),
            options,
        )
        .prepare()
        .unwrap();
        prepared
            .hooks
            .hooks
            .add(Arc::new(RecordingCompactSummaryHook {
                trace: Arc::clone(&trace),
                calls: Arc::clone(&hook_calls),
                claim: Some("overflow-claimed".to_string()),
            }));
        prepared
            .hooks
            .extra_middlewares
            .push(Arc::new(RecordingCompactionMiddleware {
                label: "outer".to_string(),
                trace: Arc::clone(&trace),
                calls: Arc::clone(&outer_calls),
            }));
        prepared
            .hooks
            .extra_middlewares
            .push(Arc::new(RecordingCompactionMiddleware {
                label: "inner".to_string(),
                trace: Arc::clone(&trace),
                calls: Arc::clone(&inner_calls),
            }));
        let mut session = prepared.start().unwrap();
        let session_id = session.session_id().to_string();
        seed_turns(session.store().as_ref(), &session_id);

        let reason = session
            .run_turn("trigger overflow", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert_eq!(*trace.lock().unwrap(), expected_onion);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(outer_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner_calls.load(Ordering::SeqCst), 1);
        assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            latest_compaction_summary(store.as_ref(), &session_id),
            "[outer:[inner:overflow-claimed]]"
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|m| m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::Text { text } if text.contains("[outer:[inner:overflow-claimed]]")
                )))
        );
        session.shutdown();
    }
}
