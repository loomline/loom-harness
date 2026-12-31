//! Execution authority contract for delegated child sessions.
//!
//! [`ChildExecutionSpec`] is derived by host policy from the immediate parent's
//! effective state, the resolved [`SubagentDefinition`], and the caller's
//! [`ChildContextManifest`]. Manifest fields are task data and can never grant
//! services, widen permissions, or raise depth limits.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::{ErrorKind, LoomError, PermissionDecision, PermissionPolicy, PermissionRequest};
use serde::{Deserialize, Serialize};

use crate::budget::ReturnBudget;
use crate::contracts::ChildSessionSpec;
use crate::definition::SubagentDefinition;
use crate::host::SubagentPermissionSnapshot;
use crate::manifest::{ChildContextManifest, ScopedHandlePolicy};

/// Explicit, non-transitive interactive service grants for one immediate child.
///
/// Defaults strictly to deny-all so a child without an explicit broker grant
/// never hangs or inherits ambient approval/UI/input access from its parent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildServiceGrants {
    #[serde(default)]
    pub allow_approval_broker: bool,
    #[serde(default)]
    pub allow_ui_broker: bool,
    #[serde(default)]
    pub allow_user_input: bool,
}

impl ChildServiceGrants {
    pub fn deny_all() -> Self {
        Self::default()
    }

    /// Derive grants for a grandchild session.
    ///
    /// Interactive service grants are strictly non-transitive: every flag is
    /// reset to `false` regardless of what the immediate child was granted.
    pub fn for_grandchild(&self) -> Self {
        Self::deny_all()
    }

    pub fn with_approval_broker(mut self, allow: bool) -> Self {
        self.allow_approval_broker = allow;
        self
    }

    pub fn with_ui_broker(mut self, allow: bool) -> Self {
        self.allow_ui_broker = allow;
        self
    }

    pub fn with_user_input(mut self, allow: bool) -> Self {
        self.allow_user_input = allow;
        self
    }

    pub fn check_approval_broker(&self, child_session_id: &str) -> Result<(), LoomError> {
        if self.allow_approval_broker {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::Permission,
                format!("child session `{child_session_id}` is not granted approval broker access"),
            ))
        }
    }

    pub fn check_ui_broker(&self, child_session_id: &str) -> Result<(), LoomError> {
        if self.allow_ui_broker {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::Permission,
                format!("child session `{child_session_id}` is not granted UI broker access"),
            ))
        }
    }

    pub fn check_user_input(&self, child_session_id: &str) -> Result<(), LoomError> {
        if self.allow_user_input {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::Permission,
                format!("child session `{child_session_id}` is not granted user input access"),
            ))
        }
    }
}

fn sanitize_agent_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' {
            out.push(lower);
        } else if matches!(ch, '-' | ' ' | '.') && !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        "child".to_string()
    } else {
        out
    }
}

/// Build a normalized hierarchical `agent_path` restricted to lowercase ASCII
/// letters, digits, underscores, and slashes (for example `/root/parent/child`).
pub fn build_agent_path(
    parent_path: Option<&str>,
    segment: Option<&str>,
    fallback_id: &str,
) -> String {
    let raw = segment
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback_id);
    let clean = sanitize_agent_segment(raw);
    match parent_path
        .map(str::trim)
        .map(|p| p.trim_matches('/'))
        .filter(|p| !p.is_empty())
    {
        Some(parent) => {
            let parent_clean: Vec<String> = parent
                .split('/')
                .filter(|part| !part.is_empty())
                .map(sanitize_agent_segment)
                .collect();
            format!("/{}/{}", parent_clean.join("/"), clean)
        }
        None => format!("/{clean}"),
    }
}

/// Narrow an optional context token budget monotonically.
///
/// `None` and `Some(0)` leave the parent's ceiling unchanged; positive values
/// can only tighten an existing ceiling, never widen it.
pub fn narrow_context_budget(parent: Option<usize>, child: Option<usize>) -> Option<usize> {
    let parent = parent.filter(|&budget| budget > 0);
    let child = child.filter(|&budget| budget > 0);
    match (parent, child) {
        (Some(p), Some(c)) => Some(p.min(c)),
        (Some(p), None) => Some(p),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

/// Narrow `spec.context_manifest.context_budget` monotonically against
/// `parent_budget`. Creates a manifest with `default_brief` only when a
/// positive effective ceiling needs to be persisted on `spec`.
pub fn narrow_spec_context_budget(
    spec: &mut ChildSessionSpec,
    parent_budget: Option<usize>,
    default_brief: &str,
) -> Option<usize> {
    let requested = spec
        .context_manifest
        .as_ref()
        .and_then(|manifest| manifest.context_budget);
    let effective = narrow_context_budget(parent_budget, requested);
    if effective.is_some() {
        let manifest = spec
            .context_manifest
            .get_or_insert_with(|| ChildContextManifest::new(default_brief));
        manifest.context_budget = effective;
    }
    effective
}

/// Session tree identity and depth bounds for a [`ChildExecutionSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLineage {
    pub child_session_id: String,
    pub parent_session_id: String,
    pub root_session_id: String,
    pub depth: usize,
    pub max_depth: usize,
}

impl ChildLineage {
    pub fn new(
        child_session_id: impl Into<String>,
        parent_session_id: impl Into<String>,
        root_session_id: impl Into<String>,
        depth: usize,
        max_depth: usize,
    ) -> Self {
        Self {
            child_session_id: child_session_id.into(),
            parent_session_id: parent_session_id.into(),
            root_session_id: root_session_id.into(),
            depth,
            max_depth,
        }
    }
}

/// Authority and execution derivation contract for a single child session.
#[derive(Clone)]
pub struct ChildExecutionSpec {
    pub child_session_id: String,
    pub parent_session_id: String,
    pub root_session_id: String,
    pub depth: usize,
    pub max_depth: usize,
    pub agent_path: Option<String>,
    pub workspace_root: Option<PathBuf>,
    pub permission_snapshot: SubagentPermissionSnapshot,
    pub service_grants: ChildServiceGrants,
    pub handle_policy: ScopedHandlePolicy,
    pub context_manifest: ChildContextManifest,
    pub definition: SubagentDefinition,
    pub context_budget: Option<usize>,
    pub return_budget: ReturnBudget,
}

impl ChildExecutionSpec {
    pub fn new(
        lineage: ChildLineage,
        permission_snapshot: SubagentPermissionSnapshot,
        context_manifest: ChildContextManifest,
        definition: SubagentDefinition,
    ) -> Self {
        let workspace_root = permission_snapshot.workspace_root().map(Path::to_path_buf);
        let handle_policy = ScopedHandlePolicy::from_manifest(Some(&context_manifest));
        let context_budget = narrow_context_budget(None, context_manifest.context_budget);
        let return_budget = ReturnBudget::default()
            .narrowed_by(definition.return_budget)
            .narrowed_by(context_manifest.return_budget);
        Self {
            child_session_id: lineage.child_session_id,
            parent_session_id: lineage.parent_session_id,
            root_session_id: lineage.root_session_id,
            depth: lineage.depth,
            max_depth: lineage.max_depth,
            agent_path: None,
            workspace_root,
            permission_snapshot,
            service_grants: ChildServiceGrants::deny_all(),
            handle_policy,
            context_manifest,
            definition,
            context_budget,
            return_budget,
        }
    }

    pub fn with_agent_path(mut self, agent_path: impl Into<String>) -> Self {
        self.agent_path = Some(agent_path.into());
        self
    }

    pub fn with_workspace_root(mut self, workspace_root: Option<PathBuf>) -> Self {
        self.workspace_root = workspace_root;
        self
    }

    pub fn with_service_grants(mut self, grants: ChildServiceGrants) -> Self {
        self.service_grants = grants;
        self
    }

    pub fn with_handle_policy(mut self, policy: ScopedHandlePolicy) -> Self {
        self.handle_policy = policy;
        self
    }

    pub fn with_context_budget(mut self, budget: Option<usize>) -> Self {
        self.context_budget = narrow_context_budget(budget, self.context_manifest.context_budget);
        self
    }

    pub fn with_return_budget(mut self, budget: ReturnBudget) -> Self {
        self.return_budget = budget
            .narrowed_by(self.definition.return_budget)
            .narrowed_by(self.context_manifest.return_budget);
        self
    }

    /// Derive an execution spec for a grandchild session.
    ///
    /// Enforces depth bounds, narrows permission mode, context budget, and
    /// return budget, resets interactive service grants to deny-all via
    /// [`ChildServiceGrants::for_grandchild`], and enforces fail-closed handle
    /// attenuation via [`ScopedHandlePolicy::try_for_grandchild`].
    pub fn derive_grandchild(
        &self,
        grandchild_session_id: impl Into<String>,
        definition: SubagentDefinition,
        manifest: ChildContextManifest,
    ) -> Result<Self, LoomError> {
        let next_depth = self.depth.saturating_add(1);
        if next_depth > self.max_depth {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent depth {next_depth} exceeds max_depth {}",
                    self.max_depth
                ),
            ));
        }
        let grandchild_id = grandchild_session_id.into();
        let narrowed_snapshot = self
            .permission_snapshot
            .narrowed_by_mode(definition.permission_mode.as_ref());
        let handle_policy = self.handle_policy.try_for_grandchild(Some(&manifest))?;
        let context_budget = narrow_context_budget(self.context_budget, manifest.context_budget);
        let return_budget = self
            .return_budget
            .narrowed_by(definition.return_budget)
            .narrowed_by(manifest.return_budget);
        let agent_path = self.agent_path.as_deref().map(|parent_path| {
            let segment = (!definition.name.trim().is_empty()).then_some(definition.name.as_str());
            build_agent_path(Some(parent_path), segment, &grandchild_id)
        });
        Ok(Self {
            child_session_id: grandchild_id,
            parent_session_id: self.child_session_id.clone(),
            root_session_id: self.root_session_id.clone(),
            depth: next_depth,
            max_depth: self.max_depth,
            agent_path,
            workspace_root: self.workspace_root.clone(),
            permission_snapshot: narrowed_snapshot,
            service_grants: self.service_grants.for_grandchild(),
            handle_policy,
            context_manifest: manifest,
            definition,
            context_budget,
            return_budget,
        })
    }

    /// Enforce default-deny approval semantics: when a child has no granted
    /// approval broker, `Ask` becomes a structured `Deny` with an explicit
    /// reason instead of hanging or failing opaquely.
    pub fn resolve_approval_decision(&self, decision: PermissionDecision) -> PermissionDecision {
        enforce_child_broker_grant(
            &self.child_session_id,
            self.service_grants.allow_approval_broker,
            decision,
        )
    }

    /// Build a [`PermissionPolicy`] backed by `self.permission_snapshot` that
    /// enforces default-deny approval broker semantics.
    pub fn permission_policy(&self) -> Arc<dyn PermissionPolicy> {
        Arc::new(ChildBrokerGatedPolicy::new(
            self.child_session_id.clone(),
            self.permission_snapshot.policy(),
            self.service_grants.allow_approval_broker,
        ))
    }
}

/// Convert `PermissionDecision::Ask` into a structured `Deny` when the child
/// session has no granted approval broker.
pub fn enforce_child_broker_grant(
    child_session_id: &str,
    allow_approval_broker: bool,
    decision: PermissionDecision,
) -> PermissionDecision {
    if allow_approval_broker {
        return decision;
    }
    match decision {
        PermissionDecision::Ask { reason, .. } => PermissionDecision::deny(format!(
            "child session `{child_session_id}` has no granted approval broker: {reason}"
        )),
        other => other,
    }
}

/// Generic [`PermissionPolicy`] wrapper converting unresolved `Ask` decisions
/// into structured denials when a child lacks an approval broker grant.
pub struct ChildBrokerGatedPolicy {
    child_session_id: String,
    inner: Arc<dyn PermissionPolicy>,
    allow_approval_broker: bool,
}

impl ChildBrokerGatedPolicy {
    pub fn new(
        child_session_id: impl Into<String>,
        inner: Arc<dyn PermissionPolicy>,
        allow_approval_broker: bool,
    ) -> Self {
        Self {
            child_session_id: child_session_id.into(),
            inner,
            allow_approval_broker,
        }
    }
}

impl PermissionPolicy for ChildBrokerGatedPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        enforce_child_broker_grant(
            &self.child_session_id,
            self.allow_approval_broker,
            self.inner.evaluate(request),
        )
    }
}
