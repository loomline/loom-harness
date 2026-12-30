//! Unified failure dimensions and redacted, bounded failure records shared
//! across `loom-core`, session persistence, runtime context projection, and
//! protocol events.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::observability::redact_text;

/// Maximum Unicode scalar values retained in [`FailureRecord::message`].
pub const MAX_FAILURE_MESSAGE_CHARS: usize = 1000;
/// Maximum Unicode scalar values retained in `hint` fields on [`ToolFailure`]
/// and [`FailureRecord`].
pub const MAX_FAILURE_HINT_CHARS: usize = 240;
/// Maximum Unicode scalar values retained in `code` / `provider_code` fields.
const MAX_FAILURE_CODE_CHARS: usize = 120;
/// Maximum Unicode scalar values retained in `request_id` on [`FailureRecord`].
const MAX_FAILURE_REQUEST_ID_CHARS: usize = 240;

fn default_attempts() -> u32 {
    1
}

/// High-level subsystem that produced a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureOrigin {
    Provider,
    Tool,
    Environment,
    Harness,
    Policy,
    Session,
    Extension,
    Delegation,
    Protocol,
    User,
}

/// How the harness routes a failure before rendering text for the model or
/// host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorDisposition {
    RespondToModel,
    RetryTransient,
    CompactAndRetry,
    AskUser,
    DenyAction,
    AbortTurn,
    HostOnly,
}

/// Whether a tool call may have mutated external state when it failed or was
/// interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffectState {
    NotStarted,
    None,
    Committed,
    Unknown,
}

/// Intended audience for a recorded failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorVisibility {
    Model,
    User,
    Both,
    AuditOnly,
}

/// Structured failure metadata attached to a [`crate::message::ToolResult`] or
/// [`crate::message::ContentBlock::ToolResult`]. Provider wire encoders ignore
/// this field so wire bytes and prefix-cache digests stay invariant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFailure {
    pub origin: FailureOrigin,
    pub kind: ErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<ErrorPhase>,
    pub retryable: bool,
    pub side_effect: SideEffectState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ToolFailure {
    pub fn new(
        origin: FailureOrigin,
        kind: ErrorKind,
        retryable: bool,
        side_effect: SideEffectState,
    ) -> Self {
        Self {
            origin,
            kind,
            phase: None,
            retryable,
            side_effect,
            code: None,
            hint: None,
        }
    }

    /// Build a [`ToolFailure`] from a [`LoomError`], redacting and bounding
    /// any `details.code` and `hint` fields.
    pub fn from_error(
        error: &LoomError,
        origin: FailureOrigin,
        side_effect: SideEffectState,
        hint: Option<&str>,
    ) -> Self {
        let code = error
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map(|value| redact_and_truncate(value, MAX_FAILURE_CODE_CHARS));
        let hint = hint
            .or_else(|| {
                error
                    .details
                    .as_ref()
                    .and_then(|d| d.get("hint"))
                    .and_then(Value::as_str)
            })
            .map(|value| redact_and_truncate(value, MAX_FAILURE_HINT_CHARS));
        Self {
            origin,
            kind: error.kind,
            phase: error.phase,
            retryable: error.retryable,
            side_effect,
            code,
            hint,
        }
    }

    pub fn with_phase(mut self, phase: ErrorPhase) -> Self {
        self.phase = Some(phase);
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(redact_and_truncate(&code.into(), MAX_FAILURE_CODE_CHARS));
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(redact_and_truncate(&hint.into(), MAX_FAILURE_HINT_CHARS));
        self
    }

    pub fn with_side_effect(mut self, side_effect: SideEffectState) -> Self {
        self.side_effect = side_effect;
        self
    }

    pub fn with_origin(mut self, origin: FailureOrigin) -> Self {
        self.origin = origin;
        self
    }
}

/// Redacted, bounded canonical error record for durable logs, recoverable
/// context evidence, and protocol events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    pub origin: FailureOrigin,
    pub kind: ErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<ErrorPhase>,
    pub retryable: bool,
    pub disposition: ErrorDisposition,
    pub side_effect: SideEffectState,
    pub visibility: ErrorVisibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default = "default_attempts")]
    pub attempts: u32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Bounded origin identifier (for example `tool:read`, `ext:acme`,
    /// `provider:openai`) preserved so rehydrated error evidence keeps its
    /// attribution across resume/switch boundaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl FailureRecord {
    /// Construct a redacted, bounded [`FailureRecord`] from a [`LoomError`].
    ///
    /// Secrets are scrubbed before truncation so a credential straddling the
    /// length limit cannot leak a partial prefix.
    pub fn from_error(
        error: &LoomError,
        origin: FailureOrigin,
        disposition: ErrorDisposition,
        side_effect: SideEffectState,
        visibility: ErrorVisibility,
    ) -> Self {
        let code = error
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map(|value| redact_and_truncate(value, MAX_FAILURE_CODE_CHARS));
        let provider_code = error
            .provider_code
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_CODE_CHARS));
        let http_status = error
            .details
            .as_ref()
            .and_then(|d| d.get("http_status"))
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok());
        let request_id = error
            .request_id
            .as_deref()
            .map(|value| redact_and_truncate(value, MAX_FAILURE_REQUEST_ID_CHARS));
        let hint = error
            .details
            .as_ref()
            .and_then(|d| d.get("hint"))
            .and_then(Value::as_str)
            .map(|value| redact_and_truncate(value, MAX_FAILURE_HINT_CHARS));
        Self {
            origin,
            kind: error.kind,
            phase: error.phase,
            retryable: error.retryable,
            disposition,
            side_effect,
            visibility,
            code,
            provider_code,
            http_status,
            retry_after_ms: error.retry_after_ms,
            request_id,
            attempts: error.attempts.unwrap_or(1),
            message: redact_and_truncate(&error.message, MAX_FAILURE_MESSAGE_CHARS),
            hint,
            source: None,
        }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(redact_and_truncate(&code.into(), MAX_FAILURE_CODE_CHARS));
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(redact_and_truncate(&hint.into(), MAX_FAILURE_HINT_CHARS));
        self
    }

    pub fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }
}

/// Scrub inline secrets before truncating to at most `max_chars` Unicode
/// scalar values so truncated errors never leak secret prefixes.
pub(crate) fn redact_and_truncate(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let redacted = redact_text(text);
    if redacted.chars().count() <= max_chars {
        return redacted;
    }
    const SUFFIX: &str = "...";
    if max_chars <= SUFFIX.len() {
        return redacted.chars().take(max_chars).collect();
    }
    let mut out: String = redacted.chars().take(max_chars - SUFFIX.len()).collect();
    out.push_str(SUFFIX);
    out
}
