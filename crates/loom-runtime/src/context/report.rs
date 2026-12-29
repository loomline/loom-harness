//! Per-request context projection observability report and observer seam.
//!
//! [`ContextReport`] carries only digests, counts, byte offsets, token
//! estimates, and provider usage telemetry — never raw prompt or message
//! bodies.

use std::collections::VecDeque;

use loom_protocol::SessionEvent;
use serde::{Deserialize, Serialize};

use super::epoch::EpochSwitchReason;

/// Maximum buffered context observability protocol events retained before
/// dropping the oldest entry when no app-server consumer is draining them.
pub(crate) const MAX_BUFFERED_CONTEXT_EVENTS: usize = 256;

/// Structured event emitted whenever request projection opens a non-initial
/// context epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextEpochSwitchEvent {
    pub epoch_id: u64,
    pub reason: EpochSwitchReason,
    pub tokens_before_est: usize,
    pub tokens_after_est: usize,
    pub saved_tokens_est: usize,
    pub compacted_batches: usize,
    pub omitted_media_delta: i64,
    pub invalidated_prefix_tokens_est: usize,
}

/// Structured diagnostic emitted when a main model call misses at least
/// [`loom_session::CACHE_MISS_DIAGNOSTIC_THRESHOLD_TOKENS`] cached prompt
/// tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMissEvent {
    pub context_epoch: u64,
    pub missed_tokens: u64,
    pub prev_prompt_tokens: u64,
    pub curr_prompt_tokens: u64,
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_switch_reason: Option<EpochSwitchReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_gap_secs: Option<u64>,
    #[serde(default)]
    pub model_changed: bool,
}

/// Convert any epoch-switch or cache-miss diagnostic attached to `report` into
/// durable [`SessionEvent`] values suitable for the app-server event journal.
pub fn report_to_protocol_events(report: &ContextReport) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    if let Some(switch) = &report.epoch_switch {
        events.push(SessionEvent::ContextEpochSwitched {
            epoch_id: switch.epoch_id,
            reason: switch.reason.as_str().to_string(),
            tokens_before_est: switch.tokens_before_est,
            tokens_after_est: switch.tokens_after_est,
            saved_tokens_est: switch.saved_tokens_est,
            compacted_batches: switch.compacted_batches,
            omitted_media_delta: switch.omitted_media_delta,
            invalidated_prefix_tokens_est: switch.invalidated_prefix_tokens_est,
        });
    }
    if let Some(miss) = &report.cache_miss {
        events.push(SessionEvent::CacheMissDiagnostic {
            context_epoch: miss.context_epoch,
            missed_tokens: miss.missed_tokens,
            prev_prompt_tokens: miss.prev_prompt_tokens,
            curr_prompt_tokens: miss.curr_prompt_tokens,
            cache_read_tokens: miss.cache_read_tokens,
            epoch_switch_reason: miss.epoch_switch_reason.map(|r| r.as_str().to_string()),
            idle_gap_secs: miss.idle_gap_secs,
            model_changed: miss.model_changed,
        });
    }
    events
}

pub(crate) fn push_bounded_context_events(
    queue: &mut VecDeque<SessionEvent>,
    events: impl IntoIterator<Item = SessionEvent>,
) {
    for event in events {
        if queue.len() >= MAX_BUFFERED_CONTEXT_EVENTS {
            queue.pop_front();
        }
        queue.push_back(event);
    }
}

pub(crate) fn count_compacted_batches(
    before: &[loom_core::Message],
    after: &[loom_core::Message],
) -> usize {
    let mut batches = 0usize;
    let mut in_compacted_batch = false;
    for (a, b) in before.iter().zip(after.iter()) {
        if a.role != loom_core::Role::Tool {
            in_compacted_batch = false;
            continue;
        }
        if a != b && !in_compacted_batch {
            batches = batches.saturating_add(1);
            in_compacted_batch = true;
        }
    }
    batches
}

/// Structured summary emitted for every model request projected by
/// [`super::RuntimeRequestProjector`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextReport {
    pub context_epoch: u64,
    pub epoch_switch_reason: Option<EpochSwitchReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_switch: Option<ContextEpochSwitchEvent>,
    pub s0_estimated_tokens: usize,
    pub s1_estimated_tokens: usize,
    pub s2_estimated_tokens: usize,
    pub s3_estimated_tokens: usize,
    #[serde(default)]
    pub total_estimated_tokens: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_limit: Option<usize>,
    #[serde(default)]
    pub s3_sources: Vec<String>,
    #[serde(default)]
    pub s3_trimmed_count: usize,
    #[serde(default)]
    pub s3_dropped_count: usize,
    pub system_digest: String,
    pub tool_schema_digest: String,
    pub stable_prefix_hash: String,
    pub lcp_bytes: usize,
    /// Pre-send longest-common-prefix ratio (`lcp_bytes / prefix_bytes`)
    /// relative to the previous request; distinct from provider
    /// `cache_hit_ratio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_lcp_ratio: Option<f64>,
    pub first_unexpected_divergence: Option<usize>,
    pub tool_activation_extended: bool,
    pub microcompacted_count: usize,
    pub omitted_media_count: usize,
    /// Post-response provider non-cached input tokens (`Usage.input_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Post-response provider cache read tokens (`Usage.cache_read_input_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// Post-response provider cache creation/write tokens (`Usage.cache_creation_input_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Post-response provider cache hit ratio computed strictly from real
    /// provider `Usage` (`cache_read_tokens / prompt_tokens`), never fabricated
    /// from pre-send `lcp_bytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    /// Noise-floored missed cached tokens on this main call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_cache_tokens: Option<u64>,
    /// Prompt tokens of the immediately preceding main call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_prompt_tokens: Option<u64>,
    /// Cumulative `cache_read_input_tokens` across main calls in the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cache_read_tokens: Option<u64>,
    /// Cumulative `prompt_tokens` across main calls in the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_prompt_tokens: Option<u64>,
    /// Cumulative noise-floored missed cached tokens across main calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_missed_cache_tokens: Option<u64>,
    /// Structured cache-miss diagnostic when `missed_cache_tokens` meets or
    /// exceeds [`loom_session::CACHE_MISS_DIAGNOSTIC_THRESHOLD_TOKENS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_miss: Option<CacheMissEvent>,
    /// `true` when this request ran on a cold cache start (no prior committed
    /// prefix) or after idle cache TTL expiry.
    #[serde(default)]
    pub cold_start_or_ttl: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_summary: Option<loom_core::HookDispatchSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middleware_report: Option<loom_core::MiddlewareReport>,
    #[serde(default)]
    pub error_evidence_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_kind: Option<loom_core::ErrorKind>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub loop_nudge_count: usize,
    #[serde(default)]
    pub loop_escalation_count: usize,
    #[serde(default)]
    pub synthetic_tool_result_count: usize,
    #[serde(default)]
    pub compaction_failure_count: usize,
    #[serde(default)]
    pub compaction_thrash_count: usize,
}

/// Optional host observer notified after every request projection.
pub trait ContextReportObserver: Send + Sync {
    fn on_report(&self, report: &ContextReport);
}
