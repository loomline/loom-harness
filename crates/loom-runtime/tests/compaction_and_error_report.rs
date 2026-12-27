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
    let mut session = env.start(
        bypass_config("claude-sonnet-4-5"),
        "claude-sonnet-4-5",
        Some(provider),
        RuntimeHooks::default().with_context_report_observer(observer.clone()),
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
    use loom_compaction::CompactionHandler;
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
    let first = handler
        .compact(CompactionTrigger::Manual)
        .await
        .expect("first compaction must return Ok after commit");
    assert!(first.is_some());
    let second = handler
        .compact(CompactionTrigger::Manual)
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
        .compact(CompactionTrigger::Manual)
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
    let mut session = env.start(
        cfg,
        "claude-sonnet-4-5",
        Some(provider),
        RuntimeHooks::default().with_context_report_observer(observer.clone()),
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
        .project(&ProjectionInput {
            messages: &messages,
            system_prompt: &prompt,
            tools: &[],
            tool_specs: &[],
            params: &params,
            compaction_attempt: 0,
        })
        .unwrap();
    let request = ModelRequest {
        model: "m".to_string(),
        messages: projected,
        ..Default::default()
    };
    let next: loom_core::ModelCallNext = Arc::new(|_| {
        Box::pin(async { Box::pin(futures::stream::empty()) as loom_core::ModelStream })
    });
    let mut stream = middleware.model_call(request, next).await;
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
async fn context_overflow_reprojection_during_retry_does_not_double_count_retry_count() {
    use futures::StreamExt;
    use loom_core::{
        ExecutionRef, ModelAttemptContext, ModelParams, ModelRequest, ProjectionInput,
        RequestProjector, SystemPrompt,
    };
    use loom_runtime::context::RuntimeRequestProjector;

    let observer = Arc::new(CapturingObserver::default());
    let projector = Arc::new(RuntimeRequestProjector::standalone(0));
    projector.add_observer(observer.clone());
    let middleware = projector.commit_middleware();

    let messages = vec![Message::user("hello")];
    let prompt = SystemPrompt::default();
    let params = ModelParams::default();
    let project_once = |compaction_attempt: usize| {
        projector
            .project(&ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt,
            })
            .unwrap()
    };

    let make_req =
        |projected: Vec<Message>, retry_attempt: u32, reprojection_attempt: usize| ModelRequest {
            model: "m".to_string(),
            messages: projected,
            attempt: ModelAttemptContext::new(
                ExecutionRef::new("sess-1", "runtime", "inv-1"),
                "call-overflow",
                retry_attempt.saturating_add(1),
                CancellationToken::new(),
            ),
            retry_attempt,
            reprojection_attempt,
            ..Default::default()
        };

    // Attempt 0 fails transiently with RateLimit.
    let next_rate_limit: loom_core::ModelCallNext = Arc::new(|_| {
        Box::pin(async {
            Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                LoomError::new(ErrorKind::RateLimit, "slow down").with_retryable(true),
            )])) as loom_core::ModelStream
        })
    });
    let mut s0 = middleware
        .model_call(make_req(project_once(0), 0, 0), next_rate_limit)
        .await;
    assert!(matches!(s0.next().await, Some(ModelEvent::Error(_))));

    // Retry attempt 1 hits non-retryable ContextOverflow before content.
    let next_overflow: loom_core::ModelCallNext = Arc::new(|_| {
        Box::pin(async {
            Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                LoomError::new(ErrorKind::ContextOverflow, "too long").with_retryable(false),
            )])) as loom_core::ModelStream
        })
    });
    let mut s1 = middleware
        .model_call(make_req(messages.clone(), 1, 0), next_overflow)
        .await;
    assert!(matches!(s1.next().await, Some(ModelEvent::Error(_))));

    // Re-projection attempt 1 under the same retry attempt succeeds.
    let next_ok: loom_core::ModelCallNext = Arc::new(|_| {
        Box::pin(async {
            Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant_text("recovered"),
            )])) as loom_core::ModelStream
        })
    });
    let mut s2 = middleware
        .model_call(make_req(project_once(1), 1, 1), next_ok)
        .await;
    assert!(matches!(s2.next().await, Some(ModelEvent::Message(_))));

    let reports = observer.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].retry_count, 1);
}
