//! Configurable authorization seam for non-tool privileged app-server actions
//! (slash/RPC commands and custom extension RPC methods).

use loom_core::LoomError;
use serde::{Deserialize, Serialize};

/// Category of non-tool privileged action evaluated by [`ActionAuthorizer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivilegedActionKind {
    Command,
    CustomRpc,
}

impl PrivilegedActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::CustomRpc => "custom_rpc",
        }
    }
}

/// Structured description of a non-tool privileged action passed to
/// [`ActionAuthorizer::authorize`] before the handler executes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivilegedAction {
    pub kind: PrivilegedActionKind,
    pub name: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Maximum byte length for redacted action parameter summaries.
pub const MAX_ACTION_SUMMARY_BYTES: usize = 512;

impl PrivilegedAction {
    pub fn command(
        session_id: impl Into<String>,
        name: impl Into<String>,
        arguments: &str,
        origin: impl Into<String>,
    ) -> Self {
        let trimmed = arguments.trim();
        let params_summary = (!trimmed.is_empty()).then(|| summarize_text(trimmed));
        Self {
            kind: PrivilegedActionKind::Command,
            name: name.into(),
            session_id: session_id.into(),
            params_summary,
            origin: Some(origin.into()),
        }
    }

    pub fn custom_rpc(
        session_id: impl Into<String>,
        method: impl Into<String>,
        params: &serde_json::Value,
        origin: Option<String>,
    ) -> Self {
        let params_summary = (!params.is_null()).then(|| {
            let redacted = loom_core::redact_json(params);
            let serialized = serde_json::to_string(&redacted).unwrap_or_default();
            summarize_text(&serialized)
        });
        Self {
            kind: PrivilegedActionKind::CustomRpc,
            name: method.into(),
            session_id: session_id.into(),
            params_summary,
            origin,
        }
    }
}

fn summarize_text(input: &str) -> String {
    let redacted = loom_core::redact_text(input);
    if redacted.len() <= MAX_ACTION_SUMMARY_BYTES {
        return redacted;
    }
    let mut end = MAX_ACTION_SUMMARY_BYTES.saturating_sub(3);
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &redacted[..end])
}

/// Composable policy gate for non-tool privileged commands and custom extension
/// RPCs. Defaults to `None` (pass-through) on [`crate::ServerConfig`] so
/// secondary hosts can enable, replace, or completely disable gating.
pub trait ActionAuthorizer: Send + Sync {
    fn authorize(&self, action: &PrivilegedAction) -> Result<(), LoomError>;
}
