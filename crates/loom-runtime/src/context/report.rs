//! Per-request context projection observability report and observer seam.
//!
//! [`ContextReport`] carries only digests, counts, byte offsets, token
//! estimates, and provider usage telemetry — never raw prompt or message
//! bodies.

use serde::{Deserialize, Serialize};

use super::epoch::EpochSwitchReason;

/// Structured summary emitted for every model request projected by
/// [`super::RuntimeRequestProjector`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextReport {
    pub context_epoch: u64,
    pub epoch_switch_reason: Option<EpochSwitchReason>,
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
