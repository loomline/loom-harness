//! Staged pre-provider ledger commit, post-projector mutation detection,
//! Step-5 hard input-limit enforcement, and post-response telemetry enrichment.

use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use async_trait::async_trait;
use futures::Stream;
use loom_compaction::estimate_messages_tokens;
use loom_core::{
    EphemeralItemMeta, ErrorKind, Message, Middleware, MiddlewareContext, ModelEvent, ModelRequest,
    ModelStream, Next, ToolDefinition, Usage, normalize_ephemeral_tail_with_meta,
    normalize_request_messages,
};

use super::epoch::EpochSwitchReason;
use super::ledger::ProjectionLedger;
use super::pressure::{
    EpochUsageAnchor, estimate_s0_rendered_tokens, estimate_s1_s2_tokens, hard_input_limit_error,
};
use super::projector::RuntimeRequestProjector;
pub(crate) use super::projector_ledger::extract_s3_sources;
use super::projector_ledger::{
    count_error_evidence_s3, count_synthetic_tool_results, enrich_report_with_usage,
};
use super::report::{CacheMissEvent, ContextReport};
use super::s3_budget::S3GateStats;

/// Reader callback supplying `(nudges_emitted, escalations_triggered)` from
/// the session's `FailureLoopState`.
pub type LoopCountersReader = Arc<dyn Fn() -> (usize, usize) + Send + Sync>;

/// Callback invoked once the provider accepts a request, receiving the final
/// post-`S3BudgetGate` `ephemeral_tail` and aligned `ephemeral_tail_meta`.
pub type LoopNudgeAcceptedHook = Arc<dyn Fn(&[Message], &[EphemeralItemMeta]) + Send + Sync>;

/// Metadata-only error/retry/compaction counters attached to emitted
/// [`ContextReport`] values.
#[derive(Debug, Clone, Default)]
pub(crate) struct ContextTelemetry {
    pub last_error_kind: Option<ErrorKind>,
    pub retry_count: u32,
    pub seen_retry_attempts: BTreeSet<(String, u32, u32)>,
    pub compaction_failure_count: usize,
    pub compaction_thrash_count: usize,
}

impl RuntimeRequestProjector {
    /// Bind a reader callback supplying `(nudges_emitted, escalations_triggered)`.
    pub fn set_loop_counters_reader(&self, reader: Option<LoopCountersReader>) {
        *self
            .loop_counters_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reader;
    }

    pub(crate) fn current_telemetry_snapshot(&self) -> ContextTelemetry {
        self.telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn current_loop_counters(&self) -> (usize, usize) {
        let reader = self
            .loop_counters_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        reader.map_or((0, 0), |read| read())
    }

    /// Increment the per-turn retry counter.
    pub fn record_retry(&self) {
        let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        telemetry.retry_count = telemetry.retry_count.saturating_add(1);
    }

    /// Record the observed zero-based `retry_attempt` for an active model call.
    pub fn record_retry_attempt(&self, retry_attempt: u32) {
        if retry_attempt > 0 {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            telemetry.retry_count = telemetry.retry_count.saturating_add(1).max(retry_attempt);
        }
    }

    pub(crate) fn record_retry_attempt_for_call(
        &self,
        model_call_id: &str,
        reprojection_attempt: usize,
        retry_attempt: u32,
    ) {
        if retry_attempt == 0 {
            return;
        }
        let reprojection_attempt = u32::try_from(reprojection_attempt).unwrap_or(u32::MAX);
        let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if telemetry.seen_retry_attempts.insert((
            model_call_id.to_string(),
            reprojection_attempt,
            retry_attempt,
        )) {
            telemetry.retry_count = telemetry.retry_count.saturating_add(1).max(retry_attempt);
        }
    }

    /// Record the latest observed error kind and optional attempt count.
    pub fn record_error_outcome(&self, kind: ErrorKind, attempts: Option<u32>) {
        let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        telemetry.last_error_kind = Some(kind);
        if let Some(attempts) = attempts
            && attempts > 1
        {
            telemetry.retry_count = telemetry.retry_count.max(attempts - 1);
        }
    }

    /// Record a compaction failure (or thrash trip) and emit a terminal
    /// [`ContextReport`] without mutating the committed prefix baseline.
    /// Consumes any uncommitted `pending_call` so end-of-turn cleanup does not
    /// emit a duplicate terminal failure report.
    pub fn record_compaction_failure(&self, kind: ErrorKind, is_thrash: bool) {
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            telemetry.last_error_kind = Some(kind);
            telemetry.compaction_failure_count =
                telemetry.compaction_failure_count.saturating_add(1);
            if is_thrash {
                telemetry.compaction_thrash_count =
                    telemetry.compaction_thrash_count.saturating_add(1);
            }
        }
        let pending = self.take_pending_call();
        let report = self.build_terminal_failure_report(pending.as_ref());
        self.finalize_and_notify(&report);
    }

    /// Flush a terminal failure [`ContextReport`] if an uncommitted
    /// `pending_call` remains after retry exhaustion or an empty stream,
    /// without mutating the committed prefix baseline.
    pub fn flush_pending_failure_report(&self, kind: Option<ErrorKind>, attempts: Option<u32>) {
        if let Some(kind) = kind {
            self.record_error_outcome(kind, attempts);
        }
        let pending = self.take_pending_call();
        self.take_staged_projection();
        if let Some(pending) = pending {
            let report = self.build_terminal_failure_report(Some(&pending));
            self.finalize_and_notify(&report);
        }
    }

    /// Reset per-turn error and retry counters at the start of a new turn.
    pub fn reset_turn_error_counters(&self) {
        let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        telemetry.last_error_kind = None;
        telemetry.retry_count = 0;
        telemetry.seen_retry_attempts.clear();
    }

    /// Reset all telemetry counters (including compaction failure/thrash counts).
    pub fn reset_all_error_telemetry(&self) {
        *self.telemetry.lock().unwrap_or_else(|e| e.into_inner()) = ContextTelemetry::default();
    }

    pub(crate) fn apply_telemetry_to_report(
        &self,
        report: &mut ContextReport,
        ephemeral_tail: Option<&[Message]>,
        messages: Option<&[Message]>,
    ) {
        let telemetry = self.current_telemetry_snapshot();
        let (loop_nudge_count, loop_escalation_count) = self.current_loop_counters();
        report.last_error_kind = telemetry.last_error_kind;
        report.retry_count = telemetry.retry_count;
        report.loop_nudge_count = loop_nudge_count;
        report.loop_escalation_count = loop_escalation_count;
        report.compaction_failure_count = telemetry.compaction_failure_count;
        report.compaction_thrash_count = telemetry.compaction_thrash_count;
        if let Some(tail) = ephemeral_tail {
            report.error_evidence_count = count_error_evidence_s3(tail);
        }
        if let Some(msgs) = messages {
            report.synthetic_tool_result_count = count_synthetic_tool_results(msgs);
        }
    }

    /// Drain buffered epoch-switch and cache-miss diagnostic events emitted
    /// since the last drain.
    pub fn drain_context_events(&self) -> Vec<loom_protocol::SessionEvent> {
        self.context_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    /// Snapshot cumulative prompt-cache telemetry tracked across accepted main
    /// model responses.
    pub fn cache_telemetry(&self) -> loom_session::CacheUsageTelemetry {
        self.cache_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    /// Seed the live cache tracker (for example after opening an existing
    /// persisted session).
    pub fn seed_cache_tracker(&self, seeded: loom_session::CacheMissTracker) {
        *self.cache_tracker.lock().unwrap_or_else(|e| e.into_inner()) = seeded;
    }

    /// Return whether `next_model` differs from the previously committed model.
    pub(crate) fn would_change_model(&self, next_model: Option<&str>) -> bool {
        let Some(next) = next_model.map(str::trim).filter(|m| !m.is_empty()) else {
            return false;
        };
        let ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger
            .last_model
            .as_deref()
            .is_some_and(|prev| prev != next)
    }

    /// Update the canonical cache-miss tracker from an accepted main model
    /// call's [`Usage`] and populate cumulative/miss telemetry on `ctx.report`.
    pub(crate) fn record_main_cache_usage(&self, usage: &Usage, ctx: &mut CommittedCallContext) {
        let (missed, snap) = {
            let mut tracker = self.cache_tracker.lock().unwrap_or_else(|e| e.into_inner());
            let missed = tracker.record_main(usage);
            (missed, tracker.snapshot())
        };
        ctx.report.missed_cache_tokens = snap.missed_cache_tokens;
        ctx.report.prev_prompt_tokens = snap.prev_prompt_tokens;
        if snap.reported_cache {
            ctx.report.session_cache_read_tokens = Some(snap.session_cache_read_tokens);
            ctx.report.session_prompt_tokens = Some(snap.session_prompt_tokens);
            ctx.report.session_missed_cache_tokens = Some(snap.session_missed_cache_tokens);
        }
        if missed >= loom_session::CACHE_MISS_DIAGNOSTIC_THRESHOLD_TOKENS {
            let prev_prompt = snap.prev_prompt_tokens.unwrap_or(0);
            ctx.report.cache_miss = Some(CacheMissEvent {
                context_epoch: ctx.report.context_epoch,
                missed_tokens: missed,
                prev_prompt_tokens: prev_prompt,
                curr_prompt_tokens: usage.prompt_tokens(),
                cache_read_tokens: usage.cache_read_input_tokens.unwrap_or(0),
                epoch_switch_reason: ctx
                    .report
                    .epoch_switch_reason
                    .filter(|r| *r != EpochSwitchReason::Initial),
                idle_gap_secs: ctx.idle_gap_secs,
                model_changed: ctx.model_changed,
            });
        } else {
            ctx.report.cache_miss = None;
        }
    }
}

/// Projection candidate staged during [`RuntimeRequestProjector::project`] and
/// committed only when the request actually reaches the provider boundary.
#[derive(Debug, Clone)]
pub(crate) struct StagedProjection {
    pub candidate_ledger: ProjectionLedger,
    pub epoch_switch_reason: Option<EpochSwitchReason>,
    pub tool_activation_extended: bool,
    pub microcompacted_count: usize,
    pub omitted_media_count: usize,
    pub now: Instant,
    pub ttl_triggered: bool,
    pub prev_last_request_at: Option<Instant>,
    pub tokens_before_mc_est: usize,
    pub compacted_batches: usize,
    pub invalidated_prefix_tokens_est: usize,
    pub model: Option<String>,
    pub s3_stats: Option<S3GateStats>,
}

/// Uncommitted pre-send projection + normalized request held while a physical
/// provider stream is in flight or awaiting a `RetryMiddleware` retry.
/// Committed into [`ProjectionLedger`] only once the provider accepts the call
/// (first assistant content delta or terminal `ModelEvent::Message`).
#[derive(Debug, Clone)]
pub(crate) struct PendingCallContext {
    pub model_call_id: String,
    pub reprojection_attempt: usize,
    pub attempt_num: u32,
    pub staged: StagedProjection,
    pub rendered_system: String,
    pub tools: Vec<ToolDefinition>,
    pub messages: Vec<Message>,
    pub ephemeral_tail: Vec<Message>,
    pub ephemeral_tail_meta: Vec<EphemeralItemMeta>,
    pub model_changed: bool,
}

/// Committed pre-send metadata held while a provider stream that already
/// emitted content completes so post-response [`Usage`] telemetry can enrich
/// the report and update the epoch-scoped pressure anchor.
#[derive(Debug, Clone)]
pub(crate) struct CommittedCallContext {
    pub attempt_num: u32,
    pub report: ContextReport,
    pub s0_tokens: usize,
    pub message_count: usize,
    pub s3_tokens: usize,
    pub idle_gap_secs: Option<u64>,
    pub model_changed: bool,
}

/// [`loom_compaction::TokenEstimator`] backed by [`RuntimeRequestProjector`]'s
/// unified full-request + epoch-scoped provider-anchor pressure formula.
pub struct ProjectorPressureEstimator {
    projector: Arc<RuntimeRequestProjector>,
}

impl ProjectorPressureEstimator {
    pub fn new(projector: Arc<RuntimeRequestProjector>) -> Self {
        Self { projector }
    }
}

impl loom_compaction::TokenEstimator for ProjectorPressureEstimator {
    fn estimate_request_tokens(&self, request: &ModelRequest) -> usize {
        self.projector.effective_request_pressure(request)
    }
}

/// Innermost `model_call` middleware that commits a staged
/// [`RuntimeRequestProjector`] candidate right at the pre-provider boundary
/// (after `transform_context`, `convert_to_llm`, `before_provider_request`,
/// `S3BudgetGate`, and extension middlewares have all succeeded), enforces
/// Step-5 fail-closed hard `input_limit`, and enriches the emitted
/// [`ContextReport`] with real post-response provider [`Usage`] telemetry.
pub struct ProjectionCommitMiddleware {
    projector: Arc<RuntimeRequestProjector>,
}

impl ProjectionCommitMiddleware {
    pub fn new(projector: Arc<RuntimeRequestProjector>) -> Self {
        Self { projector }
    }

    fn check_hard_input_limit(&self, request: &ModelRequest) -> Option<loom_core::LoomError> {
        if self.projector.hard_input_limit_enabled()
            && let Some(limit) = self.projector.input_limit_tokens()
            && limit > 0
        {
            let s0 = estimate_s0_rendered_tokens(request.system.as_deref(), &request.tools);
            let (s1, s2) = estimate_s1_s2_tokens(&request.messages);
            let s3 = estimate_messages_tokens(&request.ephemeral_tail);
            let total = s0.saturating_add(s1).saturating_add(s2).saturating_add(s3);
            if total > limit {
                return Some(hard_input_limit_error(total, limit, s0, s1, s2, s3));
            }
        }
        None
    }
    fn hard_input_limit_stream(
        &self,
        err: loom_core::LoomError,
        pending: Option<PendingCallContext>,
    ) -> ModelStream {
        self.projector.record_error_outcome(err.kind, err.attempts);
        if let Some(pending) = &pending {
            self.projector
                .clear_pending_call_if(&pending.model_call_id, pending.reprojection_attempt);
        }
        let report = self
            .projector
            .build_terminal_failure_report(pending.as_ref());
        self.projector.finalize_and_notify(&report);
        Box::pin(futures::stream::once(async move { ModelEvent::Error(err) }))
    }
}

#[async_trait]
impl Middleware for ProjectionCommitMiddleware {
    fn name(&self) -> &str {
        "projection_commit"
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        // Normalize idempotently here so committed prefix bytes and token
        // counts match the exact wire messages passed to `provider.stream()`.
        normalize_request_messages(&mut request.messages);
        normalize_ephemeral_tail_with_meta(
            &mut request.ephemeral_tail,
            &mut request.ephemeral_tail_meta,
        );

        if request.retry_attempt > 0 {
            self.projector.record_retry_attempt_for_call(
                &request.attempt.model_call_id,
                request.reprojection_attempt,
                request.retry_attempt,
            );
        }

        let pending = if let Some(mut staged) = self.projector.take_staged_projection() {
            let model_trimmed = request.model.trim();
            if !model_trimmed.is_empty() {
                staged.model = Some(model_trimmed.to_string());
            }
            let model_changed = self.projector.would_change_model(staged.model.as_deref());
            let ctx = PendingCallContext {
                model_call_id: request.attempt.model_call_id.clone(),
                reprojection_attempt: request.reprojection_attempt,
                attempt_num: request.retry_attempt.saturating_add(1),
                staged,
                rendered_system: request.system.clone().unwrap_or_default(),
                tools: request.tools.clone(),
                messages: request.messages.clone(),
                ephemeral_tail: request.ephemeral_tail.clone(),
                ephemeral_tail_meta: request.ephemeral_tail_meta.clone(),
                model_changed,
            };
            if let Some(err) = self.check_hard_input_limit(&request) {
                return self.hard_input_limit_stream(err, Some(ctx));
            }

            self.projector.set_pending_call(ctx.clone());
            Some(ctx)
        } else if request.retry_attempt > 0 {
            let existing = self
                .projector
                .pending_call(&request.attempt.model_call_id, request.reprojection_attempt)
                .map(|mut ctx| {
                    ctx.attempt_num = request.retry_attempt.saturating_add(1);
                    ctx.rendered_system = request.system.clone().unwrap_or_default();
                    ctx.tools = request.tools.clone();
                    ctx.messages = request.messages.clone();
                    ctx.ephemeral_tail = request.ephemeral_tail.clone();
                    ctx.ephemeral_tail_meta = request.ephemeral_tail_meta.clone();
                    ctx
                });
            if let Some(err) = self.check_hard_input_limit(&request) {
                return self.hard_input_limit_stream(err, existing);
            }
            existing
        } else {
            // Custom RequestProjector replaced RuntimeRequestProjector: pass
            // through transparently with zero side effects.
            None
        };

        let Some(pending) = pending else {
            return match next.call(request).await {
                Ok(stream) => stream,
                Err(error) => Box::pin(futures::stream::once(
                    async move { ModelEvent::Error(error) },
                )),
            };
        };

        let projector = Arc::clone(&self.projector);
        let inner = match next.call(request).await {
            Ok(stream) => stream,
            Err(error) => {
                return Box::pin(futures::stream::once(
                    async move { ModelEvent::Error(error) },
                ));
            }
        };
        Box::pin(CommitTelemetryStream {
            inner,
            projector,
            pending: Some(pending),
            committed: None,
            notified: false,
        })
    }
}

fn is_assistant_content_event(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::TextDelta { .. }
            | ModelEvent::ThinkingDelta { .. }
            | ModelEvent::SignatureDelta { .. }
            | ModelEvent::ToolCallStart { .. }
            | ModelEvent::ToolCallArgsDelta { .. }
            | ModelEvent::BlockEnd { .. }
    )
}

struct CommitTelemetryStream {
    inner: ModelStream,
    projector: Arc<RuntimeRequestProjector>,
    pending: Option<PendingCallContext>,
    committed: Option<CommittedCallContext>,
    notified: bool,
}

impl CommitTelemetryStream {
    fn commit_if_needed(&mut self) -> Option<&mut CommittedCallContext> {
        if self.committed.is_none()
            && let Some(pending) = self.pending.take()
        {
            self.committed = Some(self.projector.commit_pending_call(pending));
        }
        self.committed.as_mut()
    }
}

impl Stream for CommitTelemetryStream {
    type Item = ModelEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(event)) => {
                if !this.notified {
                    match &event {
                        ModelEvent::Message(msg) => {
                            let usage = msg.usage;
                            let projector = Arc::clone(&this.projector);
                            let report = this.commit_if_needed().map(|ctx| {
                                if let Some(usage) = usage {
                                    enrich_report_with_usage(&mut ctx.report, &usage);
                                    projector.record_main_cache_usage(&usage, ctx);
                                    projector.record_epoch_usage_anchor(EpochUsageAnchor {
                                        epoch_id: ctx.report.context_epoch,
                                        prompt_tokens: usize::try_from(usage.prompt_tokens())
                                            .unwrap_or(usize::MAX),
                                        anchor_s0_tokens: ctx.s0_tokens,
                                        anchor_message_count: ctx.message_count,
                                        anchor_s3_tokens: ctx.s3_tokens,
                                    });
                                } else {
                                    ctx.report.cache_miss = None;
                                }
                                ctx.report.hook_summary = projector.current_hook_summary();
                                if let Some(mut mw) = projector
                                    .current_middleware_report()
                                    .or_else(|| ctx.report.middleware_report.clone())
                                {
                                    if mw.adopted_attempt.is_none() {
                                        mw.adopted_attempt = Some(ctx.attempt_num);
                                    }
                                    ctx.report.middleware_report = Some(mw);
                                }
                                ctx.report.clone()
                            });
                            if let Some(report) = report {
                                this.notified = true;
                                projector.finalize_and_notify(&report);
                            }
                        }
                        ev if is_assistant_content_event(ev) => {
                            // Provider accepted the request and began streaming
                            // content: commit the prefix baseline once, waiting
                            // for terminal `Message` to attach `Usage` and emit.
                            let _ = this.commit_if_needed();
                        }
                        ModelEvent::Error(err) => {
                            this.projector.record_error_outcome(err.kind, err.attempts);
                            if let Some(ctx) = this.committed.as_mut() {
                                this.projector.apply_telemetry_to_report(
                                    &mut ctx.report,
                                    None,
                                    None,
                                );
                                this.notified = true;
                                this.projector.finalize_and_notify(&ctx.report);
                            } else if !err.retryable
                                && let Some(pending) = this.pending.take()
                            {
                                // Rejected before content with a non-retryable
                                // error: keep the committed prefix baseline
                                // untouched, and emit a terminal failure report
                                // except on `ContextOverflow` (which triggers
                                // compact-and-retry re-projection).
                                this.projector.clear_pending_call_if(
                                    &pending.model_call_id,
                                    pending.reprojection_attempt,
                                );
                                if err.kind != ErrorKind::ContextOverflow {
                                    let report = this
                                        .projector
                                        .build_terminal_failure_report(Some(&pending));
                                    this.notified = true;
                                    this.projector.finalize_and_notify(&report);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Poll::Ready(Some(event))
            }
            Poll::Ready(None) => {
                if !this.notified
                    && let Some(ctx) = this.committed.as_ref()
                {
                    this.notified = true;
                    this.projector.finalize_and_notify(&ctx.report);
                }
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for CommitTelemetryStream {
    fn drop(&mut self) {
        if !self.notified
            && let Some(ctx) = self.committed.as_ref()
        {
            self.notified = true;
            self.projector.finalize_and_notify(&ctx.report);
        }
    }
}
