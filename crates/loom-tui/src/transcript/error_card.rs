//! Structured error card rendering, error remediation hints, tool error tags,
//! and in-place compaction timeline formatting.

use loom_app_client::{CompactionOutcome, CompactionTrigger, ErrorKind, LoomError};
use loom_protocol::FailureRecord;
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_to_width};

use super::cell::{CellKind, NoticeLevel};
use super::render::emit_prefixed;

/// Snake-case classification badge label for an [`ErrorKind`].
pub(crate) fn error_kind_badge(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Auth => "auth",
        ErrorKind::Permission => "permission",
        ErrorKind::InvalidRequest => "invalid_request",
        ErrorKind::NotFound => "not_found",
        ErrorKind::RateLimit => "rate_limit",
        ErrorKind::QuotaExhausted => "quota_exhausted",
        ErrorKind::Upstream => "upstream",
        ErrorKind::Network => "network",
        ErrorKind::Timeout => "timeout",
        ErrorKind::ContextOverflow => "context_overflow",
        ErrorKind::UnsupportedMedia => "unsupported_media",
        ErrorKind::ToolError => "tool_error",
        ErrorKind::ToolTimeout => "tool_timeout",
        ErrorKind::ToolUnavailable => "tool_unavailable",
        ErrorKind::CompactionThrashing => "compaction_thrashing",
        ErrorKind::PolicyUnavailable => "policy_unavailable",
        ErrorKind::ContentFiltered => "content_filtered",
        ErrorKind::ApprovalTimeout => "approval_timeout",
        ErrorKind::UserRejected => "user_rejected",
        ErrorKind::SuspensionExpired => "suspension_expired",
        ErrorKind::BudgetExhausted => "budget_exhausted",
        ErrorKind::Cancelled => "cancelled",
        ErrorKind::Conflict => "conflict",
        ErrorKind::Config => "config",
        ErrorKind::Session => "session",
        ErrorKind::Internal => "internal",
    }
}

/// Domain-agnostic remediation hint derived from an [`ErrorKind`].
pub(crate) fn remediation_for_error_kind(kind: ErrorKind) -> Option<&'static str> {
    match kind {
        ErrorKind::Auth => Some("check credentials or run /setup"),
        ErrorKind::ContextOverflow => Some("run /compact or switch /model"),
        ErrorKind::RateLimit => Some("rate limited — wait or retry"),
        ErrorKind::QuotaExhausted => Some("quota exhausted — check billing or switch /model"),
        ErrorKind::Network | ErrorKind::Upstream | ErrorKind::Timeout => {
            Some("transient failure — retry when ready")
        }
        ErrorKind::UnsupportedMedia => Some("remove unsupported media or switch /model"),
        ErrorKind::Config => Some("check configuration and restart or reload"),
        ErrorKind::CompactionThrashing => Some("start a new session or trim context"),
        _ => None,
    }
}

/// Concise semantic tag displayed on failed tool cells.
pub(crate) fn tool_error_tag(kind: ErrorKind) -> Option<&'static str> {
    match kind {
        ErrorKind::Timeout | ErrorKind::ToolTimeout | ErrorKind::ApprovalTimeout => {
            Some("[timeout]")
        }
        ErrorKind::Permission | ErrorKind::UserRejected | ErrorKind::PolicyUnavailable => {
            Some("[permission denied]")
        }
        ErrorKind::InvalidRequest => Some("[invalid args]"),
        ErrorKind::Internal => Some("[panic]"),
        ErrorKind::ToolUnavailable => Some("[unavailable]"),
        ErrorKind::Cancelled => Some("[cancelled]"),
        _ => None,
    }
}

/// Extract an HTTP status code from `LoomError.details.http_status` when present.
pub(crate) fn extract_http_status(error: &LoomError) -> Option<u16> {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("http_status"))
        .and_then(Value::as_u64)
        .and_then(|code| u16::try_from(code).ok())
}

/// Build a structured [`CellKind::Error`] from a [`LoomError`].
pub(crate) fn error_cell_from_loom_error(error: &LoomError) -> CellKind {
    CellKind::Error {
        message: error.message.clone(),
        kind: Some(error.kind),
        http_status: extract_http_status(error),
        provider_code: error.provider_code.clone(),
        request_id: error.request_id.clone(),
        retryable: error.retryable,
        remediation: remediation_for_error_kind(error.kind).map(str::to_string),
    }
}

/// Build a structured [`CellKind::Error`] from a persisted [`FailureRecord`].
pub(crate) fn error_cell_from_failure_record(record: &FailureRecord) -> CellKind {
    let remediation = record
        .hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| remediation_for_error_kind(record.kind).map(str::to_string));
    CellKind::Error {
        message: record.message.clone(),
        kind: Some(record.kind),
        http_status: record.http_status,
        provider_code: record.provider_code.clone(),
        request_id: record.request_id.clone(),
        retryable: record.retryable,
        remediation,
    }
}

/// Build a plain unstructured [`CellKind::Error`] for local or protocol messages.
pub(crate) fn plain_error_cell(message: String) -> CellKind {
    CellKind::Error {
        message,
        kind: None,
        http_status: None,
        provider_code: None,
        request_id: None,
        retryable: false,
        remediation: None,
    }
}

/// Borrowed fields for rendering a structured error callout.
pub(crate) struct ErrorCard<'a> {
    pub(crate) message: &'a str,
    pub(crate) kind: Option<ErrorKind>,
    pub(crate) http_status: Option<u16>,
    pub(crate) provider_code: Option<&'a str>,
    pub(crate) request_id: Option<&'a str>,
    pub(crate) retryable: bool,
    pub(crate) remediation: Option<&'a str>,
}

/// Render a structured error callout with accent bar, badge, metadata, message,
/// and optional dim remediation line.
pub(crate) fn render_error_card(
    card: ErrorCard<'_>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let ErrorCard {
        message,
        kind,
        http_status,
        provider_code,
        request_id,
        retryable,
        remediation,
    } = card;
    let mut out = Vec::new();
    let accent = theme.error;
    let is_structured = kind.is_some()
        || http_status.is_some()
        || provider_code.is_some()
        || request_id.is_some()
        || remediation.is_some();

    if is_structured {
        let mut header_spans: Vec<Span<'static>> = Vec::new();
        if let Some(kind) = kind {
            header_spans.push(Span::styled(
                format!("[{}]", error_kind_badge(kind)),
                accent,
            ));
        } else {
            header_spans.push(Span::styled("error", accent));
        }
        if let Some(status) = http_status {
            header_spans.push(Span::styled(format!(" · HTTP {status}"), theme.dim));
        }
        if let Some(code) = provider_code.map(str::trim).filter(|c| !c.is_empty()) {
            header_spans.push(Span::styled(
                format!(" · {}", sanitize_text(code)),
                theme.dim,
            ));
        }
        if let Some(req_id) = request_id.map(str::trim).filter(|id| !id.is_empty()) {
            header_spans.push(Span::styled(
                format!(" · {}", sanitize_text(req_id)),
                theme.dim,
            ));
        }
        if retryable {
            header_spans.push(Span::styled(" · retryable", theme.dim));
        }
        out.extend(emit_prefixed(header_spans, "┃ ", "┃ ", accent, width));
    }

    let cleaned = sanitize_text(message);
    if !cleaned.trim().is_empty() || !is_structured {
        out.extend(emit_prefixed(
            vec![Span::styled(cleaned, accent)],
            "┃ ",
            "┃ ",
            accent,
            width,
        ));
    }

    if let Some(hint) = remediation.map(str::trim).filter(|h| !h.is_empty()) {
        out.extend(emit_prefixed(
            vec![Span::styled(
                format!("→ {}", sanitize_text(hint)),
                theme.dim,
            )],
            "┃ ",
            "┃ ",
            accent,
            width,
        ));
    }
    out
}

/// Append a concise semantic error tag to the first line of a failed tool cell,
/// keeping the resulting line within `width`.
pub(crate) fn append_tool_error_tag(
    lines: &mut [Line<'static>],
    is_error: bool,
    error_kind: Option<ErrorKind>,
    theme: &Theme,
    width: usize,
) {
    if !is_error {
        return;
    }
    let Some(tag) = error_kind.and_then(tool_error_tag) else {
        return;
    };
    let Some(first) = lines.first_mut() else {
        return;
    };
    let width = width.max(1);
    let suffix = format!(" {tag}");
    let suffix_w = display_width(&suffix);
    let current_w: usize = first
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    if current_w + suffix_w <= width {
        first.spans.push(Span::styled(suffix, theme.error));
        return;
    }
    if suffix_w >= width {
        // Viewport cannot hold both header and error tag; clamp the existing
        // header to `width` rather than overflowing or erasing the tool name.
        let mut kept = Vec::new();
        let mut used = 0usize;
        for span in first.spans.drain(..) {
            let span_w = display_width(span.content.as_ref());
            if used + span_w <= width {
                used += span_w;
                kept.push(span);
            } else {
                let rem = width.saturating_sub(used);
                if rem > 0 {
                    let piece = truncate_to_width(span.content.as_ref(), rem).to_string();
                    if !piece.is_empty() {
                        kept.push(Span::styled(piece, span.style));
                    }
                }
                break;
            }
        }
        first.spans = kept;
        return;
    }
    let budget = width - suffix_w;
    let mut kept = Vec::new();
    let mut used = 0usize;
    for span in first.spans.drain(..) {
        let span_w = display_width(span.content.as_ref());
        if used + span_w <= budget {
            used += span_w;
            kept.push(span);
        } else {
            let rem = budget.saturating_sub(used);
            if rem > 0 {
                let piece = truncate_to_width(span.content.as_ref(), rem).to_string();
                if !piece.is_empty() {
                    kept.push(Span::styled(piece, span.style));
                }
            }
            break;
        }
    }
    kept.push(Span::styled(suffix, theme.error));
    first.spans = kept;
}

/// Format a compaction timeline start label.
pub(crate) fn format_compaction_start(trigger: &CompactionTrigger) -> String {
    match trigger {
        CompactionTrigger::Manual => "── compacting… ──".to_string(),
        CompactionTrigger::Threshold { estimated_tokens } => {
            format!("── compacting… (auto, est. {estimated_tokens} tokens) ──")
        }
        CompactionTrigger::Overflow { attempt } => {
            format!("── compacting… (overflow #{attempt}) ──")
        }
    }
}

/// Format the final label and severity level for an in-place compaction timeline cell.
pub(crate) fn format_compaction_end(
    trigger: &CompactionTrigger,
    outcome: &CompactionOutcome,
    error: Option<&LoomError>,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
) -> (String, NoticeLevel) {
    let suffix = match trigger {
        CompactionTrigger::Manual => String::new(),
        CompactionTrigger::Threshold { .. } => " (auto)".to_string(),
        CompactionTrigger::Overflow { attempt } => format!(" (overflow #{attempt})"),
    };
    match outcome {
        CompactionOutcome::Compacted => {
            let counts = match (tokens_before, tokens_after) {
                (Some(before), Some(after)) => format!(
                    " ({} → {})",
                    crate::view::format::compact_tokens(before),
                    crate::view::format::compact_tokens(after)
                ),
                (Some(before), None) => {
                    format!(" (from {})", crate::view::format::compact_tokens(before))
                }
                _ => String::new(),
            };
            (format!("── compacted{suffix}{counts} ──"), NoticeLevel::Dim)
        }
        CompactionOutcome::Skipped => (
            format!("── compaction skipped{suffix} ──"),
            NoticeLevel::Dim,
        ),
        CompactionOutcome::Failed => {
            let reason = error
                .as_ref()
                .map_or("unknown error", |err| err.message.as_str());
            (
                format!("── compaction failed{suffix}: {reason} ──"),
                NoticeLevel::Error,
            )
        }
    }
}
