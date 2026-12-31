//! Explicit recovery modes (`Read`, `Attach`, `ResumeLoad`, `ContinueWork`)
//! and durable suspension resume planning.

mod replay;
mod suspension;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ApprovalAuditEvent, ApprovalReason, CancellationToken,
    CommitSeq, ContentBlock, DecisionSource, ErrorKind, ExecutionFrame, ExecutionRef,
    ExecutionTrigger, FailureRecord, InteractionResolution, InvocationIdentity, LoomError,
    ModelProvider, OperationKind, OperationOutcomeRecord, OperationOutcomeStatus,
    PermissionDecision, PermissionPolicy, PermissionRequest, ReplaySafety, SuspensionRequest,
    SuspensionResolutionEntry, ToolOrigin,
};
use loom_session::{
    AuditProjection, BranchId, ClientProjection, CommitReceipt, DEFAULT_BRANCH_ID, DurabilityLevel,
    EntryKind, InvocationEndStatus, ModelProjection, Session, SessionStore, WriterLease,
    project_audit, project_client, project_model,
};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices};

use super::RuntimeHooks;
use super::RuntimeSession;
use super::prepare_construction;

const DEFAULT_RECOVERY_NOTE: &str = "Previous execution was interrupted. Inspect current state before repeating any action that may already have completed.";

/// Explicit recovery intent separating pure reads, live attachment, cold
/// resume loading, and explicit continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryMode {
    Read,
    Attach,
    ResumeLoad,
    ContinueWork,
}

/// Result of a pure cold [`RuntimeSession::read_only`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadSnapshot {
    pub session: Session,
    pub model_projection: ModelProjection,
    pub client_projection: ClientProjection,
    pub audit_projection: AuditProjection,
}

/// Diagnostic summary returned by [`RuntimeSession::resume_load`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeReport {
    pub commit_seq: CommitSeq,
    pub writer_epoch: u64,
    pub branch_id: BranchId,
    pub closed_orphan_operations: Vec<String>,
    pub pending_suspensions: Vec<SuspensionRequest>,
    pub abandoned_invocation_id: Option<String>,
}

/// Host policy controlling explicit [`RuntimeSession::continue_work`] runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContinuationPolicy {
    pub allow_replay_safe_retry: bool,
    /// Maximum continuation invocations allowed in the logical root lineage.
    /// `0` means no limit.
    pub max_restarts: u32,
    pub recovery_note: Option<String>,
}

/// Plan returned by [`RuntimeSession::prepare_suspension_resume`] carrying the
/// exact logical `invocation_id` and `operation_id` with `next_attempt`.
#[derive(Debug, Clone, PartialEq)]
pub struct SuspensionResumePlan {
    pub execution: ExecutionRef,
    pub interaction_id: String,
    pub tool_call_id: String,
    pub tool_name: Option<String>,
    pub tool_arguments: serde_json::Value,
    pub operation_id: String,
    pub next_attempt: u32,
    pub argument_digest: Option<String>,
    pub request: SuspensionRequest,
    pub resolution: InteractionResolution,
    pub prior_resolutions: Vec<SuspensionResolutionEntry>,
    pub checkpoint: Option<serde_json::Value>,
}

#[derive(Default)]
struct BranchRecoveryScan {
    orphan_intents: Vec<loom_core::OperationIntentRecord>,
    replay_candidates: Vec<loom_core::OperationIntentRecord>,
    pending_suspensions: Vec<SuspensionRequest>,
    abandoned_invocation: Option<(ExecutionRef, String)>,
    latest_root_id: Option<String>,
    continue_restarts_by_root: BTreeMap<String, u32>,
    tool_call_ids: BTreeSet<String>,
    tool_result_ids: BTreeSet<String>,
    latest_failure: Option<FailureRecord>,
}

fn format_recovery_note(failure: &FailureRecord) -> String {
    let kind = crate::context::error_evidence::error_kind_label(failure.kind);
    let retryable = if failure.retryable { "yes" } else { "no" };
    let tail = crate::context::error_evidence::redacted_tail(&failure.message, 240);
    let handle =
        crate::context::error_evidence::extract_context_handle(&failure.message).or_else(|| {
            failure
                .hint
                .as_deref()
                .and_then(crate::context::error_evidence::extract_context_handle)
        });
    let mut note = format!(
        "Previous execution failed (kind: {kind}, retryable: {retryable}): {tail}. Inspect current state before repeating any action that may already have completed."
    );
    if let Some(hint) = failure.hint.as_deref().filter(|h| !h.trim().is_empty()) {
        note.push_str(&format!(
            " Hint: {}.",
            crate::context::error_evidence::redacted_tail(hint, 120)
        ));
    }
    if let Some(handle) = handle {
        note.push_str(&format!(" Handle: {handle}."));
    }
    note
}

fn scan_branch_for_recovery(session: &Session) -> Result<BranchRecoveryScan, LoomError> {
    let path = session.current_path()?;
    let mut intents_by_op: BTreeMap<String, loom_core::OperationIntentRecord> = BTreeMap::new();
    let mut intent_order: Vec<String> = Vec::new();
    let mut settled_ops: BTreeSet<String> = BTreeSet::new();
    let mut latest_outcome_by_op: BTreeMap<String, OperationOutcomeStatus> = BTreeMap::new();

    let mut suspensions_by_id: BTreeMap<String, SuspensionRequest> = BTreeMap::new();
    let mut suspension_order: Vec<String> = Vec::new();
    let mut resolved_suspensions: BTreeSet<String> = BTreeSet::new();

    let mut open_invocations: BTreeMap<String, (ExecutionRef, String)> = BTreeMap::new();
    let mut invocation_order: Vec<String> = Vec::new();
    let mut continue_restarts_by_root: BTreeMap<String, u32> = BTreeMap::new();
    let mut latest_root_id: Option<String> = None;
    let mut tool_call_ids: BTreeSet<String> = BTreeSet::new();
    let mut tool_result_ids: BTreeSet<String> = BTreeSet::new();
    let mut latest_failure: Option<FailureRecord> = None;

    for entry in path {
        match &entry.kind {
            EntryKind::Message { message } => {
                for block in &message.content {
                    match block {
                        ContentBlock::ToolCall { id, .. } => {
                            tool_call_ids.insert(id.clone());
                        }
                        ContentBlock::ToolResult { tool_call_id, .. } => {
                            tool_result_ids.insert(tool_call_id.clone());
                        }
                        _ => {}
                    }
                }
            }
            EntryKind::OperationIntent { intent } => {
                if let Some(op_id) = &intent.execution.operation_id {
                    if !intents_by_op.contains_key(op_id) {
                        intent_order.push(op_id.clone());
                    }
                    intents_by_op.insert(op_id.clone(), intent.clone());
                }
            }
            EntryKind::OperationOutcome { outcome } => {
                if let Some(op_id) = &outcome.execution.operation_id {
                    settled_ops.insert(op_id.clone());
                    latest_outcome_by_op.insert(op_id.clone(), outcome.status.clone());
                }
            }
            EntryKind::SuspensionRecord { request, .. } => {
                let id = request.interaction_id().to_string();
                if !suspensions_by_id.contains_key(&id) {
                    suspension_order.push(id.clone());
                }
                suspensions_by_id.insert(id, request.clone());
            }
            EntryKind::SuspensionResolved { interaction_id, .. } => {
                resolved_suspensions.insert(interaction_id.clone());
            }
            EntryKind::InvocationStarted {
                execution,
                root_invocation_id,
                trigger,
                ..
            } => {
                let inv_id = execution.invocation_id.clone();
                if !open_invocations.contains_key(&inv_id) {
                    invocation_order.push(inv_id.clone());
                }
                open_invocations.insert(inv_id, (execution.clone(), root_invocation_id.clone()));
                latest_root_id = Some(root_invocation_id.clone());
                if matches!(trigger, ExecutionTrigger::Custom(name) if name == "continue_work") {
                    *continue_restarts_by_root
                        .entry(root_invocation_id.clone())
                        .or_insert(0) += 1;
                }
            }
            EntryKind::InvocationEnded {
                execution, error, ..
            } => {
                open_invocations.remove(&execution.invocation_id);
                if let Some(record) = error {
                    latest_failure = Some(record.clone());
                }
            }
            _ => {}
        }
    }

    let pending_suspensions: Vec<SuspensionRequest> = suspension_order
        .into_iter()
        .filter(|id| !resolved_suspensions.contains(id))
        .filter_map(|id| suspensions_by_id.remove(&id))
        .collect();
    let suspended_ops: BTreeSet<&str> = pending_suspensions
        .iter()
        .map(SuspensionRequest::operation_id)
        .collect();

    let replay_candidates: Vec<loom_core::OperationIntentRecord> = intent_order
        .iter()
        .filter(|op_id| !suspended_ops.contains(op_id.as_str()))
        .filter_map(|op_id| {
            let intent = intents_by_op.get(op_id)?;
            if !matches!(intent.replay_safety, ReplaySafety::ReplaySafe { .. }) {
                return None;
            }
            let eligible_status = match latest_outcome_by_op.get(op_id) {
                None => true,
                Some(OperationOutcomeStatus::Interrupted { .. }) => true,
                Some(_) => false,
            };
            eligible_status.then(|| intent.clone())
        })
        .collect();

    let orphan_intents = intent_order
        .into_iter()
        .filter(|op_id| !settled_ops.contains(op_id) && !suspended_ops.contains(op_id.as_str()))
        .filter_map(|op_id| intents_by_op.remove(&op_id))
        .collect();

    let abandoned_invocation = invocation_order
        .into_iter()
        .rev()
        .find_map(|inv_id| open_invocations.remove(&inv_id));

    Ok(BranchRecoveryScan {
        orphan_intents,
        replay_candidates,
        pending_suspensions,
        abandoned_invocation,
        latest_root_id,
        continue_restarts_by_root,
        tool_call_ids,
        tool_result_ids,
        latest_failure,
    })
}

pub(crate) fn acquire_session_lease(
    store: &dyn SessionStore,
    session_id: &str,
    acquire: bool,
    takeover: bool,
) -> Result<Option<WriterLease>, LoomError> {
    if (!acquire && !takeover) || !store.supports_writer_leases() {
        return Ok(None);
    }
    let lease = if takeover {
        store.takeover_writer(session_id)?
    } else {
        store.acquire_writer(session_id)?
    };
    Ok(Some(lease))
}

pub(crate) fn complete_resume_load(session: &RuntimeSession) -> Result<ResumeReport, LoomError> {
    let loaded = session.load_session()?;
    let scan = scan_branch_for_recovery(&loaded)?;
    let mut closed_orphan_operations = Vec::new();
    let mut entries = Vec::with_capacity(scan.orphan_intents.len());
    for intent in &scan.orphan_intents {
        if let Some(op_id) = &intent.execution.operation_id {
            closed_orphan_operations.push(op_id.clone());
        }
        entries.push(EntryKind::OperationOutcome {
            outcome: OperationOutcomeRecord {
                execution: intent.execution.clone(),
                tool_call_id: intent.tool_call_id.clone(),
                tool_name: intent.tool_name.clone(),
                attempt: intent.attempt,
                status: OperationOutcomeStatus::Interrupted {
                    outcome_unknown: true,
                },
                result: None,
                error_kind: None,
                artifacts: Vec::new(),
                suspension: None,
            },
        });
    }
    if let Some(hook) = &session.hook_config.lifecycle.background_input_hook {
        entries.extend(hook.on_resume(&session.session_id, &loaded)?);
    }
    #[cfg(feature = "tasks")]
    if session.task_registry.is_some() {
        let (_, task_entries) = loom_tasks::reconcile_orphan_running_task_entries(&loaded)?;
        let seen_metadata: BTreeSet<(String, String)> = entries
            .iter()
            .filter_map(|entry| match entry {
                EntryKind::SessionMetadata { namespace, key, .. } => {
                    Some((namespace.clone(), key.clone()))
                }
                _ => None,
            })
            .collect();
        for entry in task_entries {
            let duplicate = matches!(
                &entry,
                EntryKind::SessionMetadata { namespace, key, .. }
                    if seen_metadata.contains(&(namespace.clone(), key.clone()))
            );
            if !duplicate {
                entries.push(entry);
            }
        }
    }
    if !entries.is_empty() {
        session.commit_entries(entries, DurabilityLevel::PowerLoss)?;
    }
    let final_session = session.load_session()?;
    Ok(ResumeReport {
        commit_seq: final_session.commit_seq,
        writer_epoch: final_session.writer_epoch,
        branch_id: final_session.branch_id,
        closed_orphan_operations,
        pending_suspensions: scan.pending_suspensions,
        abandoned_invocation_id: scan
            .abandoned_invocation
            .map(|(exec, _)| exec.invocation_id),
    })
}

/// Parameters for cold-loading an existing persisted session via
/// [`RuntimeSession::resume_load`].
pub struct ResumeLoadRequest {
    pub paths: SessionPaths,
    pub config: RuntimeConfig,
    pub resolved_model: ResolvedModel,
    pub session_id: String,
    pub provider: Option<Arc<dyn ModelProvider>>,
    pub options: SessionOptions,
    pub hooks: RuntimeHooks,
    pub takeover: bool,
}

/// Internal request bundle for opening an existing persisted session.
pub(crate) struct OpenExistingRequest {
    pub(crate) paths: SessionPaths,
    pub(crate) config: RuntimeConfig,
    pub(crate) resolved_model: ResolvedModel,
    pub(crate) session_id: String,
    pub(crate) provider: Option<Arc<dyn ModelProvider>>,
    pub(crate) options: SessionOptions,
    pub(crate) hooks: RuntimeHooks,
    pub(crate) takeover: bool,
}

impl RuntimeSession {
    /// Currently held writer lease, if any.
    pub fn writer_lease(&self) -> Option<WriterLease> {
        self.writer_lease.get()
    }

    /// Active branch id for this session.
    pub fn branch_id(&self) -> &str {
        &self.branch_id
    }

    /// Commit `entries` atomically using the session's active writer lease.
    pub fn commit_entries(
        &self,
        entries: Vec<EntryKind>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        let lease = self.writer_lease();
        self.raw_store.commit_batch(
            &self.session_id,
            lease.as_ref(),
            "",
            entries,
            None,
            None,
            durability,
        )
    }

    pub(crate) fn release_writer_lease(&self) {
        if let Some(lease) = self.writer_lease.take() {
            let _ = self.raw_store.release_writer(&lease);
        }
    }

    pub(crate) fn open_existing(
        request: OpenExistingRequest,
    ) -> Result<(Self, Session), LoomError> {
        let OpenExistingRequest {
            paths,
            config,
            resolved_model,
            session_id,
            provider,
            options,
            hooks,
            takeover,
        } = request;
        super::contributors::ensure_no_session_contributors(&hooks)?;
        let services = SessionServices::new(paths, options);
        let (config, resolved, permission_mode, permission_rules, catalog) =
            prepare_construction(&config, resolved_model, &services, &hooks)?;
        let raw_store = services.session_store();
        let lease = acquire_session_lease(
            raw_store.as_ref(),
            &session_id,
            services.acquire_writer_lease(),
            takeover,
        )?;
        let loaded = match raw_store.load(&session_id).and_then(|existing| {
            existing.project()?;
            Ok(existing)
        }) {
            Ok(existing) => existing,
            Err(error) => {
                if let Some(lease) = lease {
                    let _ = raw_store.release_writer(&lease);
                }
                return Err(error);
            }
        };
        let branch_id = if loaded.branch_id.is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            loaded.branch_id.clone()
        };
        let resource_request =
            loom_resources::ResourceLoadRequest::new(services.layout(), config.trust_project)
                .with_filters(&hooks.prompt.resource_filters)
                .with_load_skills(hooks.prompt.skills_config.enabled);
        let resources = Arc::new(
            match services.load_base_resources_request(&resource_request) {
                Ok(loaded) => loaded,
                Err(error) => {
                    if let Some(lease) = lease {
                        let _ = raw_store.release_writer(&lease);
                    }
                    return Err(error);
                }
            },
        );
        let workspace = services.workspace().to_path_buf();
        let lease_for_cleanup = lease.clone();
        match Self::assemble(super::SessionAssembly {
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store: raw_store.clone(),
            initial_lease: lease,
            branch_id,
            services,
            session_id,
            provider,
            hooks,
            initial_entries: false,
        }) {
            Ok(session) => Ok((session, loaded)),
            Err(error) => {
                if let Some(lease) = lease_for_cleanup {
                    let _ = raw_store.release_writer(&lease);
                }
                Err(error)
            }
        }
    }

    /// Pure cold read: acquires no writer lease, performs zero writes, and
    /// executes no recovery side effects.
    pub fn read_only(
        store: &dyn SessionStore,
        session_id: &str,
    ) -> Result<ReadSnapshot, LoomError> {
        let session = store.load(session_id)?;
        let model_projection = project_model(&session)?;
        let client_projection = project_client(&session)?;
        let audit_projection = project_audit(&session);
        Ok(ReadSnapshot {
            session,
            model_projection,
            client_projection,
            audit_projection,
        })
    }

    /// Cold-load a session with explicit writer ownership (or `request.takeover`
    /// to fence an existing owner), validate projections, close orphan
    /// `OperationIntent` records as `Interrupted { outcome_unknown: true }`,
    /// and collect unresolved suspensions.
    ///
    /// Never executes tools, retries, or model calls.
    pub fn resume_load(request: ResumeLoadRequest) -> Result<(Self, ResumeReport), LoomError> {
        let (session, _existing) = Self::open_existing(OpenExistingRequest {
            paths: request.paths,
            config: request.config,
            resolved_model: request.resolved_model,
            session_id: request.session_id,
            provider: request.provider,
            options: request.options,
            hooks: request.hooks,
            takeover: request.takeover,
        })?;
        let report = complete_resume_load(&session)?;
        Ok((session, report))
    }

    /// Close any abandoned invocation on the active branch as `Interrupted`,
    /// mint a new `invocation_id` linked via `parent_invocation_id` and
    /// `root_invocation_id`, inject a generic recovery note, and run the
    /// continuation turn.
    pub async fn continue_work<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        policy: ContinuationPolicy,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<(InvocationIdentity, AgentEndReason), LoomError> {
        let loaded = self.load_session()?;
        let branch_id = self.update_branch_from_snapshot(&loaded.branch_id);
        let scan = scan_branch_for_recovery(&loaded)?;

        let target_root = scan
            .abandoned_invocation
            .as_ref()
            .map(|(_, root)| root.as_str())
            .or(scan.latest_root_id.as_deref());
        if policy.max_restarts > 0 {
            let prior_restarts = target_root
                .and_then(|root| scan.continue_restarts_by_root.get(root).copied())
                .unwrap_or(0);
            if prior_restarts >= policy.max_restarts {
                return Err(LoomError::new(
                    ErrorKind::BudgetExhausted,
                    format!(
                        "continuation restart limit reached ({prior_restarts}/{})",
                        policy.max_restarts
                    ),
                )
                .with_retryable(false)
                .with_details(serde_json::json!({
                    "code": "max_restarts_exceeded",
                    "prior_restarts": prior_restarts,
                    "max_restarts": policy.max_restarts,
                })));
            }
        }

        // Validate every opt-in replay-safe retry BEFORE closing the abandoned
        // invocation or running any side effects so policy denials, missing
        // tools, or digest mismatches fail closed.
        let validated_retries = if policy.allow_replay_safe_retry {
            replay::validate_replay_safe_retries(self, &scan.replay_candidates)?
        } else {
            Vec::new()
        };

        let new_inv_id = format!("inv-{}", uuid::Uuid::new_v4().simple());

        let identity = if let Some((abandoned_exec, root_id)) = scan.abandoned_invocation {
            self.commit_entries(
                vec![EntryKind::InvocationEnded {
                    execution: abandoned_exec.clone(),
                    status: InvocationEndStatus::Interrupted,
                    error: None,
                }],
                DurabilityLevel::PowerLoss,
            )?;
            InvocationIdentity::root(
                self.session_id.clone(),
                "runtime",
                new_inv_id,
                ExecutionTrigger::Custom("continue_work".to_string()),
            )
            .with_branch(Some(branch_id))
            .with_parent(abandoned_exec.invocation_id, root_id)
        } else {
            InvocationIdentity::root(
                self.session_id.clone(),
                "runtime",
                new_inv_id,
                ExecutionTrigger::Custom("continue_work".to_string()),
            )
            .with_branch(Some(branch_id))
        };

        let (replay_notes, replay_cancelled) = if !validated_retries.is_empty() {
            replay::execute_replay_safe_retries(
                self,
                validated_retries,
                &scan.tool_call_ids,
                &scan.tool_result_ids,
                &cancel,
                on_event,
            )
            .await?
        } else {
            (Vec::new(), false)
        };
        if replay_cancelled {
            return Ok((identity, AgentEndReason::Cancelled));
        }

        let mut note = policy.recovery_note.unwrap_or_else(|| {
            scan.latest_failure
                .as_ref()
                .map(format_recovery_note)
                .unwrap_or_else(|| DEFAULT_RECOVERY_NOTE.to_string())
        });
        if !replay_notes.is_empty() {
            note.push(' ');
            note.push_str(&replay_notes.join(" "));
        }
        let reason = self
            .run_turn_with_identity(
                AgentInput::text(note),
                identity.clone(),
                None,
                cancel,
                on_event,
            )
            .await?;
        Ok((identity, reason))
    }

    /// Authorize a privileged non-tool action (such as an extension RPC call)
    /// through the active [`PermissionPolicy`], emitting a metadata-only
    /// [`ApprovalAuditEvent`] and failing closed on `Deny` or unbrokered `Ask`.
    pub fn authorize_privileged_action(
        &self,
        action_name: &str,
        params: &serde_json::Value,
        origin: ToolOrigin,
        extension_generation: Option<u64>,
    ) -> Result<(), LoomError> {
        let operation_id = format!("priv-{}", uuid::Uuid::new_v4().simple());
        let execution = ExecutionRef::new(
            self.session_id.clone(),
            "runtime",
            format!("priv-inv-{}", uuid::Uuid::new_v4().simple()),
        )
        .with_branch(Some(self.live_branch_id()))
        .for_operation(operation_id.clone());
        let mut request = PermissionRequest::new(
            operation_id,
            action_name,
            params.clone(),
            self.permission_mode.clone(),
            false,
        )
        .with_execution(execution.clone())
        .with_origin(origin.clone());
        if let Some(gen_id) = extension_generation {
            request = request.with_extension_generation(gen_id);
        }
        let decision = self.current_permission_policy().evaluate(&request);
        let (outcome, result) = match &decision {
            PermissionDecision::Allow => ("allowed", Ok(())),
            PermissionDecision::Deny { reason } => (
                "denied",
                Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("privileged action `{action_name}` denied: {reason}"),
                )
                .with_retryable(false)),
            ),
            PermissionDecision::UserRejected { reason } => (
                "user_rejected",
                Err(LoomError::new(
                    ErrorKind::UserRejected,
                    format!("privileged action `{action_name}` rejected by user: {reason}"),
                )
                .with_retryable(false)),
            ),
            PermissionDecision::TimedOut { reason } => (
                "timed_out",
                Err(LoomError::new(
                    ErrorKind::ApprovalTimeout,
                    format!("privileged action `{action_name}` approval timed out: {reason}"),
                )
                .with_retryable(false)),
            ),
            PermissionDecision::Ask { reason, .. } => (
                "ask_unbrokered_denied",
                Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("privileged action `{action_name}` requires approval: {reason}"),
                )
                .with_retryable(false)),
            ),
        };
        let audit = ApprovalAuditEvent {
            execution,
            frame: ExecutionFrame::Operation {
                kind: OperationKind::ExtensionCallback,
                attempt: 0,
            },
            tool_name: action_name.to_string(),
            origin: Some(origin),
            argument_digest: request.argument_digest,
            reason: Some(ApprovalReason::HostPolicy),
            decision,
            decision_source: DecisionSource::Policy,
            scope: None,
            expires_at_ms: None,
            outcome: Some(outcome.to_string()),
        };
        self.services.emit_approval_audit(&audit);
        result
    }
}
