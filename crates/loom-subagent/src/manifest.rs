//! Structured parent-to-child context manifests, return envelopes, and scoped
//! handle/blob isolation for subagents.
//!
//! Subagents run in fresh sessions (`ChildSessionMode::Fresh`) and never inherit
//! the parent's transcript or arbitrary parent artifacts. Parents authorize
//! specific [`ContextHandleRef`] handles via [`ChildContextManifest::context_refs`],
//! and hosts enforce that allowlist fail-closed through [`ScopedHandlePolicy`]
//! and [`ScopedBlobStore`].

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::{BlobStore, ContextHandleRef, normalize_blob_id};
use loom_core::{ArtifactRef, ErrorKind, LoomError};
use serde::{Deserialize, Serialize};

fn normalize_handle(handle: ContextHandleRef) -> ContextHandleRef {
    match handle {
        ContextHandleRef::Blob(id) => {
            let normalized =
                normalize_blob_id(&id).unwrap_or_else(|_| id.trim().to_ascii_lowercase());
            ContextHandleRef::Blob(normalized)
        }
        ContextHandleRef::SessionEntry(id) => ContextHandleRef::SessionEntry(id.trim().to_string()),
    }
}

fn push_bullet_section(sections: &mut Vec<String>, heading: &str, items: &[String]) {
    let lines: Vec<String> = items
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .map(|item| format!("- {item}"))
        .collect();
    if !lines.is_empty() {
        sections.push(format!("## {heading}\n{}", lines.join("\n")));
    }
}

/// Parent-to-child handoff manifest describing a bounded task, authorized
/// context handles, constraints, completion criteria, and optional budgets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildContextManifest {
    #[serde(default)]
    pub task_brief: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_refs: Vec<ContextHandleRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completion_criteria: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_budget: Option<usize>,
}

impl ChildContextManifest {
    pub fn new(task_brief: impl Into<String>) -> Self {
        Self {
            task_brief: task_brief.into(),
            ..Self::default()
        }
    }

    pub fn with_context_refs(mut self, refs: impl IntoIterator<Item = ContextHandleRef>) -> Self {
        self.context_refs = refs.into_iter().map(normalize_handle).collect();
        self
    }

    pub fn with_context_ref(mut self, handle: ContextHandleRef) -> Self {
        self.context_refs.push(normalize_handle(handle));
        self
    }

    pub fn with_constraints(
        mut self,
        constraints: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.constraints = constraints.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_constraint(mut self, constraint: impl Into<String>) -> Self {
        self.constraints.push(constraint.into());
        self
    }

    pub fn with_completion_criteria(
        mut self,
        criteria: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.completion_criteria = criteria.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_completion_criterion(mut self, criterion: impl Into<String>) -> Self {
        self.completion_criteria.push(criterion.into());
        self
    }

    pub fn with_return_contract(mut self, contract: impl Into<String>) -> Self {
        self.return_contract = Some(contract.into());
        self
    }

    pub fn with_context_budget(mut self, budget: usize) -> Self {
        self.context_budget = Some(budget);
        self
    }

    pub fn with_return_budget(mut self, budget: usize) -> Self {
        self.return_budget = Some(budget);
        self
    }

    /// Render the manifest into a deterministic prompt containing the task
    /// brief, canonical authorized handles (`blob:` / `entry:`), constraints,
    /// completion criteria, and return contract.
    pub fn render_prompt(&self) -> String {
        let mut sections = Vec::new();
        let brief = self.task_brief.trim();
        if !brief.is_empty() {
            sections.push(brief.to_string());
        }
        if !self.context_refs.is_empty() {
            let handles: Vec<String> = self
                .context_refs
                .iter()
                .cloned()
                .map(|handle| normalize_handle(handle).canonical())
                .collect();
            push_bullet_section(&mut sections, "Authorized Context Handles", &handles);
        }
        push_bullet_section(&mut sections, "Constraints", &self.constraints);
        push_bullet_section(
            &mut sections,
            "Completion Criteria",
            &self.completion_criteria,
        );
        if let Some(contract) = self
            .return_contract
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            sections.push(format!("## Return Contract\n{contract}"));
        }
        sections.join("\n\n")
    }
}

/// Structured child-to-parent return envelope for bounded handoffs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildReturnEnvelope {
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes_or_outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_issues: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_recommendation: Option<String>,
    #[serde(default)]
    pub child_session_id: String,
}

impl ChildReturnEnvelope {
    pub fn new(child_session_id: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            child_session_id: child_session_id.into(),
            ..Self::default()
        }
    }

    pub fn with_key_findings(
        mut self,
        findings: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.key_findings = findings.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_changes_or_outputs(
        mut self,
        outputs: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.changes_or_outputs = outputs.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_evidence_refs(mut self, refs: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.evidence_refs = refs.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_open_issues(mut self, issues: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.open_issues = issues.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_next_recommendation(mut self, recommendation: impl Into<String>) -> Self {
        self.next_recommendation = Some(recommendation.into());
        self
    }

    /// Render the structured envelope into concise markdown suitable for
    /// parent context injection.
    pub fn render_markdown(&self) -> String {
        let mut sections = Vec::new();
        let summary = self.summary.trim();
        if !summary.is_empty() {
            sections.push(format!("## Summary\n{summary}"));
        }
        push_bullet_section(&mut sections, "Key Findings", &self.key_findings);
        push_bullet_section(&mut sections, "Changes & Outputs", &self.changes_or_outputs);
        push_bullet_section(&mut sections, "Evidence", &self.evidence_refs);
        push_bullet_section(&mut sections, "Open Issues", &self.open_issues);
        if let Some(recommendation) = self
            .next_recommendation
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            sections.push(format!("## Next Recommendation\n{recommendation}"));
        }
        let child_id = self.child_session_id.trim();
        if !child_id.is_empty() {
            sections.push(format!("subagent session: {child_id}"));
        }
        sections.join("\n\n")
    }
}

/// Thread-safe handle allowlist enforced for a child session.
///
/// Seeded solely from [`ChildContextManifest::context_refs`], then extended
/// dynamically with handles created by the child itself (e.g. via
/// [`ScopedBlobStore::put`] or child session appends).
#[derive(Clone, Default)]
pub struct ScopedHandlePolicy {
    allowed: Arc<Mutex<HashSet<ContextHandleRef>>>,
}

impl fmt::Debug for ScopedHandlePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        f.debug_struct("ScopedHandlePolicy")
            .field("allowed_count", &count)
            .finish()
    }
}

impl ScopedHandlePolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed the allowlist exclusively from `manifest.context_refs`.
    pub fn from_manifest(manifest: Option<&ChildContextManifest>) -> Self {
        let mut allowed = HashSet::new();
        if let Some(manifest) = manifest {
            for handle in &manifest.context_refs {
                allowed.insert(normalize_handle(handle.clone()));
            }
        }
        Self {
            allowed: Arc::new(Mutex::new(allowed)),
        }
    }

    /// Record a handle created by or explicitly authorized for the child.
    pub fn allow_handle(&self, handle: ContextHandleRef) {
        self.allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(normalize_handle(handle));
    }

    /// Record multiple handles at once.
    pub fn allow_handles(&self, handles: impl IntoIterator<Item = ContextHandleRef>) {
        let mut guard = self
            .allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for handle in handles {
            guard.insert(normalize_handle(handle));
        }
    }

    /// Returns `true` only when `handle` is explicitly in the allowlist.
    pub fn is_allowed(&self, handle: &ContextHandleRef) -> bool {
        let normalized = normalize_handle(handle.clone());
        self.allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&normalized)
    }

    /// Convert into a predicate compatible with
    /// `loom_runtime::ContextToolsConfig::with_handle_access_policy`.
    pub fn as_access_policy(&self) -> Arc<dyn Fn(&ContextHandleRef) -> bool + Send + Sync> {
        let policy = self.clone();
        Arc::new(move |handle: &ContextHandleRef| policy.is_allowed(handle))
    }
}

/// Fail-closed [`BlobStore`] wrapper enforcing a [`ScopedHandlePolicy`].
///
/// - [`BlobStore::put`] delegates to the inner store and automatically
///   authorizes the stored blob id in the child's [`ScopedHandlePolicy`].
/// - [`BlobStore::len`] and [`BlobStore::read`] normalize `artifact.id` and
///   reject any unauthorized blob with [`ErrorKind::Permission`] before
///   touching the backing store.
#[derive(Clone)]
pub struct ScopedBlobStore {
    inner: Arc<dyn BlobStore>,
    policy: ScopedHandlePolicy,
}

impl fmt::Debug for ScopedBlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopedBlobStore")
            .field("policy", &self.policy)
            .finish()
    }
}

impl ScopedBlobStore {
    pub fn new(inner: Arc<dyn BlobStore>, policy: ScopedHandlePolicy) -> Self {
        Self { inner, policy }
    }

    pub fn policy(&self) -> &ScopedHandlePolicy {
        &self.policy
    }

    fn ensure_allowed(&self, artifact: &ArtifactRef) -> Result<(), LoomError> {
        let normalized = normalize_blob_id(&artifact.id).map_err(|_| {
            LoomError::new(
                ErrorKind::Permission,
                format!(
                    "blob access denied for invalid artifact id {:?}",
                    artifact.id
                ),
            )
        })?;
        let handle = ContextHandleRef::Blob(normalized);
        if !self.policy.is_allowed(&handle) {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "child session is not authorized to read {}",
                    handle.canonical()
                ),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl BlobStore for ScopedBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let stored = self.inner.put(bytes).await?;
        self.policy
            .allow_handle(ContextHandleRef::Blob(stored.id.clone()));
        Ok(stored)
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        self.ensure_allowed(artifact)?;
        self.inner.len(artifact).await
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        self.ensure_allowed(artifact)?;
        self.inner.read(artifact, offset, limit).await
    }
}
