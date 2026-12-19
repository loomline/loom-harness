use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::tool::ToolAnnotations;

/// Permission mode selecting how tool calls are gated. A newtype over `String`
/// rather than an enum so hosts and config files can carry custom mode names
/// without a core release.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PermissionMode(String);

impl PermissionMode {
    pub const DEFAULT: &str = "default";
    pub const ACCEPT_EDITS: &str = "accept-edits";
    pub const BYPASS: &str = "bypass";
    pub const DONT_ASK: &str = "dont-ask";
    pub const BUILTIN_MODES: [&str; 4] = [
        Self::DEFAULT,
        Self::ACCEPT_EDITS,
        Self::BYPASS,
        Self::DONT_ASK,
    ];

    pub fn new(mode: impl Into<String>) -> Self {
        Self(mode.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for PermissionMode {
    fn default() -> Self {
        Self::new(Self::DEFAULT)
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for PermissionMode {
    fn from(mode: &str) -> Self {
        Self::new(mode)
    }
}

impl From<String> for PermissionMode {
    fn from(mode: String) -> Self {
        Self(mode)
    }
}

/// Everything a [`PermissionPolicy`] or [`PermissionBroker`] needs to decide
/// whether one tool call may proceed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub mode: PermissionMode,
    #[serde(default)]
    pub is_read_only: bool,
    #[serde(default)]
    pub annotations: ToolAnnotations,
}

impl PermissionRequest {
    pub fn new(
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        mode: PermissionMode,
        is_read_only: bool,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            arguments,
            mode,
            is_read_only,
            annotations: ToolAnnotations::default(),
        }
    }

    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }
}

/// Outcome of permission evaluation. `Ask` requests approval from a broker;
/// callers without a broker treat it as fail-closed deny.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    Ask { reason: String },
    Deny { reason: String },
}

impl PermissionDecision {
    pub fn allow() -> Self {
        Self::Allow
    }

    pub fn ask(reason: impl Into<String>) -> Self {
        Self::Ask {
            reason: reason.into(),
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self::Deny {
            reason: reason.into(),
        }
    }
}

/// Synchronous gate evaluated in the loop before executing a tool.
pub trait PermissionPolicy: Send + Sync {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision;
}

#[async_trait]
pub trait PermissionBroker: Send + Sync {
    /// Resolve an approval request with a client. A broker returning `Ask` is
    /// treated as a fail-closed deny by callers lacking a client or decision.
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision;
}
