//! Explicit recovery modes (`Read`, `Attach`, `ResumeLoad`, `ContinueWork`)
//! and durable suspension resume planning.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, CommitSeq, ErrorKind, ExecutionRef,
    ExecutionTrigger, InteractionResolution, InvocationIdentity, LoomError, ModelProvider,
    OperationOutcomeRecord, OperationOutcomeStatus, SuspensionRequest,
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
    pub operation_id: String,
    pub next_attempt: u32,
    pub argument_digest: Option<String>,
    pub request: SuspensionRequest,
    pub resolution: InteractionResolution,
}

#[derive(Default)]
struct BranchRecoveryScan {
    orphan_intents: Vec<loom_core::OperationIntentRecord>,
    pending_suspensions: Vec<SuspensionRequest>,
    abandoned_invocation: Option<(ExecutionRef, String)>,
}

fn scan_branch_for_recovery(session: &Session) -> Result<BranchRecoveryScan, LoomError> {
    let path = session.current_path()?;
    let mut intents_by_op: BTreeMap<String, loom_core::OperationIntentRecord> = BTreeMap::new();
    let mut intent_order: Vec<String> = Vec::new();
    let mut settled_ops: BTreeSet<String> = BTreeSet::new();

    let mut suspensions_by_id: BTreeMap<String, SuspensionRequest> = BTreeMap::new();
    let mut suspension_order: Vec<String> = Vec::new();
    let mut resolved_suspensions: BTreeSet<String> = BTreeSet::new();

    let mut open_invocations: BTreeMap<String, (ExecutionRef, String)> = BTreeMap::new();
    let mut invocation_order: Vec<String> = Vec::new();

    for entry in path {
        match &entry.kind {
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
                ..
            } => {
                let inv_id = execution.invocation_id.clone();
                if !open_invocations.contains_key(&inv_id) {
                    invocation_order.push(inv_id.clone());
                }
                open_invocations.insert(inv_id, (execution.clone(), root_invocation_id.clone()));
            }
            EntryKind::InvocationEnded { execution, .. } => {
                open_invocations.remove(&execution.invocation_id);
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
        pending_suspensions,
        abandoned_invocation,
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

impl RuntimeSession {
    /// Currently held writer lease, if any.
    pub fn writer_lease(&self) -> Option<WriterLease> {
        self.writer_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
            &self.branch_id,
            entries,
            None,
            None,
            durability,
        )
    }

    pub(crate) fn release_writer_lease(&self) {
        let lease = self
            .writer_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(lease) = lease {
            let _ = self.raw_store.release_writer(&lease);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_existing(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: String,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
        takeover: bool,
    ) -> Result<(Self, Session), LoomError> {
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
        let resources = Arc::new(services.load_base_resources(config.trust_project));
        let workspace = services.workspace().to_path_buf();
        let lease_for_cleanup = lease.clone();
        match Self::assemble(
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store.clone(),
            lease,
            branch_id,
            services,
            session_id,
            provider,
            hooks,
            false,
        ) {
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

    /// Cold-load a session with explicit writer ownership (or `takeover` to
    /// fence an existing owner), validate projections, close orphan
    /// `OperationIntent` records as `Interrupted { outcome_unknown: true }`,
    /// and collect unresolved suspensions.
    ///
    /// Never executes tools, retries, or model calls.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_load(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: impl Into<String>,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
        takeover: bool,
    ) -> Result<(Self, ResumeReport), LoomError> {
        let session_id = session_id.into();
        let (session, _existing) = Self::open_existing(
            paths,
            config,
            resolved_model,
            session_id,
            provider,
            options,
            hooks,
            takeover,
        )?;
        let loaded = session.load_session()?;
        let scan = scan_branch_for_recovery(&loaded)?;
        let mut closed_orphan_operations = Vec::new();
        if !scan.orphan_intents.is_empty() {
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
            session.commit_entries(entries, DurabilityLevel::PowerLoss)?;
        }
        let final_session = session.load_session()?;
        let report = ResumeReport {
            commit_seq: final_session.commit_seq,
            writer_epoch: final_session.writer_epoch,
            branch_id: final_session.branch_id,
            closed_orphan_operations,
            pending_suspensions: scan.pending_suspensions,
            abandoned_invocation_id: scan
                .abandoned_invocation
                .map(|(exec, _)| exec.invocation_id),
        };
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
        let scan = scan_branch_for_recovery(&loaded)?;
        let new_inv_id = format!("inv-{}", uuid::Uuid::new_v4().simple());

        let identity = if let Some((abandoned_exec, root_id)) = scan.abandoned_invocation {
            self.commit_entries(
                vec![EntryKind::InvocationEnded {
                    execution: abandoned_exec.clone(),
                    status: InvocationEndStatus::Interrupted,
                }],
                DurabilityLevel::PowerLoss,
            )?;
            InvocationIdentity::root(
                self.session_id.clone(),
                "runtime",
                new_inv_id,
                ExecutionTrigger::Custom("continue_work".to_string()),
            )
            .with_branch(Some(self.branch_id.clone()))
            .with_parent(abandoned_exec.invocation_id, root_id)
        } else {
            InvocationIdentity::root(
                self.session_id.clone(),
                "runtime",
                new_inv_id,
                ExecutionTrigger::Custom("continue_work".to_string()),
            )
            .with_branch(Some(self.branch_id.clone()))
        };

        let note = policy
            .recovery_note
            .unwrap_or_else(|| DEFAULT_RECOVERY_NOTE.to_string());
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

    /// Validate an unresolved durable `SuspensionRecord`, commit
    /// `EntryKind::SuspensionResolved` with [`DurabilityLevel::PowerLoss`],
    /// and return a [`SuspensionResumePlan`] preserving the same logical
    /// `invocation_id` and `operation_id` with `next_attempt = max_attempt + 1`.
    pub fn prepare_suspension_resume(
        &self,
        interaction_id: &str,
        resolution: InteractionResolution,
    ) -> Result<SuspensionResumePlan, LoomError> {
        let loaded = self.load_session()?;
        let path = loaded.current_path()?;

        let mut matched: Option<(ExecutionRef, SuspensionRequest)> = None;
        let mut already_resolved = false;
        let mut max_attempt_by_op: BTreeMap<String, u32> = BTreeMap::new();

        for entry in path {
            match &entry.kind {
                EntryKind::SuspensionRecord { execution, request } => {
                    if request.interaction_id() == interaction_id {
                        matched = Some((execution.clone(), request.clone()));
                    }
                    let op_id = request.operation_id().to_string();
                    let slot = max_attempt_by_op.entry(op_id).or_insert(0);
                    *slot = (*slot).max(request.attempt());
                }
                EntryKind::SuspensionResolved {
                    interaction_id: resolved_id,
                    ..
                } if resolved_id == interaction_id => {
                    already_resolved = true;
                }
                EntryKind::OperationIntent { intent } => {
                    if let Some(op_id) = &intent.execution.operation_id {
                        let slot = max_attempt_by_op.entry(op_id.clone()).or_insert(0);
                        *slot = (*slot).max(intent.attempt);
                    }
                }
                EntryKind::OperationOutcome { outcome } => {
                    if let Some(op_id) = &outcome.execution.operation_id {
                        let slot = max_attempt_by_op.entry(op_id.clone()).or_insert(0);
                        *slot = (*slot).max(outcome.attempt);
                    }
                }
                _ => {}
            }
        }

        let Some((execution, request)) = matched else {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("suspension interaction not found: {interaction_id}"),
            ));
        };
        if already_resolved {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!("suspension interaction already resolved: {interaction_id}"),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "already_resolved" })));
        }

        let operation_id = request.operation_id().to_string();
        let next_attempt = max_attempt_by_op
            .get(&operation_id)
            .copied()
            .unwrap_or_else(|| request.attempt())
            .saturating_add(1);

        let (tool_name, argument_digest) = match &request {
            SuspensionRequest::ConfirmationRequired {
                tool_name,
                argument_digest,
                ..
            } => (Some(tool_name.clone()), Some(argument_digest.clone())),
            SuspensionRequest::CredentialRequired { .. } | SuspensionRequest::UserInput { .. } => {
                (None, None)
            }
        };

        self.commit_entries(
            vec![EntryKind::SuspensionResolved {
                execution: execution.clone(),
                interaction_id: interaction_id.to_string(),
                resolution: resolution.clone(),
                grant_ref: None,
            }],
            DurabilityLevel::PowerLoss,
        )?;

        Ok(SuspensionResumePlan {
            execution,
            interaction_id: interaction_id.to_string(),
            tool_call_id: request.tool_call_id().to_string(),
            tool_name,
            operation_id,
            next_attempt,
            argument_digest,
            request,
            resolution,
        })
    }
}
