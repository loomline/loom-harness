//! Regression tests for unified context pressure, epoch-scoped anchor resets,
//! Step-5 hard input-limit fail-closed enforcement, `ContextReport` telemetry,
//! and fail-closed `RuntimeConfig` budget validation.

mod session_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_compaction::CHARS_PER_TOKEN_ESTIMATE;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, CompactionOutcome, CompactionTrigger,
    ContentBlock, ContextItem, ContextTrust, ErrorKind, Hook, LoomError, Message,
    MessageProvenance, ModelEvent, ObservabilityRecord, PromptSection, RequestContext, Role,
    StopReason, Usage,
};
use loom_runtime::{
    CompactionSettings, ContextReport, ContextReportObserver, EpochSwitchReason,
    InMemoryObservabilitySink, PromptParts, RuntimeHooks,
};
use loom_session::{MicroCompactionConfig, Summarizer};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, TestTool, bypass_config};

struct RecordingObserver {
    reports: Mutex<Vec<ContextReport>>,
}

impl RecordingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reports: Mutex::new(Vec::new()),
        })
    }

    fn reports(&self) -> Vec<ContextReport> {
        self.reports.lock().unwrap().clone()
    }
}

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.reports.lock().unwrap().push(report.clone());
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_text_with_usage(text: &str, usage: Usage) -> Vec<ModelEvent> {
    let mut msg = Message::assistant_text(text);
    msg.usage = Some(usage);
    vec![ModelEvent::Message(msg)]
}

fn assistant_call_with_usage(id: &str, name: &str, args: Value, usage: Usage) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, args)],
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(usage),
        provider: None,
        model: None,
        provenance: None,
    })]
}

struct MultiSourceS3Hook;

#[async_trait]
impl Hook for MultiSourceS3Hook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text("Active objective: verify telemetry")],
                MessageProvenance {
                    source: "ext:goal".to_string(),
                    trust: ContextTrust::Trusted,
                    kind: "goal_objective".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_GOAL),
            ContextItem::new(
                vec![ContentBlock::text("Retrieved doc snippet")],
                MessageProvenance {
                    source: "ext:rag".to_string(),
                    trust: ContextTrust::Untrusted,
                    kind: "retrieval".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_RETRIEVAL),
        ])
    }
}

#[tokio::test]
async fn context_report_populates_totals_limits_s3_sources_lcp_ratio_and_provider_cache_telemetry()
{
    let env = TestEnv::new();
    let observer = RecordingObserver::new();
    let obs_sink = Arc::new(InMemoryObservabilitySink::new());

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text_with_usage(
            "turn 1 reply",
            Usage {
                input_tokens: 500,
                output_tokens: 20,
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            },
        ),
        assistant_text_with_usage(
            "turn 2 reply",
            Usage {
                input_tokens: 100,
                output_tokens: 25,
                cache_read_input_tokens: Some(800),
                cache_creation_input_tokens: Some(100),
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            },
        ),
    ]));

    let mut config = bypass_config("telemetry-10k");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(10_000);
    model_cfg.max_output_tokens = Some(1_000);
    let resolved = env.resolved(&config, "telemetry-10k");
    let options = env
        .options()
        .with_observability_sink(obs_sink.clone())
        .with_context_report_observer(observer.clone());
    let hooks = RuntimeHooks::new().with_hook(Arc::new(MultiSourceS3Hook));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("first prompt", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(
        session
            .run_turn("second prompt", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let reports = observer.reports();
    assert_eq!(reports.len(), 2);

    let r1 = &reports[0];
    assert_eq!(
        r1.total_estimated_tokens,
        r1.s0_estimated_tokens
            + r1.s1_estimated_tokens
            + r1.s2_estimated_tokens
            + r1.s3_estimated_tokens
    );
    assert_eq!(r1.input_limit, Some(8_488));
    assert_eq!(r1.soft_limit, Some(7_214));
    assert_eq!(
        r1.s3_sources,
        vec!["ext:goal".to_string(), "ext:rag".to_string()]
    );
    assert!(r1.cold_start_or_ttl);
    assert_eq!(r1.prefix_lcp_ratio, None);
    assert_eq!(r1.input_tokens, Some(500));
    assert_eq!(r1.cache_read_tokens, None);
    assert_eq!(r1.cache_write_tokens, None);
    assert_eq!(r1.cache_hit_ratio, None);

    let r2 = &reports[1];
    assert_eq!(
        r2.total_estimated_tokens,
        r2.s0_estimated_tokens
            + r2.s1_estimated_tokens
            + r2.s2_estimated_tokens
            + r2.s3_estimated_tokens
    );
    assert!(!r2.cold_start_or_ttl);
    let lcp_ratio = r2
        .prefix_lcp_ratio
        .expect("warm request has prefix_lcp_ratio");
    assert!(lcp_ratio > 0.0 && lcp_ratio <= 1.0, "lcp_ratio={lcp_ratio}");
    assert_eq!(r2.input_tokens, Some(100));
    assert_eq!(r2.cache_read_tokens, Some(800));
    assert_eq!(r2.cache_write_tokens, Some(100));
    let hit_ratio = r2.cache_hit_ratio.expect("real provider cache_hit_ratio");
    assert!((hit_ratio - 0.8).abs() < 1e-9, "hit_ratio={hit_ratio}");

    let summaries: Vec<_> = obs_sink
        .records()
        .into_iter()
        .filter(|r| matches!(r, ObservabilityRecord::ContextSummary { .. }))
        .collect();
    assert_eq!(summaries.len(), 2);
    match &summaries[0] {
        ObservabilityRecord::ContextSummary {
            total_tokens,
            prefix_lcp_ratio,
            cache_hit_ratio,
            ..
        } => {
            assert_eq!(*total_tokens, r1.total_estimated_tokens);
            assert_eq!(*prefix_lcp_ratio, None);
            assert_eq!(*cache_hit_ratio, None);
        }
        other => panic!("unexpected record {other:?}"),
    }
    match &summaries[1] {
        ObservabilityRecord::ContextSummary {
            total_tokens,
            prefix_lcp_ratio,
            cache_hit_ratio,
            ..
        } => {
            assert_eq!(*total_tokens, r2.total_estimated_tokens);
            assert_eq!(*prefix_lcp_ratio, r2.prefix_lcp_ratio);
            assert_eq!(*cache_hit_ratio, r2.cache_hit_ratio);
        }
        other => panic!("unexpected record {other:?}"),
    }
}

struct StubSummarizer {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok("durable summary".to_string())
    }
}

#[tokio::test]
async fn unified_pressure_includes_s0_tools_s1_s2_s3_and_resets_anchor_on_microcompact() {
    let env = TestEnv::new();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let clock_now = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock_now);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call_with_usage(
            "c1",
            "big_reader",
            json!({}),
            Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text_with_usage(
            "turn 1 done",
            Usage {
                input_tokens: 1_700,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text_with_usage(
            "turn 2 done after microcompact",
            Usage {
                input_tokens: 250,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
    ]));

    let mut config = bypass_config("small-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(2_600);
    model_cfg.max_output_tokens = Some(500);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "small-win");
    let options = env.options().with_summarizer(Arc::new(StubSummarizer {
        calls: Arc::clone(&summarizer_calls),
    }));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_tool(Arc::new(
            TestTool::new("big_reader")
                .read_only()
                .result("R".repeat(4_000)),
        ))
        .with_microcompact_config(MicroCompactionConfig {
            keep_batches: 0,
            max_tool_result_chars: 200,
            min_savings_tokens: 100,
            ..MicroCompactionConfig::default()
        })
        .with_idle_cache_ttl(Some(Duration::from_secs(60)))
        .with_projector_clock(Arc::new(move || *clock_reader.lock().unwrap()));

    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 0);

    *clock_now.lock().unwrap() += Duration::from_secs(120);
    let mut turn2_events = Vec::new();
    assert_eq!(
        session
            .run_turn(
                "U".repeat(100 * CHARS_PER_TOKEN_ESTIMATE),
                CancellationToken::new(),
                &mut |ev| turn2_events.push(ev.clone()),
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let report2 = session.last_context_report().unwrap();
    assert_eq!(report2.context_epoch, 2);
    assert_eq!(
        report2.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(report2.microcompacted_count, 1);
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 0);
    assert!(!turn2_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::CompactionEnd {
            outcome: CompactionOutcome::Compacted,
            ..
        }
    )));
}

#[tokio::test]
async fn unified_pressure_triggers_compaction_when_provider_anchor_plus_delta_exceeds_input_limit()
{
    let env = TestEnv::new();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text_with_usage(
            "turn 1 reply",
            Usage {
                input_tokens: 1_500,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text_with_usage(
            "turn 2 reply after compaction",
            Usage {
                input_tokens: 200,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
    ]));

    let mut config = bypass_config("small-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(2_600);
    model_cfg.max_output_tokens = Some(500);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "small-win");
    let options = env.options().with_summarizer(Arc::new(StubSummarizer {
        calls: Arc::clone(&summarizer_calls),
    }));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new().with_session_compaction(true),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("tiny turn 1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 0);

    let mut events = Vec::new();
    assert_eq!(
        session
            .run_turn(
                "D".repeat(150 * CHARS_PER_TOKEN_ESTIMATE),
                CancellationToken::new(),
                &mut |ev| events.push(ev.clone()),
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold { estimated_tokens },
            outcome: CompactionOutcome::Compacted,
            ..
        } if *estimated_tokens >= 1_600
    )));
}

#[tokio::test]
async fn hard_input_limit_fails_closed_at_send_boundary_without_calling_provider() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("unreachable")]));

    let mut config = bypass_config("tiny-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(1_000);
    model_cfg.max_output_tokens = Some(200);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "tiny-win");
    let options = env.options().with_summarizer(Arc::new(StubSummarizer {
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    let oversized_s0 = "S".repeat(1_200 * CHARS_PER_TOKEN_ESTIMATE);
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            oversized_s0,
        )));

    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    let mut errors = Vec::new();
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            if let AgentEvent::Error { error } = ev {
                errors.push(error.clone());
            }
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider.requests().is_empty());
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::InvalidRequest);
    assert!(errors[0].message.contains("input_limit"));
    assert_eq!(
        errors[0]
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("context_budget_exceeded")
    );

    session.set_hard_input_limit(false);
    let reason2 = session
        .run_turn("hello again", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason2, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn transient_rate_limit_retry_emits_single_context_report_with_usage() {
    let env = TestEnv::new();
    let observer = RecordingObserver::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::RateLimit,
            "temporary rate limit",
        ))],
        assistant_text_with_usage(
            "recovered reply",
            Usage {
                input_tokens: 320,
                output_tokens: 15,
                cache_read_input_tokens: Some(160),
                cache_creation_input_tokens: Some(0),
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            },
        ),
    ]));
    let mut config = bypass_config("gpt-4o-mini");
    config.retry.max_retries = Some(2);
    config.retry.initial_backoff_ms = Some(1);
    config.retry.max_backoff_ms = Some(5);
    config.retry.jitter = Some(false);
    let mut session = env.start_with_options(
        config,
        "gpt-4o-mini",
        Some(provider.clone()),
        env.options().with_context_report_observer(observer.clone()),
        RuntimeHooks::new(),
    );

    assert_eq!(
        session
            .run_turn("retry me", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(provider.requests().len(), 2);
    let reports = observer.reports();
    assert_eq!(
        reports.len(),
        1,
        "transient retry must emit exactly 1 ContextReport, got {reports:?}"
    );
    assert_eq!(reports[0].input_tokens, Some(320));
    assert_eq!(reports[0].cache_read_tokens, Some(160));
    assert!(reports[0].cold_start_or_ttl);
    assert_eq!(reports[0].prefix_lcp_ratio, None);
}

#[tokio::test]
async fn turn_one_context_overflow_does_not_commit_rejected_baseline() {
    let env = TestEnv::new();
    let observer = RecordingObserver::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("too large"))],
        assistant_text_with_usage(
            "compacted reply",
            Usage {
                input_tokens: 210,
                output_tokens: 12,
                ..Usage::default()
            },
        ),
    ]));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_summarizer(Arc::new(StubSummarizer {
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .with_context_report_observer(observer.clone());
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        RuntimeHooks::new().with_session_compaction(true),
    )
    .unwrap();
    let store = session.store();
    for (u, a) in [("u1", "a1"), ("u2", "a2")] {
        store
            .append(
                session.session_id(),
                loom_session::EntryKind::Message {
                    message: Message::user(u),
                },
            )
            .unwrap();
        store
            .append(
                session.session_id(),
                loom_session::EntryKind::Message {
                    message: Message::assistant_text(a),
                },
            )
            .unwrap();
    }

    assert_eq!(
        session
            .run_turn("u3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(provider.requests().len(), 2);
    let reports = observer.reports();
    assert_eq!(
        reports.len(),
        1,
        "rejected Turn 1 overflow must not emit an intermediate report: {reports:?}"
    );
    assert!(
        reports[0].cold_start_or_ttl,
        "reprojection_attempt=1 after Turn 1 overflow must still be cold_start_or_ttl"
    );
    assert_eq!(
        reports[0].prefix_lcp_ratio, None,
        "must not compare LCP against rejected overflow payload"
    );
    assert_eq!(
        reports[0].epoch_switch_reason,
        Some(EpochSwitchReason::DurableCompaction)
    );
    assert_eq!(reports[0].input_tokens, Some(210));
}

#[tokio::test]
async fn manual_compact_honors_cleared_anchor_max_tokens_and_resets_anchor_on_commit() {
    let env = TestEnv::new();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let clock = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call_with_usage(
            "c1",
            "big_reader",
            json!({}),
            Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text_with_usage(
            "turn 1 done",
            Usage {
                input_tokens: 1_700,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text("turn 2 no usage after microcompact"),
    ]));
    let mut config = bypass_config("manual-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(2_000);
    model_cfg.max_output_tokens = Some(400);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "manual-win");
    let options = env.options().with_summarizer(Arc::new(StubSummarizer {
        calls: Arc::clone(&summarizer_calls),
    }));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_tool(Arc::new(
            TestTool::new("big_reader")
                .read_only()
                .result("R".repeat(800)),
        ))
        .with_microcompact_config(MicroCompactionConfig {
            keep_batches: 0,
            max_tool_result_chars: 100,
            min_savings_tokens: 50,
            ..MicroCompactionConfig::default()
        })
        .with_idle_cache_ttl(Some(Duration::from_secs(60)))
        .with_projector_clock(Arc::new(move || *clock_reader.lock().unwrap()));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();

    // Turn 1 persists high usage (1_550) in JSONL.
    session
        .run_turn("t1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    // Turn 2 microcompacts (clearing anchor) and returns without usage so
    // anchor stays Cleared while JSONL still has stale 1_550 usage.
    *clock.lock().unwrap() += Duration::from_secs(120);
    session
        .run_turn("t2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Cleared
    );

    // Threshold compact(false) must honor Cleared anchor and NOT falsely
    // trigger from stale pre-microcompact JSONL usage (1_550).
    let entry = session.compact(false).await.unwrap();
    assert!(
        entry.is_none(),
        "compact(false) must not falsely compact from stale JSONL usage when anchor is Cleared"
    );
    assert_eq!(summarizer_calls.load(Ordering::SeqCst), 0);

    // Now test max_tokens enforcement + post-commit anchor reset on a session
    // whose config.params.max_tokens shrinks input_limit below local tokens.
    let env2 = TestEnv::new();
    let calls2 = Arc::new(AtomicUsize::new(0));
    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text_with_usage(
        "ok",
        Usage {
            input_tokens: 450,
            output_tokens: 10,
            ..Usage::default()
        },
    )]));
    let mut cfg2 = bypass_config("max-tok-win");
    cfg2.provider = Some("openai".to_string());
    let m2 = &mut cfg2.providers.get_mut("openai").unwrap().models[0];
    m2.context_window = Some(2_000);
    m2.max_output_tokens = Some(200);
    cfg2.params.max_tokens = Some(1_100); // reserve = 1100 + 500 = 1600 -> input_limit = 400
    cfg2.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.1),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let res2 = env2.resolved(&cfg2, "max-tok-win");
    let opts2 = env2.options().with_summarizer(Arc::new(StubSummarizer {
        calls: Arc::clone(&calls2),
    }));
    // Disable proactive CompactionMiddleware during `run_turn` so Turn 1
    // anchors 450 tokens without already compacting before `compact(false)`.
    let mut s2 = loom_runtime::RuntimeSession::new(
        env2.paths(),
        cfg2,
        res2,
        Some(provider2),
        opts2,
        RuntimeHooks::new().with_session_compaction(false),
    )
    .unwrap();
    s2.store()
        .append(
            s2.session_id(),
            loom_session::EntryKind::Message {
                message: Message::user("old turn"),
            },
        )
        .unwrap();
    s2.store()
        .append(
            s2.session_id(),
            loom_session::EntryKind::Message {
                message: Message::assistant_text("old reply"),
            },
        )
        .unwrap();
    assert_eq!(
        s2.run_turn("t1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert!(matches!(
        s2.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Anchored(ref a) if a.prompt_tokens == 450
    ));
    // With max_tokens=1100, input_limit=400 <= 450, so compact(false) triggers!
    let compacted = s2.compact(false).await.unwrap();
    assert!(
        compacted.is_some(),
        "compact(false) must honor config.params.max_tokens"
    );
    assert_eq!(
        s2.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Cleared,
        "manual compaction commit must reset anchor to Cleared immediately"
    );
}

struct FailFirstAttemptRateLimitMiddleware;

#[async_trait]
impl loom_core::Middleware for FailFirstAttemptRateLimitMiddleware {
    fn name(&self) -> &str {
        "fail_first_attempt_rate_limit"
    }

    async fn model_call(
        &self,
        _ctx: &loom_core::MiddlewareContext<'_>,
        request: loom_core::ModelRequest,
        next: loom_core::Next<loom_core::ModelRequest, loom_core::ModelStream>,
    ) -> loom_core::ModelStream {
        if request.retry_attempt == 0 {
            return Box::pin(futures::stream::once(async {
                ModelEvent::Error(LoomError::new(
                    ErrorKind::RateLimit,
                    "extension middleware rate limit before commit",
                ))
            }));
        }
        next.call(request).await.unwrap()
    }
}

#[tokio::test]
async fn retryable_error_before_projection_commit_preserves_hard_limit_ledger_and_telemetry() {
    // Part A: Oversized request must still be rejected fail-closed by
    // `hard_input_limit` on `retry_attempt == 1` without calling provider.
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("unreachable")]));
    let mut config = bypass_config("pre-commit-limit");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(1_000);
    model_cfg.max_output_tokens = Some(200);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    config.retry.max_retries = Some(2);
    config.retry.initial_backoff_ms = Some(1);
    config.retry.max_backoff_ms = Some(5);
    config.retry.jitter = Some(false);
    let resolved = env.resolved(&config, "pre-commit-limit");
    let oversized_s0 = "S".repeat(1_200 * CHARS_PER_TOKEN_ESTIMATE);
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            oversized_s0,
        )))
        .with_middleware(loom_runtime::MiddlewareLayer::new(
            loom_runtime::MiddlewareSlot::Extension,
            "fail_first_attempt_rate_limit",
            Arc::new(FailFirstAttemptRateLimitMiddleware),
        ));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options(),
        hooks,
    )
    .unwrap();

    let mut errors = Vec::new();
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            if let AgentEvent::Error { error } = ev {
                errors.push(error.clone());
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(
        provider.requests().is_empty(),
        "hard_input_limit must still reject oversized request on retry_attempt=1"
    );
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::InvalidRequest);
    assert_eq!(
        errors[0]
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("context_budget_exceeded")
    );

    // Part B: In-budget request after retryable error before commit MUST
    // commit `ProjectionLedger` and emit exactly 1 `ContextReport` with Usage.
    let env2 = TestEnv::new();
    let observer = RecordingObserver::new();
    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text_with_usage(
        "ok after outer retry",
        Usage {
            input_tokens: 410,
            output_tokens: 18,
            cache_read_input_tokens: Some(205),
            cache_creation_input_tokens: Some(0),
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
        },
    )]));
    let mut cfg2 = bypass_config("gpt-4o-mini");
    cfg2.retry.max_retries = Some(2);
    cfg2.retry.initial_backoff_ms = Some(1);
    cfg2.retry.max_backoff_ms = Some(5);
    cfg2.retry.jitter = Some(false);
    let hooks2 = RuntimeHooks::new().with_middleware(loom_runtime::MiddlewareLayer::new(
        loom_runtime::MiddlewareSlot::Extension,
        "fail_first_attempt_rate_limit",
        Arc::new(FailFirstAttemptRateLimitMiddleware),
    ));
    let mut session2 = env2.start_with_options(
        cfg2,
        "gpt-4o-mini",
        Some(provider2.clone()),
        env2.options()
            .with_context_report_observer(observer.clone()),
        hooks2,
    );

    assert_eq!(
        session2
            .run_turn("hello", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(provider2.requests().len(), 1);
    assert_eq!(session2.context_epoch(), 1);
    let reports = observer.reports();
    assert_eq!(
        reports.len(),
        1,
        "in-budget retry after pre-commit RateLimit must emit exactly 1 report: {reports:?}"
    );
    assert_eq!(reports[0].input_tokens, Some(410));
    assert_eq!(reports[0].cache_read_tokens, Some(205));
    assert!(matches!(
        session2.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Anchored(ref a) if a.prompt_tokens == 615
    ));
}

#[tokio::test]
async fn mid_stream_text_delta_then_error_commits_once_and_emits_single_report() {
    let env = TestEnv::new();
    let observer = RecordingObserver::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "partial output".to_string(),
        },
        ModelEvent::Error(LoomError::provider("connection dropped mid-stream")),
    ]]));
    let mut session = env.start_with_options(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        env.options().with_context_report_observer(observer.clone()),
        RuntimeHooks::new(),
    );

    let reason = session
        .run_turn("stream then fail", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(session.context_epoch(), 1);
    let reports = observer.reports();
    assert_eq!(
        reports.len(),
        1,
        "mid-stream error after TextDelta must commit once and emit exactly 1 report: {reports:?}"
    );
    assert_eq!(reports[0].context_epoch, 1);
    assert_eq!(reports[0].input_tokens, None);
}
