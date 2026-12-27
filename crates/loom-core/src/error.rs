use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Provider error substrings that indicate the request exceeded the model's
/// context window. Kept lowercase because matching is case-insensitive.
const CONTEXT_OVERFLOW_INDICATORS: &[&str] = &[
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "context window",
    "too many tokens",
    "prompt is too long",
    "input length and `max_tokens` exceed context limit",
    "request too large",
    "request_too_large",
    "exceeds the maximum size",
    "reduce the length of the messages",
    "maximum prompt length",
    "prompt exceeds max length",
    "decoded body exceeds",
    "exceeds the context window",
    "input is too long for requested model",
    "exceeds the maximum allowed input length",
    "context window exceeds limit",
    "exceeded model token limit",
];

/// Machine-readable classification of a [`LoomError`]. Serialized in
/// snake_case so protocol consumers can branch without parsing messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Auth,
    Permission,
    InvalidRequest,
    NotFound,
    RateLimit,
    QuotaExhausted,
    Upstream,
    Network,
    Timeout,
    ContextOverflow,
    UnsupportedMedia,
    ToolError,
    ToolTimeout,
    ToolUnavailable,
    CompactionThrashing,
    PolicyUnavailable,
    ContentFiltered,
    ApprovalTimeout,
    UserRejected,
    SuspensionExpired,
    BudgetExhausted,
    Cancelled,
    Conflict,
    Config,
    Session,
    Internal,
}

impl ErrorKind {
    /// Default retryability for errors classified under this kind. Timeouts
    /// and transport hiccups are transient; auth, permission, quota, and
    /// config failures are not.
    pub fn default_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimit | Self::Upstream | Self::Network | Self::Timeout
        )
    }
}

/// Where in the harness pipeline the failure originated. Optional because
/// provider-supplied errors arrive before a phase is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorPhase {
    Setup,
    Transport,
    Stream,
    Tool,
    Hook,
    Middleware,
    Compaction,
    Policy,
    Budget,
    Session,
    Protocol,
    Unknown,
}

/// Structured harness error shared by providers, tools, sessions, and the
/// protocol layer.
///
/// `Display` renders only `message` so truncated tool output and logs stay
/// free of duplicated prefixes; the classification lives in `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Error)]
#[error("{message}")]
pub struct LoomError {
    pub kind: ErrorKind,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<ErrorPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

/// Alias used by protocol and event consumers that only observe classified
/// errors on the wire.
pub type ErrorInfo = LoomError;

impl LoomError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable: kind.default_retryable(),
            retry_after_ms: None,
            provider_code: None,
            request_id: None,
            attempts: None,
            phase: None,
            details: None,
        }
    }

    pub fn provider(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Upstream, msg)
    }

    pub fn tool(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::ToolError, msg)
    }

    pub fn session(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Session, msg)
    }

    pub fn config(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, msg)
    }

    pub fn context_overflow(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::ContextOverflow, msg)
    }

    pub fn cancel() -> Self {
        Self::new(ErrorKind::Cancelled, "cancelled").with_retryable(false)
    }

    pub fn state_conflict(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, msg)
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "state_conflict" }))
    }

    pub fn context_lease_expired(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Permission, msg)
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "context_lease_expired" }))
    }

    pub fn deadline_exceeded(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Timeout, msg)
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "deadline_exceeded" }))
    }

    pub fn session_active(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, msg)
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "session_active" }))
    }

    pub fn writer_fenced(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, msg)
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "writer_fenced" }))
    }

    pub fn stale_revision(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, msg)
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "stale_revision" }))
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    pub fn with_provider_code(mut self, code: impl Into<String>) -> Self {
        self.provider_code = Some(code.into());
        self
    }

    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    pub fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = Some(attempts);
        self
    }

    pub fn with_phase(mut self, phase: ErrorPhase) -> Self {
        self.phase = Some(phase);
        self
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// True for an explicit overflow kind or a provider-side message carrying
    /// a known overflow indicator; providers report this condition in ad-hoc
    /// error strings rather than a structured code.
    pub fn is_context_overflow(&self) -> bool {
        match self.kind {
            ErrorKind::ContextOverflow => true,
            ErrorKind::Upstream | ErrorKind::InvalidRequest | ErrorKind::Internal => {
                let lowered = self.message.to_lowercase();
                CONTEXT_OVERFLOW_INDICATORS
                    .iter()
                    .any(|indicator| lowered.contains(indicator))
            }
            _ => false,
        }
    }
}
