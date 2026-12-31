//! Shared rollout token budget for a subagent tree.
//!
//! One budget handle is shared by the parent session and every subagent it
//! spawns. Usage is accumulated monotonically for the lifetime of the session;
//! compaction never resets or refunds it.

use std::fmt;
use std::sync::{Arc, Mutex};

use loom_artifacts::{Artifact, BlobStore};
use loom_core::{ArtifactRef, ContentBlock, ErrorKind, LoomError, Usage};
use loom_session::{SubagentNotificationKind, subagent_notification_message};

use crate::contracts::{ChildNotification, ChildNotificationKind};
use crate::definition::SubagentDefinition;
use crate::runtime::SubagentOutcome;

/// Unified default character cap for subagent outputs and notifications
/// injected into parent context across foreground returns, background
/// notifications, mid-run coordinator reports, and failure notices.
pub const DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS: usize = 6_000;

const MIDDLE_OMITTED_MARKER: &str = "\n... [middle omitted] ...\n";
const EARLIER_OMITTED_MARKER: &str = "... [earlier output omitted]\n";
const DIFF_SEPARATOR: &str = "\n\n--- subagent diff ---\n";

/// Host-configurable return/notification character cap and optional blob store
/// for spilling oversized subagent payloads.
///
/// Setting `max_chars` to `0` disables bounding so hosts can replace or disable
/// payload capping without patching harness crates.
#[derive(Clone)]
pub struct ReturnBudget {
    pub max_chars: usize,
    pub blob_store: Option<Arc<dyn BlobStore>>,
}

impl Default for ReturnBudget {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS,
            blob_store: None,
        }
    }
}

impl fmt::Debug for ReturnBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReturnBudget")
            .field("max_chars", &self.max_chars)
            .field("has_blob_store", &self.blob_store.is_some())
            .finish()
    }
}

impl ReturnBudget {
    pub fn new(max_chars: usize) -> Self {
        Self {
            max_chars,
            blob_store: None,
        }
    }

    pub fn unlimited() -> Self {
        Self {
            max_chars: 0,
            blob_store: None,
        }
    }

    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = max_chars;
        self
    }

    pub fn with_blob_store(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.blob_store = Some(store);
        self
    }

    pub fn with_optional_blob_store(mut self, store: Option<Arc<dyn BlobStore>>) -> Self {
        self.blob_store = store;
        self
    }

    /// Narrow this budget by an optional child manifest return cap.
    ///
    /// A child manifest can only tighten the parent's cap, never widen it:
    /// `None` and `Some(0)` keep the parent's cap unchanged, while a positive
    /// cap applies when the parent is unlimited (`0`) or stricter than the
    /// parent's existing `max_chars`.
    pub fn narrowed_by(&self, child_max_chars: Option<usize>) -> Self {
        let mut narrowed = self.clone();
        if let Some(cap) = child_max_chars
            && cap > 0
        {
            narrowed.max_chars = if narrowed.max_chars == 0 {
                cap
            } else {
                narrowed.max_chars.min(cap)
            };
        }
        narrowed
    }
}

/// Result of bounding a subagent payload against a character budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedSubagentPayload {
    pub text: String,
    pub truncated: bool,
    pub original_chars: usize,
    pub artifact: Option<ArtifactRef>,
}

fn take_head_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn take_tail_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    let skip = total - max_chars;
    match text.char_indices().nth(skip) {
        Some((byte_idx, _)) => &text[byte_idx..],
        None => "",
    }
}

/// Prefer starting on a clean line boundary when keeping trailing error context,
/// as long as snapping forward retains at least 75% of the tail window.
fn take_tail_lines(text: &str, max_chars: usize) -> &str {
    let tail = take_tail_chars(text, max_chars);
    if tail.len() == text.len() {
        return tail;
    }
    if let Some(newline) = tail.find('\n')
        && newline < tail.len() / 4
    {
        return &tail[newline + 1..];
    }
    tail
}

async fn spill_payload(
    payload: &str,
    child_session_id: &str,
    source: &str,
    original_chars: usize,
    blob_store: Option<&dyn BlobStore>,
) -> (Option<ArtifactRef>, String) {
    match blob_store {
        Some(store) => {
            let artifact = Artifact {
                tool_call_id: child_session_id.to_string(),
                tool_name: source.to_string(),
                content: vec![ContentBlock::text(payload)],
            };
            match serde_json::to_vec(&artifact) {
                Ok(bytes) => match store.put(bytes).await {
                    Ok(stored) => {
                        let receipt = format!(
                            "\n[subagent output truncated: original {original_chars} chars; full output stored as blob:{} ({} bytes)]",
                            stored.id, stored.bytes
                        );
                        (Some(stored), receipt)
                    }
                    Err(err) => (
                        None,
                        format!(
                            "\n[subagent output truncated: original {original_chars} chars; artifact store error: {err}]"
                        ),
                    ),
                },
                Err(err) => (
                    None,
                    format!(
                        "\n[subagent output truncated: original {original_chars} chars; artifact store error: {err}]"
                    ),
                ),
            }
        }
        None => (
            None,
            format!("\n[subagent output truncated: original {original_chars} chars]"),
        ),
    }
}

fn compact_fallback(
    budget_chars: usize,
    child_session_id: &str,
    is_error: bool,
    artifact: Option<&ArtifactRef>,
    receipt: &str,
) -> String {
    if let Some(stored) = artifact {
        let handle = format!("blob:{}", stored.id);
        let compact = if is_error && !child_session_id.trim().is_empty() {
            format!("child={} {}", child_session_id.trim(), handle)
        } else {
            handle.clone()
        };
        if compact.chars().count() <= budget_chars {
            return compact;
        }
        if handle.chars().count() <= budget_chars {
            return handle;
        }
    }
    take_head_chars(receipt.trim_start_matches('\n'), budget_chars).to_string()
}

fn format_head_tail_preview(payload: &str, preview_budget: usize) -> String {
    if preview_budget == 0 {
        return String::new();
    }
    if payload.chars().count() <= preview_budget {
        return payload.to_string();
    }
    let sep_chars = MIDDLE_OMITTED_MARKER.chars().count();
    if preview_budget <= sep_chars + 16 {
        return take_head_chars(payload, preview_budget).to_string();
    }
    let content_budget = preview_budget - sep_chars;
    let head_budget = (content_budget * 3) / 5;
    let tail_budget = content_budget - head_budget;
    let head = take_head_chars(payload, head_budget);
    let tail = take_tail_chars(payload, tail_budget);
    format!("{head}{MIDDLE_OMITTED_MARKER}{tail}")
}

fn format_error_tail_preview(error_text: &str, preview_budget: usize) -> String {
    if preview_budget == 0 {
        return String::new();
    }
    let marker_chars = EARLIER_OMITTED_MARKER.chars().count();
    if error_text.chars().count() <= preview_budget {
        return error_text.to_string();
    }
    if preview_budget <= marker_chars + 16 {
        return take_tail_chars(error_text, preview_budget).to_string();
    }
    let tail_budget = preview_budget - marker_chars;
    let tail = take_tail_lines(error_text, tail_budget);
    format!("{EARLIER_OMITTED_MARKER}{tail}")
}

/// Bound a subagent output or notification payload to `budget_chars` characters,
/// spilling the full original payload to `blob_store` when provided.
///
/// - Payloads at or below `budget_chars` (or when `budget_chars == 0`) are
///   returned unchanged.
/// - Normal outputs (`is_error == false`) keep a head + tail preview plus the
///   full artifact handle receipt (`blob:<sha256>`).
/// - Failure payloads (`is_error == true`) prioritize trailing root-cause lines
///   plus `child_session_id` and the full artifact handle receipt.
pub async fn bound_subagent_payload(
    payload: &str,
    child_session_id: &str,
    source: &str,
    is_error: bool,
    budget_chars: usize,
    blob_store: Option<&dyn BlobStore>,
) -> BoundedSubagentPayload {
    let original_chars = payload.chars().count();
    if budget_chars == 0 || original_chars <= budget_chars {
        return BoundedSubagentPayload {
            text: payload.to_string(),
            truncated: false,
            original_chars,
            artifact: None,
        };
    }

    let (artifact, receipt) = spill_payload(
        payload,
        child_session_id,
        source,
        original_chars,
        blob_store,
    )
    .await;
    let receipt_chars = receipt.chars().count();

    let text = if is_error {
        let header = if child_session_id.trim().is_empty() {
            String::new()
        } else {
            format!("[subagent failed: child={}]\n", child_session_id.trim())
        };
        let overhead = header.chars().count() + receipt_chars;
        if budget_chars <= overhead {
            compact_fallback(
                budget_chars,
                child_session_id,
                true,
                artifact.as_ref(),
                &receipt,
            )
        } else {
            let preview_budget = budget_chars - overhead;
            let preview = format_error_tail_preview(payload, preview_budget);
            format!("{header}{preview}{receipt}")
        }
    } else if budget_chars <= receipt_chars {
        compact_fallback(
            budget_chars,
            child_session_id,
            false,
            artifact.as_ref(),
            &receipt,
        )
    } else {
        let preview_budget = budget_chars - receipt_chars;
        let preview = format_head_tail_preview(payload, preview_budget);
        format!("{preview}{receipt}")
    };

    BoundedSubagentPayload {
        text,
        truncated: true,
        original_chars,
        artifact,
    }
}

/// Strip a trailing subagent truncation receipt pointing at `blob_id` so
/// re-fitting an already-spilled payload inside a framed envelope never
/// duplicates the receipt.
fn strip_existing_spill_receipt(payload: &str, blob_id: &str) -> String {
    let marker = format!("blob:{blob_id}");
    let mut lines: Vec<&str> = payload.lines().collect();
    lines.retain(|line| {
        !(line.trim_start().starts_with("[subagent output truncated:") && line.contains(&marker))
    });
    lines.join("\n")
}

/// Re-fit a framed/rendered subagent return payload within `budget_chars` when
/// the full original payload has already been spilled to `existing_artifact`.
/// Never performs a second [`BlobStore::put`].
pub fn fit_spilled_subagent_payload(
    payload: &str,
    child_session_id: &str,
    is_error: bool,
    budget_chars: usize,
    existing_artifact: &ArtifactRef,
    original_chars: usize,
) -> BoundedSubagentPayload {
    if budget_chars == 0 || payload.chars().count() <= budget_chars {
        return BoundedSubagentPayload {
            text: payload.to_string(),
            truncated: false,
            original_chars,
            artifact: Some(existing_artifact.clone()),
        };
    }
    let cleaned = strip_existing_spill_receipt(payload, &existing_artifact.id);
    let receipt = format!(
        "\n[subagent output truncated: original {original_chars} chars; full output stored as blob:{} ({} bytes)]",
        existing_artifact.id, existing_artifact.bytes
    );
    let receipt_chars = receipt.chars().count();
    let text = if is_error {
        let header = if child_session_id.trim().is_empty() {
            String::new()
        } else {
            format!("[subagent failed: child={}]\n", child_session_id.trim())
        };
        let overhead = header.chars().count() + receipt_chars;
        if budget_chars <= overhead {
            compact_fallback(
                budget_chars,
                child_session_id,
                true,
                Some(existing_artifact),
                &receipt,
            )
        } else {
            let preview_budget = budget_chars - overhead;
            let preview = format_error_tail_preview(&cleaned, preview_budget);
            format!("{header}{preview}{receipt}")
        }
    } else if budget_chars <= receipt_chars {
        compact_fallback(
            budget_chars,
            child_session_id,
            false,
            Some(existing_artifact),
            &receipt,
        )
    } else {
        let preview_budget = budget_chars - receipt_chars;
        let preview = format_head_tail_preview(&cleaned, preview_budget);
        format!("{preview}{receipt}")
    };
    BoundedSubagentPayload {
        text,
        truncated: true,
        original_chars,
        artifact: Some(existing_artifact.clone()),
    }
}

/// Synchronous wrapper around [`bound_subagent_payload`] for sync notification
/// and event-sink entry points.
pub fn bound_subagent_payload_sync(
    payload: &str,
    child_session_id: &str,
    source: &str,
    is_error: bool,
    budget_chars: usize,
    blob_store: Option<&dyn BlobStore>,
) -> BoundedSubagentPayload {
    futures::executor::block_on(bound_subagent_payload(
        payload,
        child_session_id,
        source,
        is_error,
        budget_chars,
        blob_store,
    ))
}

/// Bound a failure payload paired with an optional `diff_summary`, spilling the
/// full combined text to `blob_store` while guaranteeing that trailing root
/// cause lines of `error_text` (not the trailing diff) are prioritized alongside
/// `child_session_id` and the artifact receipt.
pub async fn bound_failure_with_diff(
    error_text: &str,
    diff_summary: Option<&str>,
    child_session_id: &str,
    source: &str,
    budget_chars: usize,
    blob_store: Option<&dyn BlobStore>,
) -> BoundedSubagentPayload {
    let diff = diff_summary.filter(|diff| !diff.is_empty());
    let Some(diff) = diff else {
        return bound_subagent_payload(
            error_text,
            child_session_id,
            source,
            true,
            budget_chars,
            blob_store,
        )
        .await;
    };

    let full_payload = format!("{error_text}{DIFF_SEPARATOR}{diff}");
    let original_chars = full_payload.chars().count();
    if budget_chars == 0 || original_chars <= budget_chars {
        return BoundedSubagentPayload {
            text: full_payload,
            truncated: false,
            original_chars,
            artifact: None,
        };
    }

    let (artifact, receipt) = spill_payload(
        &full_payload,
        child_session_id,
        source,
        original_chars,
        blob_store,
    )
    .await;
    let header = if child_session_id.trim().is_empty() {
        String::new()
    } else {
        format!("[subagent failed: child={}]\n", child_session_id.trim())
    };
    let overhead = header.chars().count() + receipt.chars().count();
    let text = if budget_chars <= overhead {
        compact_fallback(
            budget_chars,
            child_session_id,
            true,
            artifact.as_ref(),
            &receipt,
        )
    } else {
        let available = budget_chars - overhead;
        let error_chars = error_text.chars().count();
        let diff_sep_chars = DIFF_SEPARATOR.chars().count();
        if error_chars + diff_sep_chars + 64 <= available {
            // Error text fits intact; use remaining space for a bounded diff preview.
            let diff_budget = available - error_chars - diff_sep_chars;
            let diff_preview = format_head_tail_preview(diff, diff_budget);
            format!("{header}{error_text}{DIFF_SEPARATOR}{diff_preview}{receipt}")
        } else {
            // Large error text: dedicate the preview to trailing root-cause lines
            // so a 200K diff never crowds out the error cause.
            let preview = format_error_tail_preview(error_text, available);
            format!("{header}{preview}{receipt}")
        }
    };

    BoundedSubagentPayload {
        text,
        truncated: true,
        original_chars,
        artifact,
    }
}

pub(crate) fn notification_frame_overhead(
    kind: SubagentNotificationKind,
    child_session_id: &str,
    definition: Option<&str>,
) -> usize {
    subagent_notification_message(kind, child_session_id, definition, "")
        .chars()
        .count()
}

pub(crate) fn session_notification_kind(kind: ChildNotificationKind) -> SubagentNotificationKind {
    match kind {
        ChildNotificationKind::Completed => SubagentNotificationKind::Completed,
        ChildNotificationKind::Failed => SubagentNotificationKind::Failed,
        ChildNotificationKind::Stopped => SubagentNotificationKind::Stopped,
        ChildNotificationKind::Message => SubagentNotificationKind::Message,
    }
}

/// Bound a [`ChildNotification`] (combining `diff_summary` when over budget) so
/// its framed parent notification fits within `budget.max_chars` and any
/// oversized original payload is spilled to `budget.blob_store`.
pub fn bound_child_notification(
    mut notification: ChildNotification,
    budget: &ReturnBudget,
) -> ChildNotification {
    if budget.max_chars == 0 {
        return notification;
    }
    let session_kind = session_notification_kind(notification.kind);
    let overhead = notification_frame_overhead(
        session_kind,
        &notification.child_session_id,
        notification.definition.as_deref(),
    );
    let body_budget = if budget.max_chars > overhead {
        budget.max_chars - overhead
    } else {
        budget.max_chars
    };
    let include_diff = matches!(
        notification.kind,
        ChildNotificationKind::Completed | ChildNotificationKind::Failed
    );
    let diff = include_diff
        .then_some(notification.diff_summary.as_deref())
        .flatten()
        .filter(|d| !d.is_empty());
    let combined_chars = notification.text.chars().count()
        + diff.map_or(0, |d| DIFF_SEPARATOR.chars().count() + d.chars().count());
    if combined_chars <= body_budget {
        return notification;
    }

    let bounded = if notification.kind == ChildNotificationKind::Failed {
        futures::executor::block_on(bound_failure_with_diff(
            &notification.text,
            diff,
            &notification.child_session_id,
            "subagent_notification",
            body_budget,
            budget.blob_store.as_deref(),
        ))
    } else {
        let combined = match diff {
            Some(diff) => format!("{}{DIFF_SEPARATOR}{diff}", notification.text),
            None => notification.text.clone(),
        };
        bound_subagent_payload_sync(
            &combined,
            &notification.child_session_id,
            "subagent_notification",
            false,
            body_budget,
            budget.blob_store.as_deref(),
        )
    };
    notification.text = bounded.text;
    if include_diff {
        notification.diff_summary = None;
    }
    notification
}

/// Bound a failure payload (plus optional diff summary) within `budget_chars`
/// preserving trailing root-cause lines ahead of the diff, spilling the full
/// payload to `blob_store` when oversized, and wrapping the result in explicit
/// untrusted provenance framing.
pub async fn bound_untrusted_failure_with_diff(
    error_text: &str,
    diff_summary: Option<&str>,
    child_session_id: &str,
    definition: Option<&str>,
    source: &str,
    budget_chars: usize,
    blob_store: Option<&dyn BlobStore>,
) -> BoundedSubagentPayload {
    let mut envelope = crate::manifest::ChildReturnEnvelope::from_plain_text(child_session_id, "x");
    if let Some(def) = definition {
        envelope = envelope.with_definition(def);
    }
    // Measure overhead with a non-empty 1-char summary so the `## Summary\n`
    // heading inserted for real error text is accounted for accurately.
    let frame_overhead = envelope
        .render_untrusted_markdown()
        .chars()
        .count()
        .saturating_sub(1);
    let inner_budget = if budget_chars == 0 {
        0
    } else {
        budget_chars.saturating_sub(frame_overhead).max(1)
    };
    let mut bounded = bound_failure_with_diff(
        error_text,
        diff_summary,
        child_session_id,
        source,
        inner_budget,
        blob_store,
    )
    .await;
    envelope.summary = bounded.text;
    bounded.text = envelope.render_untrusted_markdown();
    bounded
}

/// Options controlling host-level framing when finalizing a foreground
/// [`SubagentOutcome`] via [`finalize_foreground_outcome`].
#[derive(Clone, Copy)]
pub struct ForegroundEnvelopeOptions<'a> {
    pub definition: &'a SubagentDefinition,
    pub manifest_return_budget: Option<usize>,
    pub source: &'a str,
    /// Optional prefix prepended to `diff_summary` inside `changes_or_outputs`.
    pub diff_prefix: Option<&'a str>,
    /// When true, prepends `subagent session: <child_id>\n` to the framed report.
    pub include_session_header: bool,
}

/// Frame and bound a foreground [`SubagentOutcome`] once against the immediate
/// parent's effective [`ReturnBudget`], avoiding double-spilling when the
/// runtime already spilled the child's raw payload.
///
/// Invokes `on_spilled_blob` with the artifact id whenever an existing or newly
/// spilled blob is attached so non-root parents always receive a handle grant.
pub async fn finalize_foreground_outcome(
    outcome: &mut SubagentOutcome,
    base_budget: ReturnBudget,
    options: ForegroundEnvelopeOptions<'_>,
    on_spilled_blob: impl FnOnce(&str),
) {
    let def_name = {
        let name = options.definition.name.trim();
        (!name.is_empty()).then_some(name)
    };
    let mut envelope = outcome
        .result
        .resolved_envelope(&outcome.child_session_id, def_name);
    if let Some(diff) = outcome
        .result
        .diff_summary
        .as_deref()
        .filter(|d| !d.is_empty())
    {
        let entry = match options.diff_prefix {
            Some(prefix) => format!("{prefix}{diff}"),
            None => diff.to_string(),
        };
        envelope.changes_or_outputs.push(entry);
    }
    let budget = base_budget
        .narrowed_by(options.definition.return_budget)
        .narrowed_by(options.manifest_return_budget);
    let untrusted = envelope.render_untrusted_markdown();
    let rendered = if options.include_session_header {
        format!(
            "subagent session: {}\n{untrusted}",
            outcome.child_session_id
        )
    } else {
        untrusted
    };
    let bounded = if let Some(existing_artifact) = outcome.result.spilled_artifact.clone() {
        let original_chars = outcome
            .result
            .spilled_original_chars
            .unwrap_or_else(|| rendered.chars().count());
        on_spilled_blob(&existing_artifact.id);
        fit_spilled_subagent_payload(
            &rendered,
            &outcome.child_session_id,
            false,
            budget.max_chars,
            &existing_artifact,
            original_chars,
        )
    } else {
        let bounded = bound_subagent_payload(
            &rendered,
            &outcome.child_session_id,
            options.source,
            false,
            budget.max_chars,
            budget.blob_store.as_deref(),
        )
        .await;
        if let Some(artifact) = &bounded.artifact {
            on_spilled_blob(&artifact.id);
            outcome.result.spilled_artifact = Some(artifact.clone());
            outcome.result.spilled_original_chars = Some(bounded.original_chars);
        }
        bounded
    };
    outcome.result.final_text = bounded.text;
    outcome.result.envelope = Some(envelope);
}

/// Default reminder thresholds never fire; pass explicit thresholds to enable
/// `<rollout_budget>` reminders.
const DEFAULT_WEIGHT: f64 = 1.0;

/// Settings for a shared rollout token budget.
#[derive(Debug, Clone, PartialEq)]
pub struct RolloutBudgetConfig {
    /// Weighted token limit for the whole session tree.
    pub limit_tokens: u64,
    /// When true, exhaustion fails the active agent turn with a non-retryable
    /// budget error. When false, usage is recorded and reminders still fire.
    pub enforce_limit: bool,
    /// Reminder thresholds in weighted tokens remaining. Each threshold must be
    /// at least 1 and strictly below `limit_tokens`.
    pub reminder_at_remaining_tokens: Vec<u64>,
    /// Multiplier applied to `Usage::output_tokens`.
    pub sampling_token_weight: f64,
    /// Multiplier applied to non-cached input tokens.
    ///
    /// Loom normalizes all providers to Anthropic-style usage semantics where
    /// `Usage::input_tokens` already excludes cache read and cache creation
    /// tokens, so this weight applies to `input_tokens` directly.
    pub prefill_token_weight: f64,
}

impl RolloutBudgetConfig {
    /// Build an enforced-limit config with weight 1.0 for sampling and prefill
    /// and no reminders.
    pub fn new(limit_tokens: u64, enforce_limit: bool) -> Self {
        Self {
            limit_tokens,
            enforce_limit,
            reminder_at_remaining_tokens: Vec::new(),
            sampling_token_weight: DEFAULT_WEIGHT,
            prefill_token_weight: DEFAULT_WEIGHT,
        }
    }

    /// Set reminder thresholds in weighted tokens remaining.
    pub fn with_reminders(mut self, thresholds: Vec<u64>) -> Self {
        self.reminder_at_remaining_tokens = thresholds;
        self
    }

    /// Set the sampling (output) and prefill (non-cached input) weights.
    pub fn with_weights(mut self, sampling_token_weight: f64, prefill_token_weight: f64) -> Self {
        self.sampling_token_weight = sampling_token_weight;
        self.prefill_token_weight = prefill_token_weight;
        self
    }

    /// Validate all budget invariants fail-closed.
    pub fn validate(&self) -> Result<(), LoomError> {
        if self.limit_tokens == 0 {
            return Err(LoomError::new(
                ErrorKind::Config,
                "rollout budget limit_tokens must be at least 1",
            ));
        }
        for &threshold in &self.reminder_at_remaining_tokens {
            if threshold == 0 {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    "rollout budget reminder threshold must be at least 1",
                ));
            }
            if threshold >= self.limit_tokens {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    "rollout budget reminder threshold must be less than limit_tokens",
                ));
            }
        }
        for (name, weight) in [
            ("sampling_token_weight", self.sampling_token_weight),
            ("prefill_token_weight", self.prefill_token_weight),
        ] {
            if !weight.is_finite() || weight < 0.0 {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    format!("rollout budget {name} must be finite and non-negative"),
                ));
            }
        }
        Ok(())
    }
}

struct BudgetInner {
    config: RolloutBudgetConfig,
    used_weighted_tokens: Mutex<f64>,
}

/// Cloneable handle to a shared rollout token budget.
///
/// Clones share one accumulator. The accumulator is monotonic: there is no
/// refund or reset, including across compaction and new sessions in the same
/// live session runtime.
#[derive(Clone)]
pub struct RolloutBudget {
    inner: Arc<BudgetInner>,
}

impl RolloutBudget {
    /// Validate `config` and return a shared handle.
    pub fn new(config: RolloutBudgetConfig) -> Result<Arc<Self>, LoomError> {
        config.validate()?;
        Ok(Arc::new(Self {
            inner: Arc::new(BudgetInner {
                config,
                used_weighted_tokens: Mutex::new(0.0),
            }),
        }))
    }

    pub fn config(&self) -> &RolloutBudgetConfig {
        &self.inner.config
    }

    /// Weighted cost of a provider response using normalized loom usage.
    ///
    /// `Usage::input_tokens` is already exclusive of cache read and cache
    /// creation tokens, so non-cached input is `usage.input_tokens` directly.
    pub fn weighted_cost(&self, usage: &Usage) -> f64 {
        let sampling = usage.output_tokens as f64 * self.inner.config.sampling_token_weight;
        let prefill = usage.input_tokens as f64 * self.inner.config.prefill_token_weight;
        let total = sampling + prefill;
        if total.is_nan() {
            0.0
        } else {
            total.min(f64::MAX)
        }
    }

    /// Record cost for a provider response. Returns whether the budget is now
    /// exhausted. Provider-supplied `budget_units` take precedence for that
    /// call because they already reflect the provider's own accounting; without
    /// them, fall back to weighted tokens. Invalid provider units are ignored
    /// by [`Self::record_units`], matching its fail-closed behavior.
    pub fn record_usage(&self, usage: &Usage) -> bool {
        match usage.budget_units {
            Some(units) => self.record_units(units),
            None => self.record_units(self.weighted_cost(usage)),
        }
    }

    /// Record provider-supplied budget units, taking precedence for that call.
    /// NaN, infinite, and negative values are ignored so a bad provider value
    /// cannot corrupt the monotonic accumulator. Finite accumulation saturates
    /// at `f64::MAX` so overflow exhausts an enforced budget.
    pub fn record_units(&self, units: f64) -> bool {
        if units.is_finite() && units >= 0.0 {
            let mut guard = self
                .inner
                .used_weighted_tokens
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let next = *guard + units;
            *guard = if next.is_finite() { next } else { f64::MAX };
        }
        self.is_exhausted()
    }

    pub fn used_weighted_tokens(&self) -> f64 {
        *self
            .inner
            .used_weighted_tokens
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Remaining weighted tokens, floored at zero.
    pub fn remaining_tokens(&self) -> f64 {
        (self.inner.config.limit_tokens as f64 - self.used_weighted_tokens()).max(0.0)
    }

    /// True only when the limit is enforced and used tokens reached it.
    pub fn is_exhausted(&self) -> bool {
        self.inner.config.enforce_limit
            && self.used_weighted_tokens() >= self.inner.config.limit_tokens as f64
    }

    /// Error out when the enforced budget is exhausted. The error is
    /// non-retryable and its message contains `"budget exceeded"`.
    pub fn check_exhausted(&self) -> Result<(), LoomError> {
        if !self.is_exhausted() {
            return Ok(());
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "rollout budget exceeded: used {:.1} of {} weighted tokens",
                self.used_weighted_tokens(),
                self.inner.config.limit_tokens
            ),
        )
        .with_retryable(false))
    }

    /// Highest crossed reminder threshold deterministically.
    ///
    /// Among configured thresholds not above the current remaining tokens
    /// (`remaining <= threshold`), returns the smallest one: the tightest
    /// threshold that has been crossed, which changes as remaining tokens drop
    /// through each configured threshold. Returns `None` when no threshold is
    /// crossed or the list is empty. Advisory budgets still compute reminders.
    pub fn reminder_at_remaining(&self) -> Option<u64> {
        let remaining = self.remaining_tokens();
        self.inner
            .config
            .reminder_at_remaining_tokens
            .iter()
            .copied()
            .filter(|&threshold| remaining <= threshold as f64)
            .min()
    }
}
