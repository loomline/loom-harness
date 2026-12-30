//! Sanitization and formatting helpers for structured failure metadata
//! exposed across the ACP adapter boundary.

use loom_core::{ErrorVisibility, FailureRecord, ToolFailure, redact_text};

const MAX_FAILURE_MESSAGE_CHARS: usize = 512;
const MAX_FAILURE_HINT_CHARS: usize = 240;
const MAX_FAILURE_CODE_CHARS: usize = 120;
const MAX_FAILURE_REQUEST_ID_CHARS: usize = 240;

fn redact_and_truncate(text: &str, max_chars: usize) -> String {
    let redacted = redact_text(text);
    if redacted.chars().count() <= max_chars {
        redacted
    } else {
        redacted.chars().take(max_chars).collect()
    }
}

/// Re-redact and bound [`ToolFailure`] metadata before placing it on ACP
/// `raw_output` payloads so no credentials escape even from unredacted inputs.
pub(crate) fn sanitize_tool_failure(failure: &ToolFailure) -> ToolFailure {
    ToolFailure {
        origin: failure.origin,
        kind: failure.kind,
        phase: failure.phase,
        retryable: failure.retryable,
        side_effect: failure.side_effect,
        code: failure
            .code
            .as_deref()
            .map(|code| redact_and_truncate(code, MAX_FAILURE_CODE_CHARS)),
        hint: failure
            .hint
            .as_deref()
            .map(|hint| redact_and_truncate(hint, MAX_FAILURE_HINT_CHARS)),
    }
}

/// Re-redact and bound a [`FailureRecord`] for client-facing ACP updates.
/// `AuditOnly` records are suppressed so internal host details never leak.
pub(crate) fn sanitize_failure_record(record: &FailureRecord) -> Option<FailureRecord> {
    if record.visibility == ErrorVisibility::AuditOnly {
        return None;
    }
    Some(FailureRecord {
        origin: record.origin,
        kind: record.kind,
        phase: record.phase,
        retryable: record.retryable,
        disposition: record.disposition,
        side_effect: record.side_effect,
        visibility: record.visibility,
        code: record
            .code
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_CODE_CHARS)),
        provider_code: record
            .provider_code
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_CODE_CHARS)),
        http_status: record.http_status,
        retry_after_ms: record.retry_after_ms,
        request_id: record
            .request_id
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_REQUEST_ID_CHARS)),
        attempts: record.attempts,
        message: redact_and_truncate(&record.message, MAX_FAILURE_MESSAGE_CHARS),
        hint: record
            .hint
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_HINT_CHARS)),
        source: record
            .source
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_CODE_CHARS)),
    })
}

/// Render a sanitized [`FailureRecord`] as concise human-readable error text.
pub(crate) fn format_failure_record_message(record: &FailureRecord) -> String {
    let mut text = format!("error: {}", record.message);
    if let Some(code) = record.code.as_deref().filter(|s| !s.is_empty()) {
        text.push_str(&format!(" [{code}]"));
    }
    if let Some(hint) = record.hint.as_deref().filter(|s| !s.is_empty()) {
        text.push_str(&format!(" (hint: {hint})"));
    }
    text
}
