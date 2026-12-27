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
