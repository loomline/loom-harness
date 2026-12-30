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
    ContentBlock, EphemeralItemMeta, ErrorKind, Message, Middleware, MiddlewareContext, ModelEvent,
    ModelRequest, ModelStream, Next, ToolDefinition, Usage, normalize_ephemeral_tail_with_meta,
    normalize_request_messages,
};

use super::error_evidence::ERROR_EVIDENCE_KIND;

use super::epoch::{
    EpochSwitchReason, sha256_hex, tool_definitions_with_digests, tool_schema_digest,
};
use super::ledger::ProjectionLedger;
use super::pressure::{
    AnchorState, EpochUsageAnchor, estimate_s0_rendered_tokens, estimate_s1_s2_tokens,
    hard_input_limit_error,
};
use super::projector::RuntimeRequestProjector;
use super::report::{CacheMissEvent, ContextEpochSwitchEvent, ContextReport};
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

fn count_error_evidence_s3(ephemeral_tail: &[Message]) -> usize {
    ephemeral_tail
        .iter()
        .filter(|msg| {
            msg.provenance
                .as_ref()
                .is_some_and(|p| p.kind == ERROR_EVIDENCE_KIND)
        })
        .count()
}

fn count_synthetic_blocks(blocks: &[ContentBlock]) -> usize {
    let mut count = 0usize;
    for block in blocks {
        if let ContentBlock::ToolResult {
            synthetic, content, ..
        } = block
        {
            if *synthetic {
                count += 1;
            }
            count += count_synthetic_blocks(content);
        }
    }
    count
}

fn count_synthetic_tool_results(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|msg| count_synthetic_blocks(&msg.content))
        .sum()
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

    fn apply_telemetry_to_report(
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

    fn build_terminal_failure_report(&self, pending: Option<&PendingCallContext>) -> ContextReport {
        if let Some(pending) = pending {
            let s0_estimated_tokens = estimate_s0_rendered_tokens(
                (!pending.rendered_system.is_empty()).then_some(pending.rendered_system.as_str()),
                &pending.tools,
            );
            let (s1_estimated_tokens, s2_estimated_tokens) =
                estimate_s1_s2_tokens(&pending.messages);
            let s3_estimated_tokens = estimate_messages_tokens(&pending.ephemeral_tail);
            let total_estimated_tokens = s0_estimated_tokens
                .saturating_add(s1_estimated_tokens)
                .saturating_add(s2_estimated_tokens)
                .saturating_add(s3_estimated_tokens);
            let (s3_trimmed_count, s3_dropped_count) = match &pending.staged.s3_stats {
                Some(stats) => (stats.trimmed_count, stats.dropped_count),
                None => (0, 0),
            };
            let s3_sources = if pending.ephemeral_tail.is_empty() {
                pending
                    .staged
                    .s3_stats
                    .as_ref()
                    .map(|stats| stats.sources.clone())
                    .unwrap_or_default()
            } else {
                extract_s3_sources(&pending.ephemeral_tail)
            };
            let (prefix_bytes, _) = encode_stable_prefix_parts(
                &pending.rendered_system,
                &pending.tools,
                &pending.messages,
            );
            let mut report = ContextReport {
                context_epoch: self.context_epoch(),
                epoch_switch_reason: None,
                epoch_switch: None,
                s0_estimated_tokens,
                s1_estimated_tokens,
                s2_estimated_tokens,
                s3_estimated_tokens,
                total_estimated_tokens,
                input_limit: self.input_limit_tokens(),
                soft_limit: self.soft_limit_tokens(),
                s3_sources,
                s3_trimmed_count,
                s3_dropped_count,
                system_digest: sha256_hex(pending.rendered_system.as_bytes()),
                tool_schema_digest: tool_schema_digest(&pending.tools),
                stable_prefix_hash: sha256_hex(&prefix_bytes),
                lcp_bytes: 0,
                prefix_lcp_ratio: None,
                first_unexpected_divergence: None,
                tool_activation_extended: false,
                microcompacted_count: pending.staged.microcompacted_count,
                omitted_media_count: pending.staged.omitted_media_count,
                input_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                cache_hit_ratio: None,
                missed_cache_tokens: None,
                prev_prompt_tokens: None,
                session_cache_read_tokens: None,
                session_prompt_tokens: None,
                session_missed_cache_tokens: None,
                cache_miss: None,
                cold_start_or_ttl: false,
                hook_summary: self.current_hook_summary(),
                middleware_report: self.current_middleware_report(),
                error_evidence_count: 0,
                last_error_kind: None,
                retry_count: 0,
                loop_nudge_count: 0,
                loop_escalation_count: 0,
                synthetic_tool_result_count: 0,
                compaction_failure_count: 0,
                compaction_thrash_count: 0,
            };
            self.apply_telemetry_to_report(
                &mut report,
                Some(&pending.ephemeral_tail),
                Some(&pending.messages),
            );
            return report;
        }
        let mut report = self.last_report().unwrap_or_else(|| ContextReport {
            context_epoch: self.context_epoch(),
            epoch_switch_reason: None,
            epoch_switch: None,
            s0_estimated_tokens: 0,
            s1_estimated_tokens: 0,
            s2_estimated_tokens: 0,
            s3_estimated_tokens: 0,
            total_estimated_tokens: 0,
            input_limit: self.input_limit_tokens(),
            soft_limit: self.soft_limit_tokens(),
            s3_sources: Vec::new(),
            s3_trimmed_count: 0,
            s3_dropped_count: 0,
            system_digest: String::new(),
            tool_schema_digest: String::new(),
            stable_prefix_hash: String::new(),
            lcp_bytes: 0,
            prefix_lcp_ratio: None,
            first_unexpected_divergence: None,
            tool_activation_extended: false,
            microcompacted_count: 0,
            omitted_media_count: 0,
            input_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_hit_ratio: None,
            missed_cache_tokens: None,
            prev_prompt_tokens: None,
            session_cache_read_tokens: None,
            session_prompt_tokens: None,
            session_missed_cache_tokens: None,
            cache_miss: None,
            cold_start_or_ttl: false,
            hook_summary: self.current_hook_summary(),
            middleware_report: self.current_middleware_report(),
            error_evidence_count: 0,
            last_error_kind: None,
            retry_count: 0,
            loop_nudge_count: 0,
            loop_escalation_count: 0,
            synthetic_tool_result_count: 0,
            compaction_failure_count: 0,
            compaction_thrash_count: 0,
        });
        self.apply_telemetry_to_report(&mut report, None, None);
        report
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
    telemetry: ContextTelemetry,
    loop_counters: (usize, usize),
) -> ContextReport {
    let prev_prefix_bytes = ledger.last_stable_prefix_bytes.clone();
    let prev_messages_bytes = ledger.last_messages_prefix_bytes.clone();
    let prev_omitted_media_count = ledger.last_omitted_media_count;
    let prev_stable_estimated_tokens = ledger.last_stable_estimated_tokens;
    let prev_stable_prefix_len = ledger.last_stable_prefix_len;
    let prev_initialized = ledger.initialized;
    let prev_system_digest = ledger.system_digest.clone();
    let prev_exposed_tool_defs = ledger.exposed_tool_defs.clone();
    let prev_model = ledger.last_model.clone();
    let tokens_before_mc_est = staged.tokens_before_mc_est;
    let compacted_batches = staged.compacted_batches;
    let staged_invalidated_tokens_est = staged.invalidated_prefix_tokens_est;
    let current_model = staged
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);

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

    let current_prefix_len = current_prefix_bytes.len();
    next_ledger.last_stable_prefix_bytes = current_prefix_bytes;
    next_ledger.last_messages_prefix_bytes = current_messages_bytes;
    next_ledger.last_committed_message_count = messages.len();
    next_ledger.last_omitted_media_count = staged.omitted_media_count;
    next_ledger.last_request_at = Some(staged.now);
    next_ledger.last_model = current_model.or(prev_model);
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
    ledger.last_stable_estimated_tokens = s0_estimated_tokens
        .saturating_add(s1_estimated_tokens)
        .saturating_add(s2_estimated_tokens);
    ledger.last_stable_prefix_len = current_prefix_len;

    let epoch_switch = epoch_switch_reason
        .filter(|reason| *reason != EpochSwitchReason::Initial)
        .map(|reason| {
            let tokens_after_est = s0_estimated_tokens
                .saturating_add(s1_estimated_tokens)
                .saturating_add(s2_estimated_tokens);
            let tokens_before_est = tokens_before_mc_est
                .max(prev_stable_estimated_tokens)
                .max(tokens_after_est);
            let saved_tokens_est = tokens_before_est.saturating_sub(tokens_after_est);
            let omitted_media_delta =
                staged.omitted_media_count as i64 - prev_omitted_media_count as i64;
            let invalidated_prefix_tokens_est = if staged_invalidated_tokens_est > 0 {
                staged_invalidated_tokens_est
            } else if matches!(
                reason,
                EpochSwitchReason::SystemPromptChanged
                    | EpochSwitchReason::ToolSchemaChanged
                    | EpochSwitchReason::SecurityRevocation
                    | EpochSwitchReason::PrefixDiverged
            ) && !prev_prefix_bytes.is_empty()
            {
                prev_prefix_bytes.len().saturating_sub(lcp_bytes) / 4
            } else if reason == EpochSwitchReason::Microcompact
                && staged.omitted_media_count != prev_omitted_media_count
                && !prev_messages_bytes.is_empty()
            {
                prev_messages_bytes.len().saturating_sub(msg_lcp_bytes) / 4
            } else if matches!(
                reason,
                EpochSwitchReason::DurableCompaction
                    | EpochSwitchReason::BranchSwitch
                    | EpochSwitchReason::ExplicitReset
            ) {
                let baseline = if prev_prefix_bytes.is_empty() {
                    prev_stable_prefix_len
                } else {
                    prev_prefix_bytes.len().saturating_sub(lcp_bytes)
                };
                baseline / 4
            } else {
                0
            };
            ContextEpochSwitchEvent {
                epoch_id: ledger.epoch_id,
                reason,
                tokens_before_est,
                tokens_after_est,
                saved_tokens_est,
                compacted_batches,
                omitted_media_delta,
                invalidated_prefix_tokens_est,
            }
        });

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
        epoch_switch,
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
        missed_cache_tokens: None,
        prev_prompt_tokens: None,
        session_cache_read_tokens: None,
        session_prompt_tokens: None,
        session_missed_cache_tokens: None,
        cache_miss: None,
        cold_start_or_ttl,
        hook_summary,
        middleware_report,
        error_evidence_count: count_error_evidence_s3(ephemeral_tail),
        last_error_kind: telemetry.last_error_kind,
        retry_count: telemetry.retry_count,
        loop_nudge_count: loop_counters.0,
        loop_escalation_count: loop_counters.1,
        synthetic_tool_result_count: count_synthetic_tool_results(messages),
        compaction_failure_count: telemetry.compaction_failure_count,
        compaction_thrash_count: telemetry.compaction_thrash_count,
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
