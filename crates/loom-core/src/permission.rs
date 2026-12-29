use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::execution::{ExecutionFrame, ExecutionRef, canonical_arguments_digest};
use crate::tool::{ToolAnnotations, ToolOrigin};

/// Permission mode selecting how tool calls are gated. A newtype over `String`
/// rather than an enum so hosts and config files can carry custom mode names
/// without a core release.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PermissionMode(String);

impl PermissionMode {
    pub const DEFAULT: &str = "default";
    pub const ACCEPT_EDITS: &str = "accept-edits";
    pub const GUARDED: &str = "guarded";
    pub const BYPASS: &str = "bypass";
    pub const DONT_ASK: &str = "dont-ask";
    pub const BUILTIN_MODES: [&str; 5] = [
        Self::DEFAULT,
        Self::ACCEPT_EDITS,
        Self::GUARDED,
        Self::DONT_ASK,
        Self::BYPASS,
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

/// Controls whether an approval request can be satisfied by or create a
/// reusable grant. `UserOnce` requires direct human confirmation for a single
/// call only and must not be bypassed by cached or persistent allow rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[default]
    Standard,
    UserOnce,
}

impl ApprovalMode {
    pub fn is_standard(&self) -> bool {
        matches!(self, Self::Standard)
    }

    pub fn is_user_once(&self) -> bool {
        matches!(self, Self::UserOnce)
    }
}

/// Structured, host-computed reason explaining why a call requires approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalReason {
    PolicyRule { rule_id: String, source: String },
    PolicyMessage { detail: String },
    DangerousCommand { detail: String },
    WorkdirOutsideWorkspace { workdir: String },
    ProtectedPath { path: String },
    HookAsk { source: String },
    ToolRequested,
    HostPolicy,
}

/// Scope of an approval or denial grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GrantScope {
    Once,
    Session { key: String },
    RuleAmendment { rule: String },
    Persistent { rule: String, destination: String },
    Deny { rule: Option<String> },
}

/// Authority that produced an approval or denial decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    Policy,
    Hook,
    User,
    Config,
    Host,
}

/// Structured outcome of resolving a confirmation suspension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConfirmationOutcome {
    Approved {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<String>,
        scope: GrantScope,
    },
    Denied {
        reason: String,
    },
    Cancelled,
    TimedOut,
    Deferred,
}

/// Metadata-only audit event recording an approval decision and its context.
/// Raw secrets and full argument payloads are deliberately excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalAuditEvent {
    pub execution: ExecutionRef,
    pub frame: ExecutionFrame,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ToolOrigin>,
    pub argument_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ApprovalReason>,
    pub decision: PermissionDecision,
    pub decision_source: DecisionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<GrantScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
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
    #[serde(default)]
    pub execution: ExecutionRef,
    #[serde(default)]
    pub operation_id: String,
    #[serde(default)]
    pub argument_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ToolOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ApprovalReason>,
    #[serde(default, skip_serializing_if = "ApprovalMode::is_standard")]
    pub approval_mode: ApprovalMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_scope_label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_fingerprint: Option<String>,
}

impl PermissionRequest {
    pub fn new(
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        mode: PermissionMode,
        is_read_only: bool,
    ) -> Self {
        let argument_digest = canonical_arguments_digest(&arguments);
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            arguments,
            mode,
            is_read_only,
            annotations: ToolAnnotations::default(),
            execution: ExecutionRef::default(),
            operation_id: String::new(),
            argument_digest,
            origin: None,
            extension_generation: None,
            reason: None,
            approval_mode: ApprovalMode::Standard,
            execution_scope: None,
            execution_scope_label: None,
            suggestions: Vec::new(),
            policy_fingerprint: None,
        }
    }

    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }

    pub fn with_execution(mut self, execution: ExecutionRef) -> Self {
        if let Some(op_id) = &execution.operation_id {
            self.operation_id = op_id.clone();
        }
        self.execution = execution;
        self
    }

    pub fn with_origin(mut self, origin: ToolOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn with_extension_generation(mut self, generation: u64) -> Self {
        self.extension_generation = Some(generation);
        self
    }

    pub fn with_reason(mut self, reason: ApprovalReason) -> Self {
        self.reason = Some(reason);
        self
    }

    pub fn with_approval_mode(mut self, approval_mode: ApprovalMode) -> Self {
        self.approval_mode = approval_mode;
        self
    }

    pub fn with_execution_scope(mut self, scope: impl Into<String>, label: Option<String>) -> Self {
        self.execution_scope = Some(scope.into());
        self.execution_scope_label = label;
        self
    }

    pub fn with_execution_scope_label(mut self, label: impl Into<String>) -> Self {
        self.execution_scope_label = Some(label.into());
        self
    }

    pub fn with_suggestions(mut self, suggestions: Vec<String>) -> Self {
        self.suggestions = suggestions;
        self
    }

    pub fn with_policy_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.policy_fingerprint = Some(fingerprint.into());
        self
    }
}

/// Outcome of permission evaluation. `Ask` requests approval from a broker;
/// callers without a broker treat it as fail-closed deny.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    Ask {
        reason: String,
        #[serde(default, skip_serializing_if = "ApprovalMode::is_standard")]
        approval_mode: ApprovalMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_scope_label: Option<String>,
    },
    Deny {
        reason: String,
    },
    /// Explicit user rejection of an approval or confirmation request.
    UserRejected {
        reason: String,
    },
    /// Approval deadline elapsed before a response arrived.
    TimedOut {
        reason: String,
    },
}

impl PermissionDecision {
    pub fn allow() -> Self {
        Self::Allow
    }

    pub fn ask(reason: impl Into<String>) -> Self {
        Self::ask_with_mode(reason, ApprovalMode::Standard)
    }

    pub fn ask_user_once(reason: impl Into<String>) -> Self {
        Self::ask_with_mode(reason, ApprovalMode::UserOnce)
    }

    pub fn ask_with_mode(reason: impl Into<String>, approval_mode: ApprovalMode) -> Self {
        Self::Ask {
            reason: reason.into(),
            approval_mode,
            execution_scope: None,
            execution_scope_label: None,
        }
    }

    pub fn with_approval_mode(mut self, mode: ApprovalMode) -> Self {
        if let Self::Ask { approval_mode, .. } = &mut self {
            *approval_mode = mode;
        }
        self
    }

    pub fn with_execution_scope(mut self, scope: Option<String>, label: Option<String>) -> Self {
        if let Self::Ask {
            execution_scope,
            execution_scope_label,
            ..
        } = &mut self
        {
            *execution_scope = scope;
            *execution_scope_label = label;
        }
        self
    }

    pub fn approval_mode(&self) -> Option<ApprovalMode> {
        match self {
            Self::Ask { approval_mode, .. } => Some(*approval_mode),
            _ => None,
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self::Deny {
            reason: reason.into(),
        }
    }

    pub fn user_rejected(reason: impl Into<String>) -> Self {
        Self::UserRejected {
            reason: reason.into(),
        }
    }

    pub fn timed_out(reason: impl Into<String>) -> Self {
        Self::TimedOut {
            reason: reason.into(),
        }
    }

    /// True for any non-executing denial variant (`Deny`, `UserRejected`, or `TimedOut`).
    pub fn is_denied(&self) -> bool {
        matches!(
            self,
            Self::Deny { .. } | Self::UserRejected { .. } | Self::TimedOut { .. }
        )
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
