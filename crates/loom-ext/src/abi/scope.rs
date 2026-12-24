//! Execution scopes, capability token validation, and fail-closed scope policies.
//!
//! Application-specific modes or flags never live on [`AbiExecutionScope`];
//! hosts carry them in `host_metadata` under host-chosen keys.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use loom_core::{ErrorKind, ExecutionRef, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Opaque per-call lease token binding an extension callback back to the host's
/// authoritative execution identity and generation.
///
/// `Debug` intentionally redacts the inner token so leases never leak into logs
/// or tracing spans.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallLease(String);

impl CallLease {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CallLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallLease(\"<redacted>\")")
    }
}

/// Authoritative identity claims associated with a [`CallLease`] inside the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallLeaseClaims {
    pub extension_id: String,
    pub generation: u64,
    pub session_id: String,
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub scope: AbiExecutionScope,
}

/// Explicit per-call execution view handed across adapter boundaries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiExecutionView {
    pub execution: ExecutionRef,
    pub scope: AbiExecutionScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
}

impl AbiExecutionView {
    pub fn new(execution: ExecutionRef, scope: AbiExecutionScope) -> Self {
        Self {
            execution,
            scope,
            remaining_timeout_ms: None,
            call_lease: None,
        }
    }

    pub fn with_remaining_timeout_ms(mut self, timeout_ms: Option<u64>) -> Self {
        self.remaining_timeout_ms = timeout_ms;
        self
    }

    pub fn with_call_lease(mut self, lease: Option<CallLease>) -> Self {
        self.call_lease = lease;
        self
    }
}

/// Capabilities denied by default for subagent scopes.
const SUBAGENT_DEFAULT_DENY: &[&str] = &[
    "session:control",
    "session:handoff",
    "timer:schedule",
    "turn:request",
    "ui:request",
    "ui:descriptor",
    "ui:resource",
];

/// Validates a `category:value` capability token.
pub fn validate_capability_token(token: &str) -> Result<(), LoomError> {
    let invalid = || {
        LoomError::new(
            ErrorKind::Config,
            format!(
                "invalid capability token `{token}`: expected `category:value` with non-empty category and value"
            ),
        )
    };
    let Some((category, value)) = token.split_once(':') else {
        return Err(invalid());
    };
    if category.is_empty()
        || value.is_empty()
        || token.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }
    Ok(())
}

/// Kind of agent executing an extension callback or service invocation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    #[default]
    Root,
    Subagent,
    Custom(String),
}

/// Counts of background extension work active or queued for a scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundWorkSummary {
    pub active: usize,
    pub queued: usize,
}

/// Runtime identity and isolation boundary carried into every extension call.
///
/// Generic identity fields live here; application-specific state belongs in
/// [`AbiExecutionScope::host_metadata`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiExecutionScope {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub agent_kind: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default)]
    pub background_work: BackgroundWorkSummary,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_metadata: BTreeMap<String, Value>,
}

impl AbiExecutionScope {
    /// Builds a root execution scope for `session_id`.
    pub fn root(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            parent_session_id: None,
            agent_kind: AgentKind::Root,
            agent_id: None,
            workspace: None,
            model: None,
            trigger: None,
            background_work: BackgroundWorkSummary::default(),
            host_metadata: BTreeMap::new(),
        }
    }

    /// Derives a child subagent scope from `parent`.
    ///
    /// Inherits `workspace` by default so callers can override it for isolated
    /// worktrees; starts with empty `host_metadata` so root-only flags do not
    /// leak implicitly into children.
    pub fn child(parent: &Self, child_session_id: impl Into<String>) -> Self {
        Self {
            session_id: child_session_id.into(),
            parent_session_id: Some(parent.session_id.clone()),
            agent_kind: AgentKind::Subagent,
            agent_id: None,
            workspace: parent.workspace.clone(),
            model: None,
            trigger: None,
            background_work: BackgroundWorkSummary::default(),
            host_metadata: BTreeMap::new(),
        }
    }

    pub fn with_workspace(mut self, workspace: PathBuf) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub fn with_agent_kind(mut self, agent_kind: AgentKind) -> Self {
        self.agent_kind = agent_kind;
        self
    }

    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_trigger(mut self, trigger: impl Into<String>) -> Self {
        self.trigger = Some(trigger.into());
        self
    }

    pub fn with_background_work(mut self, background_work: BackgroundWorkSummary) -> Self {
        self.background_work = background_work;
        self
    }

    pub fn with_host_metadata(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.host_metadata.insert(key.into(), value.into());
        self
    }

    pub fn is_root(&self) -> bool {
        matches!(self.agent_kind, AgentKind::Root)
    }

    pub fn is_subagent(&self) -> bool {
        matches!(self.agent_kind, AgentKind::Subagent)
    }

    pub fn host_value(&self, key: &str) -> Option<&Value> {
        self.host_metadata.get(key)
    }

    pub fn host_str(&self, key: &str) -> Option<&str> {
        self.host_value(key).and_then(Value::as_str)
    }

    pub fn host_bool(&self, key: &str) -> Option<bool> {
        self.host_value(key).and_then(Value::as_bool)
    }
}

/// Per-scope capability allowlist/denylist.
///
/// Evaluation is fail-closed: malformed tokens are denied, `denylist` always
/// overrides `allowlist`, and `Some(allowlist)` denies anything not explicitly
/// listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub denylist: BTreeSet<String>,
}

impl ScopePolicy {
    /// Unrestricted policy for root sessions.
    pub fn root_unrestricted() -> Self {
        Self {
            allowlist: None,
            denylist: BTreeSet::new(),
        }
    }

    /// Default narrowed policy for subagent scopes.
    ///
    /// Fails closed on session control, turn requests, and UI mutations.
    pub fn subagent_default() -> Self {
        let denylist = SUBAGENT_DEFAULT_DENY
            .iter()
            .map(|token| (*token).to_string())
            .collect();
        Self {
            allowlist: None,
            denylist,
        }
    }

    /// Builds a policy allowing only the specified capability tokens.
    pub fn with_allowlist<I, S>(tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowlist: Some(tokens.into_iter().map(Into::into).collect()),
            denylist: BTreeSet::new(),
        }
    }

    pub fn deny(mut self, token: impl Into<String>) -> Self {
        self.denylist.insert(token.into());
        self
    }

    pub fn allow(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.denylist.remove(&token);
        if let Some(allowlist) = &mut self.allowlist {
            allowlist.insert(token);
        }
        self
    }

    /// Returns whether `capability` is allowed under this policy.
    pub fn is_allowed(&self, capability: &str) -> bool {
        if validate_capability_token(capability).is_err() {
            return false;
        }
        if self.denylist.contains(capability) {
            return false;
        }
        match &self.allowlist {
            Some(allowlist) => allowlist.contains(capability),
            None => true,
        }
    }

    /// Checks `capability`, returning a permission error when denied.
    pub fn check(&self, capability: &str) -> Result<(), LoomError> {
        if self.is_allowed(capability) {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::Permission,
                format!("scope denies capability `{capability}`"),
            ))
        }
    }
}
