mod session_support;

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    StopReason,
};
use loom_runtime::RuntimeHooks;
use loom_runtime::context::{ContextReport, ContextReportObserver};
use loom_runtime::session::CompactionThrashState;
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, bypass_config};

#[derive(Default)]
struct CapturingObserver {
    reports: Mutex<Vec<ContextReport>>,
}

impl CapturingObserver {
    fn reports(&self) -> Vec<ContextReport> {
        self.reports.lock().unwrap().clone()
    }
}

impl ContextReportObserver for CapturingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.reports.lock().unwrap().push(report.clone());
    }
}

#[test]
fn compaction_thrash_detects_low_gain_and_limit_rehit_and_resets_cleanly() {
    let mut state = CompactionThrashState::new(2);

    // First low-gain compaction (1000 -> 990, < 5% reduction) does not trip yet.
    assert!(state.record_compaction_result(1000, 990, Some(900)).is_ok());
    // Second consecutive low-gain compaction trips CompactionThrashing.
    let err = state
        .record_compaction_result(990, 980, Some(900))
        .expect_err("second low-gain compaction must trip thrash");
    assert_eq!(err.kind, ErrorKind::CompactionThrashing);
    assert!(!err.retryable);
    assert_eq!(state.stats().1, 1);

    // Meaningful progress resets streaks.
    state.reset_streaks();
    assert!(state.record_compaction_result(1000, 600, Some(900)).is_ok());
    // Cross-turn re-hit streak: first re-hit stays below threshold.
    assert!(state.record_request_pressure(920, Some(900)).is_ok());
    // Subsequent compaction that still lands >= limit hits threshold immediately.
    let err = state
        .record_compaction_result(1000, 910, Some(900))
        .expect_err("consecutive limit re-hits must trip thrash");
    assert_eq!(err.kind, ErrorKind::CompactionThrashing);

    // Full reset clears counters as well.
    state.reset_all();
    assert_eq!(state.stats(), (0, 0));
}

#[tokio::test]
async fn context_report_emits_terminal_failure_report_on_pre_content_error_and_counts_metadata() {
    let env = TestEnv::new();
    let observer = Arc::new(CapturingObserver::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: succeeds and establishes prefix baseline (epoch 1).
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("ok"),
        ]))],
        // Turn 2: fails pre-content with a non-retryable ContentFiltered error.
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::ContentFiltered, "blocked by filter").with_retryable(false),
        )],
    ]));
    let mut session = env.start_with_options(
        bypass_config("claude-sonnet-4-5"),
        "claude-sonnet-4-5",
        Some(provider),
        env.options().with_context_report_observer(observer.clone()),
        RuntimeHooks::default(),
    );

    let first = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(first, AgentEndReason::Completed);
    assert_eq!(observer.reports().len(), 1);
    let baseline = observer.reports()[0].clone();
    assert_eq!(baseline.last_error_kind, None);
    assert_eq!(baseline.retry_count, 0);

    let second = session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(second, AgentEndReason::Error);

    let reports = observer.reports();
    assert_eq!(
        reports.len(),
        2,
        "pre-content terminal error must emit terminal ContextReport"
    );
    let failure_report = &reports[1];
    assert_eq!(
        failure_report.last_error_kind,
        Some(ErrorKind::ContentFiltered)
    );
    // Prefix baseline epoch must not advance for an uncommitted failed call.
    assert_eq!(failure_report.context_epoch, baseline.context_epoch);

    // Explicit compaction failure records compaction counters and notifies observer.
    session
        .request_projector()
        .record_compaction_failure(ErrorKind::CompactionThrashing, true);
    let after_compaction = observer.reports();
    assert_eq!(after_compaction.len(), 3);
    let comp_report = &after_compaction[2];
    assert_eq!(comp_report.compaction_failure_count, 1);
    assert_eq!(comp_report.compaction_thrash_count, 1);
    assert_eq!(
        comp_report.last_error_kind,
        Some(ErrorKind::CompactionThrashing)
    );
    let _ = StopReason::EndTurn;
}

#[test]
fn compaction_thrash_does_not_double_count_single_over_limit_compaction() {
    let mut state = CompactionThrashState::new(2);
    // One over-limit compaction (1000 -> 950, limit = 900) counts as re-hit #1.
    assert!(state.record_compaction_result(1000, 950, Some(900)).is_ok());
    // Immediately following request pressure check must not double-count it.
    assert!(state.record_request_pressure(950, Some(900)).is_ok());
    assert_eq!(state.stats().1, 0);
}

#[tokio::test]
async fn manual_noop_compactions_do_not_trip_thrashing() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut session = env.start(
        bypass_config("claude-sonnet-4-5"),
        "claude-sonnet-4-5",
        Some(provider),
        RuntimeHooks::default(),
    );
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    assert!(session.compact(true).await.unwrap().is_none());
    assert!(session.compact(true).await.unwrap().is_none());
    assert!(session.compact(true).await.unwrap().is_none());
}

#[tokio::test]
async fn compaction_thrash_trips_pre_commit_without_disk_memory_divergence() {
    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::CompactionTrigger;
    use loom_runtime::RuntimeCompactionHandler;
    use loom_session::{CompactionConfig, EntryKind, SessionStore, Summarizer};

    struct SameSizeSummarizer;

    #[async_trait::async_trait]
    impl Summarizer for SameSizeSummarizer {
        async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
            let total_chars: usize = messages
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.len()),
                    _ => None,
                })
                .sum();
            Ok("s".repeat(total_chars.saturating_add(50)))
        }
    }

    let store = Arc::new(loom_testing::MemorySessionStore::new());
    let created = store.create().unwrap();
    let sid = created.id.clone();
    for i in 0..8 {
        store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::user(format!("message-{i} {}", "x".repeat(200))),
                },
            )
            .unwrap();
    }
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_recent_tokens: 1,
        ..CompactionConfig::new(500)
    };
    let thrash = Arc::new(Mutex::new(CompactionThrashState::new(2)));
    let handler =
        RuntimeCompactionHandler::new(store.clone(), &sid, config, Arc::new(SameSizeSummarizer))
            .with_thrash_state(Arc::clone(&thrash));

    // Compactions 1 and 2 commit on disk and return Ok(Some(_)) (never post-commit Err).
    let cancel = CancellationToken::new();
    let first = handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .expect("first compaction must return Ok after commit");
    assert!(first.is_some());
    let second = handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .expect("second compaction must return Ok after commit");
    assert!(second.is_some());
    let count_after_two = store
        .load(&sid)
        .unwrap()
        .entries
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::Compaction { .. }))
        .count();
    assert_eq!(count_after_two, 2);

    // Compaction 3 must reject strictly pre-commit with CompactionThrashing.
    let err = handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .expect_err("third compaction must trip pre-commit thrash");
    assert_eq!(err.kind, ErrorKind::CompactionThrashing);
    let count_after_three = store
        .load(&sid)
        .unwrap()
        .entries
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::Compaction { .. }))
        .count();
    assert_eq!(
        count_after_three, 2,
        "pre-commit thrash must not append a new compaction entry on disk"
    );
}

#[tokio::test]
async fn context_report_tracks_retry_count_and_emits_on_retry_exhaustion() {
    let env = TestEnv::new();
    let observer = Arc::new(CapturingObserver::default());
    let mut cfg = bypass_config("claude-sonnet-4-5");
    cfg.retry.max_retries = Some(1);
    cfg.retry.initial_backoff_ms = Some(1);
    cfg.retry.max_backoff_ms = Some(2);
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: transient failure then success on retry attempt 1.
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::RateLimit, "slow down").with_retryable(true),
        )],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
        // Turn 2: exhaust retries (attempt 0 + attempt 1 both fail retryably).
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::Upstream, "err 1").with_retryable(true),
        )],
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::Upstream, "err 2").with_retryable(true),
        )],
    ]));
    let mut session = env.start_with_options(
        cfg,
        "claude-sonnet-4-5",
        Some(provider),
        env.options().with_context_report_observer(observer.clone()),
        RuntimeHooks::default(),
    );

    let r1 = session
        .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r1, AgentEndReason::Completed);
    let reports_after_t1 = observer.reports();
    assert_eq!(reports_after_t1.len(), 1);
    assert_eq!(reports_after_t1[0].retry_count, 1);

    let r2 = session
        .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r2, AgentEndReason::Error);
    let reports_after_t2 = observer.reports();
    assert_eq!(
        reports_after_t2.len(),
        2,
        "retry exhaustion must emit one terminal ContextReport"
    );
    assert_eq!(
        reports_after_t2[1].last_error_kind,
        Some(ErrorKind::Upstream)
    );
    assert_eq!(reports_after_t2[1].retry_count, 1);
    assert_eq!(
        reports_after_t2[1].context_epoch,
        reports_after_t1[0].context_epoch
    );
}

#[tokio::test]
async fn hard_input_limit_error_emits_terminal_context_report() {
    use futures::StreamExt;
    use loom_core::{ModelParams, ModelRequest, ProjectionInput, RequestProjector, SystemPrompt};
    use loom_runtime::context::RuntimeRequestProjector;

    let observer = Arc::new(CapturingObserver::default());
    let projector = Arc::new(
        RuntimeRequestProjector::standalone(0)
            .with_input_limit_tokens(Some(10))
            .with_hard_input_limit(true),
    );
    projector.add_observer(observer.clone());
    let middleware = projector.commit_middleware();

    let messages = vec![Message::user("x".repeat(400))];
    let prompt = SystemPrompt::default();
    let params = ModelParams::default();
    let projected = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let request = ModelRequest {
        model: "m".to_string(),
        messages: projected,
        ..Default::default()
    };
    let next = loom_core::Next::new(loom_core::MiddlewarePoint::ModelCall, "test", 1, |_| {
        Box::pin(async { Box::pin(futures::stream::empty()) as loom_core::ModelStream })
    });
    let exec = loom_core::ExecutionRef::new("t", "a", "i");
    let ctrl = loom_core::ExecutionControl::default();
    let ctx = loom_core::MiddlewareContext::new(
        &exec,
        &ctrl,
        None,
        loom_core::MiddlewarePoint::ModelCall,
        1,
    );
    let mut stream = middleware.model_call(&ctx, request, next).await;
    let event = stream.next().await.expect("error event");
    match event {
        ModelEvent::Error(err) => assert_eq!(err.kind, ErrorKind::InvalidRequest),
        other => panic!("expected InvalidRequest error, got {other:?}"),
    }
    let reports = observer.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].last_error_kind, Some(ErrorKind::InvalidRequest));
    assert_eq!(reports[0].input_limit, Some(10));
    assert!(reports[0].total_estimated_tokens > 10);
    assert_eq!(reports[0].context_epoch, 0);
}

#[tokio::test]
async fn context_overflow_reprojection_tracks_retry_count_across_reprojections() {
    use std::time::Duration;

    use futures::StreamExt;
    use loom_compaction::{CompactionHandler, CompactionMiddleware, CompactionRequest};
    use loom_core::{Agent, MiddlewareRegistry, RetryConfig, RetryMiddleware};
    use loom_runtime::context::RuntimeRequestProjector;

    struct StaticCompactionHandler(Vec<Message>);

    #[async_trait::async_trait]
    impl CompactionHandler for StaticCompactionHandler {
        async fn compact(
            &self,
            _request: CompactionRequest<'_>,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            Ok(Some(self.0.clone()))
        }
    }

    async fn run_case(responses: Vec<Vec<ModelEvent>>, expected_retries: u32, label: &str) {
        let observer = Arc::new(CapturingObserver::default());
        let projector = Arc::new(RuntimeRequestProjector::standalone(0));
        projector.add_observer(observer.clone());
        let provider = Arc::new(ScriptedProvider::new(responses));
        let mut middlewares = MiddlewareRegistry::new();
        middlewares.add(Arc::new(RetryMiddleware::new(
            RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(2))
                .with_jitter(false),
        )));
        middlewares.add(Arc::new(CompactionMiddleware::new(Arc::new(
            StaticCompactionHandler(vec![Message::user("compacted")]),
        ))));
        middlewares.add(projector.commit_middleware());

        let agent = Agent::builder(provider.clone(), "m")
            .projector(projector)
            .middlewares(middlewares)
            .build();
        let (mut run_handle, _steer) = agent
            .start(vec![], "hello", CancellationToken::new())
            .expect("start agent");
        let mut end_reason = None;
        while let Some(event) = run_handle.next().await {
            if let loom_core::AgentEvent::AgentEnd { reason } = event {
                end_reason = Some(reason);
            }
        }
        assert_eq!(end_reason, Some(AgentEndReason::Completed), "{label}");
        let reports = observer.reports();
        assert_eq!(reports.len(), 1, "{label}");
        assert_eq!(reports[0].retry_count, expected_retries, "{label}");
    }

    // (a) RateLimit -> ContextOverflow (compact) -> OK => retry_count == 1
    run_case(
        vec![
            vec![ModelEvent::Error(
                LoomError::new(ErrorKind::RateLimit, "slow down").with_retryable(true),
            )],
            vec![ModelEvent::Error(
                LoomError::new(ErrorKind::ContextOverflow, "too long").with_retryable(false),
            )],
            vec![ModelEvent::Message(Message::assistant_text("recovered"))],
        ],
        1,
        "rate limit -> overflow (compact) -> ok",
    )
    .await;

    // (b) RateLimit -> ContextOverflow (compact) -> RateLimit -> OK => retry_count == 2
    run_case(
        vec![
            vec![ModelEvent::Error(
                LoomError::new(ErrorKind::RateLimit, "slow down 1").with_retryable(true),
            )],
            vec![ModelEvent::Error(
                LoomError::new(ErrorKind::ContextOverflow, "too long").with_retryable(false),
            )],
            vec![ModelEvent::Error(
                LoomError::new(ErrorKind::RateLimit, "slow down 2").with_retryable(true),
            )],
            vec![ModelEvent::Message(Message::assistant_text("recovered"))],
        ],
        2,
        "rate limit -> overflow (compact) -> rate limit -> ok",
    )
    .await;
}

#[tokio::test]
async fn compaction_landing_between_soft_and_input_limit_does_not_trip_thrashing() {
    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::CompactionTrigger;
    use loom_runtime::RuntimeCompactionHandler;
    use loom_runtime::context::RuntimeRequestProjector;
    use loom_session::{CompactionConfig, EntryKind, SessionStore, Summarizer};

    struct FixedUtilizationSummarizer {
        summary_chars: usize,
    }

    #[async_trait::async_trait]
    impl Summarizer for FixedUtilizationSummarizer {
        async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
            Ok("s".repeat(self.summary_chars))
        }
    }

    let store = Arc::new(loom_testing::MemorySessionStore::new());
    let created = store.create().unwrap();
    let sid = created.id.clone();
    // Seed enough tokens that pre-compaction > input_limit (1000).
    for i in 0..8 {
        store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::user(format!("message-{i} {}", "x".repeat(600))),
                },
            )
            .unwrap();
    }
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_recent_tokens: 1,
        ..CompactionConfig::new(1_250) // input_limit = 1000, soft_limit = 850
    };
    let projector = Arc::new(
        RuntimeRequestProjector::standalone(0)
            .with_input_limit_tokens(Some(1_000))
            .with_soft_limit_tokens(Some(850)),
    );
    let thrash = Arc::new(Mutex::new(CompactionThrashState::new(2)));
    // Summary of ~2900 chars (~725 tokens) + kept message (~158 tokens) lands at ~883
    // (above soft_limit=850, strictly below input_limit=1000).
    let handler = RuntimeCompactionHandler::new(
        store.clone(),
        &sid,
        config.clone(),
        Arc::new(FixedUtilizationSummarizer {
            summary_chars: 2_900,
        }),
    )
    .with_request_projector(Arc::clone(&projector))
    .with_thrash_state(Arc::clone(&thrash));

    let cancel = CancellationToken::new();
    for attempt in 0..3 {
        let out = handler
            .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
            .await
            .unwrap_or_else(|e| {
                panic!("attempt {attempt} landing between soft_limit and input_limit must not thrash: {e}")
            });
        assert!(out.is_some());
    }

    // Reset low-gain streak from the identical 2900-char summaries above before
    // testing consecutive compactions that stay >= input_limit (1000).
    thrash.lock().unwrap().reset_streaks();

    // Genuinely exceeding input_limit (1000) across consecutive compactions must still trip thrash.
    let over_handler = RuntimeCompactionHandler::new(
        store,
        &sid,
        config,
        Arc::new(FixedUtilizationSummarizer {
            summary_chars: 4_400, // ~1100 tokens >= input_limit (1000)
        }),
    )
    .with_request_projector(projector)
    .with_thrash_state(thrash);

    assert!(
        over_handler
            .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
            .await
            .is_ok()
    );
    assert!(
        over_handler
            .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
            .await
            .is_ok()
    );
    let err = over_handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .expect_err("consecutive compactions landing >= input_limit must trip thrash");
    assert_eq!(err.kind, ErrorKind::CompactionThrashing);
}
