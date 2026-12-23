//! Per-request context projection observability report and observer seam.
//!
//! [`ContextReport`] carries only digests, counts, byte offsets, and token
//! estimates — never raw prompt or message bodies.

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
    pub s3_trimmed_count: usize,
    #[serde(default)]
    pub s3_dropped_count: usize,
    pub system_digest: String,
    pub tool_schema_digest: String,
    pub stable_prefix_hash: String,
    pub lcp_bytes: usize,
    pub first_unexpected_divergence: Option<usize>,
    pub tool_activation_extended: bool,
    pub microcompacted_count: usize,
    pub omitted_media_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_summary: Option<loom_core::HookDispatchSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middleware_report: Option<loom_core::MiddlewareReport>,
}

/// Optional host observer notified after every request projection.
pub trait ContextReportObserver: Send + Sync {
    fn on_report(&self, report: &ContextReport);
}
