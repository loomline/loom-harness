//! Explicit recovery modes (`Read`, `Attach`, `ResumeLoad`, `ContinueWork`)
//! and durable suspension resume planning.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ApprovalAuditEvent, ApprovalReason, CancellationToken,
    CommitSeq, ContentBlock, DecisionSource, EffectCommitPort, ErrorKind, ExecutionControl,
    ExecutionFrame, ExecutionRef, ExecutionTrigger, InteractionResolution, InvocationContext,
    InvocationIdentity, LoomError, Message, ModelProvider, OperationCommitPort, OperationKind,
    OperationOutcomeRecord, OperationOutcomeStatus, PermissionDecision, PermissionPolicy,
    PermissionRequest, ResumedToolOutcome, SuspensionRequest, SuspensionResolutionEntry,
    ToolOrigin, ToolResult, ToolResumeContext, canonical_arguments_digest,
};
use loom_session::{
    AuditProjection, BranchId, ClientProjection, CommitReceipt, DEFAULT_BRANCH_ID, DurabilityLevel,
    EntryKind, InvocationEndStatus, ModelProjection, Session, SessionStore, WriterLease,
    project_audit, project_client, project_model, replay_branch_state,
};

use crate::execution::{
    InvocationStateStore, RuntimeEffectCommitPort, RuntimeExecutionServices,
    RuntimeOperationCommitPort, RuntimeStateAccessor,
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
        let resource_request =
            loom_resources::ResourceLoadRequest::new(services.layout(), config.trust_project)
                .with_filters(&hooks.resource_filters)
                .with_load_skills(hooks.skills_config.enabled);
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
        .with_branch(Some(self.branch_id.clone()))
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
            PermissionDecision::Ask { reason } => (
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
        let mut tool_calls_by_id: BTreeMap<String, (String, serde_json::Value)> = BTreeMap::new();
        let mut suspension_op_by_id: BTreeMap<String, String> = BTreeMap::new();
        let mut resolved_by_op: BTreeMap<String, Vec<SuspensionResolutionEntry>> = BTreeMap::new();

        for entry in path {
            match &entry.kind {
                EntryKind::Message { message } => {
                    for block in &message.content {
                        if let ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } = block
                        {
                            tool_calls_by_id.insert(id.clone(), (name.clone(), arguments.clone()));
                        }
                    }
                }
                EntryKind::SuspensionRecord { execution, request } => {
                    let req_id = request.interaction_id().to_string();
                    let op_id = request.operation_id().to_string();
                    suspension_op_by_id.insert(req_id, op_id.clone());
                    if request.interaction_id() == interaction_id {
                        matched = Some((execution.clone(), request.clone()));
                    }
                    let slot = max_attempt_by_op.entry(op_id).or_insert(0);
                    *slot = (*slot).max(request.attempt());
                }
                EntryKind::SuspensionResolved {
                    interaction_id: resolved_id,
                    resolution: resolved_value,
                    ..
                } => {
                    if resolved_id == interaction_id {
                        already_resolved = true;
                    }
                    if let Some(op_id) = suspension_op_by_id.get(resolved_id) {
                        resolved_by_op.entry(op_id.clone()).or_default().push(
                            SuspensionResolutionEntry {
                                interaction_id: resolved_id.clone(),
                                resolution: resolved_value.clone(),
                            },
                        );
                    }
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

        let tool_call_id = request.tool_call_id().to_string();
        let call_entry = tool_calls_by_id.get(&tool_call_id);
        let call_args = call_entry.map(|(_, args)| args);
        let resolved_tool_name = request
            .tool_name()
            .map(str::to_string)
            .or_else(|| call_entry.map(|(name, _)| name.clone()));
        let recorded_digest = request.argument_digest().map(str::to_string);
        let extension_id = request.extension_id().map(str::to_string);
        let extension_generation = request.extension_generation();

        // 1. Verify argument digest for ALL THREE suspension kinds.
        let is_confirmation = matches!(request, SuspensionRequest::ConfirmationRequired { .. });
        let effective_digest = match recorded_digest {
            Some(ref digest) if digest.trim().is_empty() => {
                return Err(LoomError::new(
                    ErrorKind::Conflict,
                    format!(
                        "suspension interaction `{interaction_id}` has an empty argument_digest"
                    ),
                )
                .with_retryable(false)
                .with_details(serde_json::json!({ "code": "argument_digest_mismatch" })));
            }
            Some(ref digest) => {
                if let Some(args) = call_args {
                    let recomputed = canonical_arguments_digest(args);
                    if &recomputed != digest {
                        return Err(LoomError::new(
                            ErrorKind::Conflict,
                            format!(
                                "suspension interaction `{interaction_id}` argument digest mismatch"
                            ),
                        )
                        .with_retryable(false)
                        .with_details(serde_json::json!({
                            "code": "argument_digest_mismatch",
                            "expected": digest,
                            "actual": recomputed,
                        })));
                    }
                }
                digest.clone()
            }
            None if is_confirmation || call_args.is_some() || extension_id.is_some() => {
                return Err(LoomError::new(
                    ErrorKind::Conflict,
                    format!(
                        "suspension interaction `{interaction_id}` is missing required argument_digest"
                    ),
                )
                .with_retryable(false)
                .with_details(serde_json::json!({ "code": "argument_digest_mismatch" })));
            }
            None => String::new(),
        };

        // 2. Re-check extension existence and generation against the active host
        //    for ALL THREE suspension kinds.
        #[cfg(feature = "extensions")]
        let (active_generation, extension_exists) = match self.composite_host.as_ref() {
            Some(host) => {
                let exists = extension_id.as_deref().is_none_or(|ext_id| {
                    host.contributions()
                        .entries
                        .iter()
                        .any(|entry| entry.extension_id == ext_id)
                });
                (Some(host.current_generation()), exists)
            }
            None => (None, extension_id.is_none()),
        };
        #[cfg(not(feature = "extensions"))]
        let (active_generation, extension_exists): (Option<u64>, bool) =
            (None, extension_id.is_none());

        if let Some(ext_id) = extension_id.as_deref()
            && !extension_exists
        {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "suspension interaction `{interaction_id}` extension `{ext_id}` is no longer loaded"
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "extension_not_found",
                "extension_id": ext_id,
            })));
        }

        if let Some(recorded_gen) = extension_generation
            && active_generation != Some(recorded_gen)
        {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "suspension interaction `{interaction_id}` extension generation {recorded_gen} is stale"
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "stale_extension_generation",
                "recorded_generation": recorded_gen,
                "active_generation": active_generation,
            })));
        }

        // 3. Re-evaluate the session's current PermissionPolicy for ALL THREE
        //    suspension kinds and fail closed when policy denies or when an
        //    unconfirmed `Ask` has no broker authorization.
        let audit_tool_name = resolved_tool_name
            .clone()
            .unwrap_or_else(|| "suspended_tool".to_string());
        let origin = extension_id
            .as_ref()
            .map(|id| ToolOrigin::extension(id.clone()))
            .or_else(|| self.tool_origins.get(&audit_tool_name).cloned());
        let annotations = self
            .tools
            .iter()
            .find(|tool| tool.name() == audit_tool_name)
            .map(|tool| tool.annotations())
            .unwrap_or_default();
        let mut req = PermissionRequest::new(
            tool_call_id.clone(),
            audit_tool_name.clone(),
            call_args.cloned().unwrap_or_else(|| serde_json::json!({})),
            self.permission_mode.clone(),
            annotations.read_only_hint,
        )
        .with_annotations(annotations)
        .with_execution(execution.clone());
        if !effective_digest.is_empty() {
            req.argument_digest = effective_digest.clone();
        }
        if let Some(origin_val) = origin.clone() {
            req = req.with_origin(origin_val);
        }
        if let Some(gen_id) = extension_generation {
            req = req.with_extension_generation(gen_id);
        }

        let decision = self.current_permission_policy().evaluate(&req);
        let is_user_denial = matches!(resolution, InteractionResolution::Denied { .. });
        let is_denied_by_policy = matches!(decision, PermissionDecision::Deny { .. });
        let is_unbrokered_ask = matches!(decision, PermissionDecision::Ask { .. })
            && !(is_confirmation
                && matches!(
                    resolution,
                    InteractionResolution::Approved | InteractionResolution::ApprovedAlways
                ));
        let outcome = if is_user_denial {
            "resume_user_denied"
        } else if is_denied_by_policy {
            "resume_denied_by_policy"
        } else if is_unbrokered_ask {
            "resume_ask_unbrokered_denied"
        } else {
            match &resolution {
                InteractionResolution::Approved | InteractionResolution::ApprovedAlways => {
                    "resume_allowed"
                }
                InteractionResolution::Answered { .. } => "resume_answered",
                InteractionResolution::Denied { .. } => "resume_user_denied",
            }
        };
        let audit = ApprovalAuditEvent {
            execution: execution.clone(),
            frame: ExecutionFrame::Operation {
                kind: OperationKind::Tool,
                attempt: next_attempt,
            },
            tool_name: audit_tool_name.clone(),
            origin,
            argument_digest: req.argument_digest.clone(),
            reason: Some(ApprovalReason::HostPolicy),
            decision: decision.clone(),
            decision_source: DecisionSource::Policy,
            scope: None,
            expires_at_ms: None,
            outcome: Some(outcome.to_string()),
        };
        self.services.emit_approval_audit(&audit);

        if !is_user_denial {
            match decision {
                PermissionDecision::Deny { reason } => {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "suspension resume for `{audit_tool_name}` denied by current policy: {reason}"
                        ),
                    )
                    .with_retryable(false));
                }
                PermissionDecision::Ask { reason } if is_unbrokered_ask => {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "suspension resume for `{audit_tool_name}` requires approval: {reason}"
                        ),
                    )
                    .with_retryable(false));
                }
                _ => {}
            }
        }

        self.commit_entries(
            vec![EntryKind::SuspensionResolved {
                execution: execution.clone(),
                interaction_id: interaction_id.to_string(),
                resolution: resolution.clone(),
                grant_ref: None,
            }],
            DurabilityLevel::PowerLoss,
        )?;

        let mut prior_resolutions = resolved_by_op.remove(&operation_id).unwrap_or_default();
        prior_resolutions.push(SuspensionResolutionEntry {
            interaction_id: interaction_id.to_string(),
            resolution: resolution.clone(),
        });
        let checkpoint = request.checkpoint().cloned();
        let tool_arguments = call_args.cloned().unwrap_or_else(|| serde_json::json!({}));

        let op_execution = if execution.operation_id.is_some() {
            execution
        } else {
            execution.for_operation(operation_id.clone())
        };
        Ok(SuspensionResumePlan {
            execution: op_execution,
            interaction_id: interaction_id.to_string(),
            tool_call_id,
            tool_name: resolved_tool_name,
            tool_arguments,
            operation_id,
            next_attempt,
            argument_digest: if effective_digest.is_empty() {
                None
            } else {
                Some(effective_digest)
            },
            request,
            resolution,
            prior_resolutions,
            checkpoint,
        })
    }

    /// Resolve a durable `SuspensionRecord`, re-enter the suspended tool call
    /// with its [`ToolResumeContext`] (carrying prior resolutions and opaque
    /// checkpoint), persist its result (or a new `SuspensionRecord` if it
    /// suspends again), and continue the assistant loop once all tool calls in
    /// the pending batch are resolved.
    ///
    /// Denied resolutions append an error `ToolResult` for the suspended call
    /// without invoking the tool body and then continue the loop (unless other
    /// suspensions from the same batch remain pending).
    pub async fn resume_suspension<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        interaction_id: &str,
        resolution: InteractionResolution,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let plan = self.prepare_suspension_resume(interaction_id, resolution)?;
        self.execute_prepared_suspension(plan, cancel, on_event)
            .await
    }

    /// Execute an already-validated and committed [`SuspensionResumePlan`]:
    /// closes denied calls with an error `ToolResult`, or re-enters the
    /// suspended tool call with its [`ToolResumeContext`] and continues the
    /// assistant loop once all sibling suspensions settle.
    pub async fn execute_prepared_suspension<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        plan: SuspensionResumePlan,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let resolution = plan.resolution.clone();
        let sink = self.services.event_sink();
        let mut emit = |event: &AgentEvent| {
            on_event(event);
            if let Some(sink) = &sink {
                sink.on_event(event);
            }
        };

        let tool_name = plan
            .tool_name
            .clone()
            .unwrap_or_else(|| "suspended_tool".to_string());

        if let InteractionResolution::Denied { reason } = &resolution {
            let msg = reason
                .clone()
                .unwrap_or_else(|| "suspended tool call denied by user".to_string());
            let result = ToolResult::error_kind(ErrorKind::Permission, msg);
            self.commit_entries(
                vec![EntryKind::Message {
                    message: Message::tool_results(vec![ContentBlock::tool_result(
                        plan.tool_call_id.clone(),
                        Some(tool_name.clone()),
                        result.content.clone(),
                        true,
                    )]),
                }],
                DurabilityLevel::PowerLoss,
            )?;
            emit(&AgentEvent::ToolExecutionEnd {
                tool_call_id: plan.tool_call_id,
                tool_name,
                result,
                is_error: true,
            });
        } else {
            let loaded_session = self.load_session()?;
            let (replayed_state, replayed_rev) = replay_branch_state(&loaded_session)?;
            let invocation_state = InvocationStateStore::new();
            let state_accessor = Arc::new(RuntimeStateAccessor::new(
                replayed_state,
                replayed_rev,
                self.services.host_state_backend(),
                invocation_state,
            ));
            let exec_services = Arc::new(
                RuntimeExecutionServices::new("runtime", self.services.clock())
                    .with_artifacts(self.services.artifact_facade()),
            );
            let identity = InvocationIdentity::root(
                self.session_id.clone(),
                "runtime",
                plan.execution.invocation_id.clone(),
                ExecutionTrigger::Custom("resume_suspension".to_string()),
            )
            .with_branch(Some(self.branch_id.clone()));
            let invocation_ctx = InvocationContext::new(
                identity,
                ExecutionControl::new(cancel.clone()),
                exec_services,
                state_accessor.clone(),
                AgentInput::default(),
            );
            let lease = self.writer_lease();
            let op_port: Arc<dyn OperationCommitPort> = Arc::new(RuntimeOperationCommitPort::new(
                Arc::clone(&self.raw_store),
                self.session_id.clone(),
                self.branch_id.clone(),
                lease.clone(),
            ));
            let effect_port: Arc<dyn EffectCommitPort> = Arc::new(RuntimeEffectCommitPort::new(
                Arc::clone(&self.raw_store),
                self.session_id.clone(),
                self.branch_id.clone(),
                lease,
                state_accessor,
                self.services.host_state_backend(),
                self.services.clock(),
            ));
            let resume_ctx = ToolResumeContext {
                suspension_id: plan.interaction_id.clone(),
                attempt: plan.next_attempt,
                resolutions: plan.prior_resolutions,
                checkpoint: plan.checkpoint,
            };
            let agent =
                self.agent
                    .with_execution_context(invocation_ctx, Some(op_port), Some(effect_port));
            self.refresh_extension_scope();
            let outcome = agent
                .execute_resumed_tool(
                    plan.tool_call_id.clone(),
                    tool_name.clone(),
                    plan.tool_arguments,
                    plan.execution.clone(),
                    resume_ctx,
                    cancel.clone(),
                    None,
                )
                .await?;
            match outcome {
                ResumedToolOutcome::Suspended { .. } => {
                    emit(&AgentEvent::AgentEnd {
                        reason: AgentEndReason::Suspended,
                    });
                    return Ok(AgentEndReason::Suspended);
                }
                ResumedToolOutcome::Cancelled => {
                    let result =
                        ToolResult::error_kind(ErrorKind::Cancelled, "tool call cancelled");
                    self.commit_entries(
                        vec![EntryKind::Message {
                            message: Message::tool_results(vec![ContentBlock::tool_result(
                                plan.tool_call_id.clone(),
                                Some(tool_name.clone()),
                                result.content.clone(),
                                true,
                            )]),
                        }],
                        DurabilityLevel::PowerLoss,
                    )?;
                    emit(&AgentEvent::ToolExecutionEnd {
                        tool_call_id: plan.tool_call_id,
                        tool_name,
                        result,
                        is_error: true,
                    });
                    emit(&AgentEvent::AgentEnd {
                        reason: AgentEndReason::Cancelled,
                    });
                    return Ok(AgentEndReason::Cancelled);
                }
                ResumedToolOutcome::Completed { result } => {
                    self.commit_entries(
                        vec![EntryKind::Message {
                            message: Message::tool_results(vec![ContentBlock::tool_result(
                                plan.tool_call_id.clone(),
                                Some(tool_name.clone()),
                                result.content.clone(),
                                result.is_error,
                            )]),
                        }],
                        DurabilityLevel::PowerLoss,
                    )?;
                    emit(&AgentEvent::ToolExecutionEnd {
                        tool_call_id: plan.tool_call_id,
                        tool_name,
                        result: result.clone(),
                        is_error: result.is_error,
                    });
                }
            }
        }

        // If sibling suspensions from the same batch are still unresolved, stay
        // suspended until every pending call has settled.
        let reloaded = self.load_session()?;
        if !loom_session::pending_suspensions(&reloaded)?.is_empty() {
            emit(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Suspended,
            });
            return Ok(AgentEndReason::Suspended);
        }

        let cont_identity = InvocationIdentity::root(
            self.session_id.clone(),
            "runtime",
            format!("inv-{}", uuid::Uuid::new_v4().simple()),
            ExecutionTrigger::Custom("resume_suspension".to_string()),
        )
        .with_branch(Some(self.branch_id.clone()))
        .with_parent(
            plan.execution.invocation_id.clone(),
            plan.execution.invocation_id,
        );
        self.run_continuation_turn(cont_identity, cancel, on_event)
            .await
    }
}
