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
    Message, Middleware, ModelCallNext, ModelEvent, ModelRequest, ModelStream, ToolDefinition,
    Usage, normalize_ephemeral_tail_with_meta, normalize_request_messages,
};

use super::epoch::{
    EpochSwitchReason, sha256_hex, tool_definitions_with_digests, tool_schema_digest,
};
use super::ledger::ProjectionLedger;
use super::pressure::{
    AnchorState, EpochUsageAnchor, estimate_s0_rendered_tokens, estimate_s1_s2_tokens,
    hard_input_limit_error,
};
use super::projector::RuntimeRequestProjector;
use super::report::ContextReport;
use super::s3_budget::S3GateStats;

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
}

/// Encode `S0 + S1 + S2` as an append-only canonical byte stream (one JSON
/// record per line) and return `(full_prefix_bytes, messages_only_bytes)`.
/// Keeping `messages_only_bytes` separate ensures tool tail-append never masks
/// an S1+S2 message prefix divergence.
pub(crate) fn encode_stable_prefix_parts(
    rendered_system: &str,
    tools: &[ToolDefinition],
    messages: &[Message],
) -> (Vec<u8>, Vec<u8>) {
    let mut full = Vec::with_capacity(rendered_system.len() + 256);
    full.extend_from_slice(b"S0:");
    if let Ok(encoded) = serde_json::to_vec(&rendered_system) {
        full.extend_from_slice(&encoded);
    }
    full.push(b'\n');
    for tool in tools {
        full.extend_from_slice(b"T:");
        if let Ok(encoded) = serde_json::to_vec(tool) {
            full.extend_from_slice(&encoded);
        }
        full.push(b'\n');
    }

    let mut msg_bytes = Vec::with_capacity(messages.len() * 64);
    for message in messages {
        msg_bytes.extend_from_slice(b"M:");
        if let Ok(encoded) = serde_json::to_vec(message) {
            msg_bytes.extend_from_slice(&encoded);
        }
        msg_bytes.push(b'\n');
    }
    full.extend_from_slice(&msg_bytes);
    (full, msg_bytes)
}

pub(crate) fn longest_common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

pub(crate) fn extract_s3_sources(messages: &[Message]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for msg in messages {
        if let Some(prov) = &msg.provenance {
            let source = prov.source.trim();
            if !source.is_empty() {
                set.insert(source.to_string());
            }
        }
    }
    set.into_iter().collect()
}

/// Compute provider cache hit ratio strictly from real provider [`Usage`]:
/// `cache_read_input_tokens / (input_tokens + cache_read_input_tokens + cache_creation_input_tokens)`.
/// Returns `None` when the provider did not report cache token fields or when
/// total prompt tokens are zero.
pub(crate) fn compute_provider_cache_hit_ratio(usage: &Usage) -> Option<f64> {
    if usage.cache_read_input_tokens.is_none() && usage.cache_creation_input_tokens.is_none() {
        return None;
    }
    let total = usage.prompt_tokens();
    if total == 0 {
        return None;
    }
    let read = usage.cache_read_input_tokens.unwrap_or(0);
    Some((read as f64 / total as f64).clamp(0.0, 1.0))
}

/// Apply post-response provider [`Usage`] telemetry onto `report` without
/// conflating it with pre-send `prefix_lcp_ratio`.
pub(crate) fn enrich_report_with_usage(report: &mut ContextReport, usage: &Usage) {
    report.input_tokens = Some(usage.input_tokens);
    report.cache_read_tokens = usage.cache_read_input_tokens;
    report.cache_write_tokens = usage.cache_creation_input_tokens;
    report.cache_hit_ratio = compute_provider_cache_hit_ratio(usage);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_staged_into_ledger(
    ledger: &mut ProjectionLedger,
    staged: StagedProjection,
    rendered_system: &str,
    tools: &[ToolDefinition],
    messages: &[Message],
    ephemeral_tail: &[Message],
    input_limit: Option<usize>,
    soft_limit: Option<usize>,
    hook_summary: Option<loom_core::HookDispatchSummary>,
    middleware_report: Option<loom_core::MiddlewareReport>,
) -> ContextReport {
    let prev_prefix_bytes = ledger.last_stable_prefix_bytes.clone();
    let prev_messages_bytes = ledger.last_messages_prefix_bytes.clone();
    let prev_omitted_media_count = ledger.last_omitted_media_count;
    let prev_initialized = ledger.initialized;
    let prev_system_digest = ledger.system_digest.clone();
    let prev_exposed_tool_defs = ledger.exposed_tool_defs.clone();

    let final_sys_digest = sha256_hex(rendered_system.as_bytes());
    let final_tool_defs = tool_definitions_with_digests(tools);
    let final_tools_digest = tool_schema_digest(tools);

    let mut next_ledger = staged.candidate_ledger;
    let mut epoch_switch_reason = staged.epoch_switch_reason;
    let mut tool_activation_extended = staged.tool_activation_extended;

    // Re-verify S0 against the committed ledger in case a post-projector hook
    // (`before_provider_request`) or request-mutating middleware modified
    // `request.system` or `request.tools`. Preserve `next_ledger.frozen_overrides`
    // because `project()` already applied them to `messages` for this request;
    // wiping them here would revert compacted tool results on the next
    // unchanged turn and trigger a false `PrefixDiverged`.
    if prev_initialized && epoch_switch_reason.is_none() {
        if final_sys_digest != prev_system_digest {
            next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
            next_ledger.epoch_reason = EpochSwitchReason::SystemPromptChanged;
            next_ledger.epoch_anchor = AnchorState::Cleared;
            epoch_switch_reason = Some(EpochSwitchReason::SystemPromptChanged);
            tool_activation_extended = false;
        } else if final_tool_defs != prev_exposed_tool_defs {
            let prev_len = prev_exposed_tool_defs.len();
            if final_tool_defs.len() > prev_len
                && final_tool_defs[..prev_len] == prev_exposed_tool_defs[..]
            {
                tool_activation_extended = true;
            } else {
                next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
                next_ledger.epoch_reason = EpochSwitchReason::ToolSchemaChanged;
                next_ledger.epoch_anchor = AnchorState::Cleared;
                epoch_switch_reason = Some(EpochSwitchReason::ToolSchemaChanged);
                tool_activation_extended = false;
            }
        }
    }
    next_ledger.system_digest = final_sys_digest.clone();
    next_ledger.tool_schema_digest = final_tools_digest.clone();
    next_ledger.exposed_tool_defs = final_tool_defs;

    let (current_prefix_bytes, current_messages_bytes) =
        encode_stable_prefix_parts(rendered_system, tools, messages);
    let stable_prefix_hash = sha256_hex(&current_prefix_bytes);
    let lcp_bytes = longest_common_prefix_len(&prev_prefix_bytes, &current_prefix_bytes);
    let msg_lcp_bytes = longest_common_prefix_len(&prev_messages_bytes, &current_messages_bytes);
    let prefix_lcp_ratio = (!prev_prefix_bytes.is_empty() && !current_prefix_bytes.is_empty())
        .then(|| (lcp_bytes as f64 / current_prefix_bytes.len() as f64).clamp(0.0, 1.0));
    let cold_start_or_ttl = prev_prefix_bytes.is_empty() || staged.ttl_triggered;

    // Always inspect S1+S2 message prefix continuity even when
    // `tool_activation_extended` is true so tool tail-append never masks an
    // S1+S2 divergence, and detect both image omission (0 -> 1) and image
    // restoration (1 -> 0) under `max_images` changes.
    let first_unexpected_divergence = if epoch_switch_reason.is_some() {
        None
    } else if !prev_messages_bytes.is_empty() && msg_lcp_bytes < prev_messages_bytes.len() {
        if staged.omitted_media_count != prev_omitted_media_count {
            // Request-only media cap omitted or restored an image in previously
            // sent history: promote to an explicit Microcompact epoch while
            // preserving `frozen_overrides` already applied to `messages` so
            // the next turn does not revert compacted tool results.
            next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
            next_ledger.epoch_reason = EpochSwitchReason::Microcompact;
            next_ledger.epoch_anchor = AnchorState::Cleared;
            epoch_switch_reason = Some(EpochSwitchReason::Microcompact);
            None
        } else {
            // Unexpected mutation to previously sent S1+S2 prefix bytes (for
            // example by `transform_context`, `before_provider_request`, or
            // request-mutating middleware, or alongside tool tail-append).
            next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
            next_ledger.epoch_reason = EpochSwitchReason::PrefixDiverged;
            next_ledger.epoch_anchor = AnchorState::Cleared;
            epoch_switch_reason = Some(EpochSwitchReason::PrefixDiverged);
            Some(lcp_bytes)
        }
    } else if !tool_activation_extended && lcp_bytes < prev_prefix_bytes.len() {
        next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
        next_ledger.epoch_reason = EpochSwitchReason::PrefixDiverged;
        next_ledger.epoch_anchor = AnchorState::Cleared;
        epoch_switch_reason = Some(EpochSwitchReason::PrefixDiverged);
        Some(lcp_bytes)
    } else {
        None
    };

    if epoch_switch_reason.is_some() && epoch_switch_reason != Some(EpochSwitchReason::Initial) {
        next_ledger.epoch_anchor = AnchorState::Cleared;
    }

    next_ledger.last_stable_prefix_bytes = current_prefix_bytes;
    next_ledger.last_messages_prefix_bytes = current_messages_bytes;
    next_ledger.last_omitted_media_count = staged.omitted_media_count;
    next_ledger.last_request_at = Some(staged.now);
    next_ledger.initialized = true;
    *ledger = next_ledger;

    let s0_estimated_tokens = estimate_s0_rendered_tokens(
        (!rendered_system.is_empty()).then_some(rendered_system),
        tools,
    );
    let (s1_estimated_tokens, s2_estimated_tokens) = estimate_s1_s2_tokens(messages);
    let s3_estimated_tokens = estimate_messages_tokens(ephemeral_tail);
    let total_estimated_tokens = s0_estimated_tokens
        .saturating_add(s1_estimated_tokens)
        .saturating_add(s2_estimated_tokens)
        .saturating_add(s3_estimated_tokens);

    let (s3_trimmed_count, s3_dropped_count) = match &staged.s3_stats {
        Some(stats) => (stats.trimmed_count, stats.dropped_count),
        None => (0, 0),
    };
    let s3_sources = if ephemeral_tail.is_empty() {
        staged
            .s3_stats
            .map(|stats| stats.sources)
            .unwrap_or_default()
    } else {
        extract_s3_sources(ephemeral_tail)
    };

    ContextReport {
        context_epoch: ledger.epoch_id,
        epoch_switch_reason,
        s0_estimated_tokens,
        s1_estimated_tokens,
        s2_estimated_tokens,
        s3_estimated_tokens,
        total_estimated_tokens,
        input_limit,
        soft_limit,
        s3_sources,
        s3_trimmed_count,
        s3_dropped_count,
        system_digest: final_sys_digest,
        tool_schema_digest: final_tools_digest,
        stable_prefix_hash,
        lcp_bytes,
        prefix_lcp_ratio,
        first_unexpected_divergence,
        tool_activation_extended,
        microcompacted_count: staged.microcompacted_count,
        omitted_media_count: staged.omitted_media_count,
        input_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_hit_ratio: None,
        cold_start_or_ttl,
        hook_summary,
        middleware_report,
    }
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
}

#[async_trait]
impl Middleware for ProjectionCommitMiddleware {
    fn name(&self) -> &str {
        "projection_commit"
    }

    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        // Normalize idempotently here so committed prefix bytes and token
        // counts match the exact wire messages passed to `provider.stream()`.
        normalize_request_messages(&mut request.messages);
        normalize_ephemeral_tail_with_meta(
            &mut request.ephemeral_tail,
            &mut request.ephemeral_tail_meta,
        );

        let pending = if let Some(staged) = self.projector.take_staged_projection() {
            if let Some(err) = self.check_hard_input_limit(&request) {
                return Box::pin(futures::stream::once(async move { ModelEvent::Error(err) }));
            }

            let ctx = PendingCallContext {
                model_call_id: request.attempt.model_call_id.clone(),
                reprojection_attempt: request.reprojection_attempt,
                attempt_num: request.retry_attempt.saturating_add(1),
                staged,
                rendered_system: request.system.clone().unwrap_or_default(),
                tools: request.tools.clone(),
                messages: request.messages.clone(),
                ephemeral_tail: request.ephemeral_tail.clone(),
            };
            self.projector.set_pending_call(ctx.clone());
            Some(ctx)
        } else if request.retry_attempt > 0 {
            if let Some(err) = self.check_hard_input_limit(&request) {
                return Box::pin(futures::stream::once(async move { ModelEvent::Error(err) }));
            }
            self.projector
                .pending_call(&request.attempt.model_call_id, request.reprojection_attempt)
                .map(|mut ctx| {
                    ctx.attempt_num = request.retry_attempt.saturating_add(1);
                    ctx.rendered_system = request.system.clone().unwrap_or_default();
                    ctx.tools = request.tools.clone();
                    ctx.messages = request.messages.clone();
                    ctx.ephemeral_tail = request.ephemeral_tail.clone();
                    ctx
                })
        } else {
            // Custom RequestProjector replaced RuntimeRequestProjector: pass
            // through transparently with zero side effects.
            None
        };

        let Some(pending) = pending else {
            return next(request).await;
        };

        let projector = Arc::clone(&self.projector);
        let inner = next(request).await;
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
                                    projector.record_epoch_usage_anchor(EpochUsageAnchor {
                                        epoch_id: ctx.report.context_epoch,
                                        prompt_tokens: usize::try_from(usage.prompt_tokens())
                                            .unwrap_or(usize::MAX),
                                        anchor_s0_tokens: ctx.s0_tokens,
                                        anchor_message_count: ctx.message_count,
                                        anchor_s3_tokens: ctx.s3_tokens,
                                    });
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
                            if let Some(ctx) = this.committed.as_ref() {
                                this.notified = true;
                                this.projector.finalize_and_notify(&ctx.report);
                            } else if !err.retryable
                                && let Some(pending) = this.pending.take()
                            {
                                // Rejected before content with a non-retryable
                                // error (including `ContextOverflow`): do not
                                // commit the rejected payload as prefix baseline
                                // and do not emit an intermediate report.
                                this.projector.clear_pending_call_if(
                                    &pending.model_call_id,
                                    pending.reprojection_attempt,
                                );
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
