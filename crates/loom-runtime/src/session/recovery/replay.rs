//! Validation and execution of opt-in `ReplaySafe` operation retries during
//! explicit [`RuntimeSession::continue_work`] invocations.

use std::collections::BTreeSet;
use std::sync::Arc;

use loom_core::{
    AgentEvent, AgentInput, ApprovalAuditEvent, ApprovalReason, CancellationToken, ContentBlock,
    DecisionSource, EffectCommitPort, ErrorKind, ExecutionControl, ExecutionFrame,
    ExecutionTrigger, InvocationContext, InvocationIdentity, LoomError, Message,
    OperationCommitPort, OperationIntentRecord, OperationKind, PermissionDecision,
    PermissionPolicy, PermissionRequest, ReplaySafety, ResumedToolOutcome, Tool, ToolOrigin,
    ToolResumeContext, canonical_arguments_digest,
};
use loom_session::{DurabilityLevel, EntryKind, replay_branch_state};

use crate::execution::{
    InvocationStateStore, RuntimeEffectCommitPort, RuntimeExecutionServices,
    RuntimeOperationCommitPort, RuntimeStateAccessor,
};

use super::super::RuntimeSession;

pub(super) struct PreparedReplayRetry {
    pub(super) intent: OperationIntentRecord,
    pub(super) arguments: serde_json::Value,
    pub(super) idempotency_key: String,
    pub(super) next_attempt: u32,
}

pub(super) fn validate_replay_safe_retries(
    session: &RuntimeSession,
    candidates: &[OperationIntentRecord],
) -> Result<Vec<PreparedReplayRetry>, LoomError> {
    let mut prepared = Vec::with_capacity(candidates.len());
    for intent in candidates {
        let ReplaySafety::ReplaySafe { idempotency_key } = &intent.replay_safety else {
            continue;
        };
        if idempotency_key.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "replay-safe intent for `{}` has an empty idempotency_key",
                    intent.tool_name
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "missing_idempotency_key",
                "tool_name": intent.tool_name,
            })));
        }

        let active_tool: Option<Arc<dyn Tool>> = session
            .toolkit
            .active_tools()
            .into_iter()
            .find(|tool| tool.name() == intent.tool_name)
            .or_else(|| {
                session
                    .tools
                    .iter()
                    .find(|tool| tool.name() == intent.tool_name)
                    .cloned()
            });
        let Some(tool) = active_tool else {
            return Err(LoomError::new(
                ErrorKind::ToolUnavailable,
                format!(
                    "replay-safe retry denied: tool `{}` is not currently available",
                    intent.tool_name
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "tool_unavailable",
                "tool_name": intent.tool_name,
            })));
        };

        if !matches!(tool.replay_safety(), ReplaySafety::ReplaySafe { .. }) {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "replay-safe retry denied: tool `{}` is no longer marked replay_safe",
                    intent.tool_name
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "not_replay_safe",
                "tool_name": intent.tool_name,
            })));
        }

        if intent.argument_digest.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "replay-safe intent for `{}` is missing argument_digest",
                    intent.tool_name
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "argument_digest_mismatch",
                "tool_name": intent.tool_name,
            })));
        }
        let Some(arguments) = &intent.arguments else {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "replay-safe intent for `{}` is missing effective arguments",
                    intent.tool_name
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "argument_digest_mismatch",
                "expected": intent.argument_digest,
            })));
        };
        let actual_digest = canonical_arguments_digest(arguments);
        if actual_digest != intent.argument_digest {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "replay-safe intent for `{}` argument digest mismatch",
                    intent.tool_name
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "argument_digest_mismatch",
                "expected": intent.argument_digest,
                "actual": actual_digest,
            })));
        }

        let origin = session
            .toolkit
            .origin_of(&intent.tool_name)
            .or_else(|| session.tool_origins.get(&intent.tool_name).cloned())
            .unwrap_or(ToolOrigin::Builtin);
        let next_attempt = intent.attempt.saturating_add(1);
        let mut req = PermissionRequest::new(
            intent.tool_call_id.clone(),
            intent.tool_name.clone(),
            arguments.clone(),
            session.permission_mode.clone(),
            tool.is_read_only(),
        )
        .with_annotations(tool.annotations())
        .with_execution(intent.execution.clone())
        .with_origin(origin.clone());
        req.argument_digest = intent.argument_digest.clone();
        if let Some(gen_id) = intent.extension_generation {
            req = req.with_extension_generation(gen_id);
        }

        let decision = session.current_permission_policy().evaluate(&req);
        let outcome = match &decision {
            PermissionDecision::Allow => "replay_allowed",
            PermissionDecision::Deny { .. }
            | PermissionDecision::UserRejected { .. }
            | PermissionDecision::TimedOut { .. } => "replay_denied_by_policy",
            PermissionDecision::Ask { .. } => "replay_ask_unbrokered_denied",
        };
        let audit = ApprovalAuditEvent {
            execution: intent.execution.clone(),
            frame: ExecutionFrame::Operation {
                kind: OperationKind::Tool,
                attempt: next_attempt,
            },
            tool_name: intent.tool_name.clone(),
            origin: Some(origin),
            argument_digest: req.argument_digest.clone(),
            reason: Some(ApprovalReason::HostPolicy),
            decision: decision.clone(),
            decision_source: DecisionSource::Policy,
            scope: None,
            expires_at_ms: None,
            outcome: Some(outcome.to_string()),
        };
        session.services.emit_approval_audit(&audit);

        match decision {
            PermissionDecision::Allow => {}
            PermissionDecision::Deny { reason } => {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "replay-safe retry for `{}` denied by current policy: {reason}",
                        intent.tool_name
                    ),
                )
                .with_retryable(false));
            }
            PermissionDecision::UserRejected { reason } => {
                return Err(LoomError::new(
                    ErrorKind::UserRejected,
                    format!(
                        "replay-safe retry for `{}` rejected by user: {reason}",
                        intent.tool_name
                    ),
                )
                .with_retryable(false));
            }
            PermissionDecision::TimedOut { reason } => {
                return Err(LoomError::new(
                    ErrorKind::ApprovalTimeout,
                    format!(
                        "replay-safe retry for `{}` approval timed out: {reason}",
                        intent.tool_name
                    ),
                )
                .with_retryable(false));
            }
            PermissionDecision::Ask { reason, .. } => {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "replay-safe retry for `{}` requires approval: {reason}",
                        intent.tool_name
                    ),
                )
                .with_retryable(false));
            }
        }

        prepared.push(PreparedReplayRetry {
            intent: intent.clone(),
            arguments: arguments.clone(),
            idempotency_key: idempotency_key.clone(),
            next_attempt,
        });
    }
    Ok(prepared)
}

pub(super) async fn execute_replay_safe_retries<F: FnMut(&AgentEvent) + ?Sized>(
    session: &mut RuntimeSession,
    retries: Vec<PreparedReplayRetry>,
    existing_tool_calls: &BTreeSet<String>,
    existing_tool_results: &BTreeSet<String>,
    cancel: &CancellationToken,
    on_event: &mut F,
) -> Result<(Vec<String>, bool), LoomError> {
    if retries.is_empty() {
        return Ok((Vec::new(), false));
    }
    let loaded_session = session.load_session()?;
    let branch_id = session.update_branch_from_snapshot(&loaded_session.branch_id);
    let (replayed_state, replayed_rev) = replay_branch_state(&loaded_session)?;
    let invocation_state = InvocationStateStore::new();
    let state_accessor = Arc::new(RuntimeStateAccessor::new(
        replayed_state,
        replayed_rev,
        session.services.host_state_backend(),
        invocation_state,
    ));
    let exec_services = Arc::new(
        RuntimeExecutionServices::new("runtime", session.services.clock())
            .with_artifacts(session.services.artifact_facade()),
    );
    let lease = session.writer_lease();
    let op_port: Arc<dyn OperationCommitPort> = Arc::new(RuntimeOperationCommitPort::new(
        Arc::clone(&session.raw_store),
        session.session_id.clone(),
        branch_id.clone(),
        lease.clone(),
    ));
    let effect_port: Arc<dyn EffectCommitPort> = Arc::new(RuntimeEffectCommitPort::new(
        Arc::clone(&session.raw_store),
        session.session_id.clone(),
        branch_id.clone(),
        lease,
        state_accessor.clone(),
        session.services.host_state_backend(),
        session.services.clock(),
    ));

    let mut summary_notes = Vec::new();
    let mut new_tool_results = Vec::new();
    let mut recorded_result_ids = existing_tool_results.clone();

    for retry in retries {
        if cancel.is_cancelled() {
            return Ok((summary_notes, true));
        }
        let op_id = retry
            .intent
            .execution
            .operation_id
            .clone()
            .unwrap_or_else(|| retry.intent.tool_call_id.clone());
        let op_exec = if retry.intent.execution.operation_id.is_some() {
            retry.intent.execution.clone()
        } else {
            retry.intent.execution.for_operation(op_id.clone())
        };
        let identity = InvocationIdentity::root(
            session.session_id.clone(),
            "runtime",
            retry.intent.execution.invocation_id.clone(),
            ExecutionTrigger::Custom("continue_work_replay".to_string()),
        )
        .with_branch(Some(branch_id.clone()));
        let invocation_ctx = InvocationContext::new(
            identity,
            ExecutionControl::new(cancel.clone()),
            exec_services.clone(),
            state_accessor.clone(),
            AgentInput::default(),
        );
        let agent = session.agent.with_execution_context(
            invocation_ctx,
            Some(op_port.clone()),
            Some(effect_port.clone()),
        );
        let resume_ctx = ToolResumeContext {
            suspension_id: format!("replay:{op_id}"),
            attempt: retry.next_attempt,
            resolutions: Vec::new(),
            checkpoint: Some(serde_json::json!({
                "idempotency_key": retry.idempotency_key,
            })),
        };
        let outcome = agent
            .execute_resumed_tool(loom_core::ResumedToolRequest {
                call_id: retry.intent.tool_call_id.clone(),
                tool_name: retry.intent.tool_name.clone(),
                arguments: retry.arguments,
                execution: op_exec,
                resume: resume_ctx,
                cancel: cancel.clone(),
                updates: None,
            })
            .await?;
        match outcome {
            ResumedToolOutcome::Completed { result } => {
                on_event(&AgentEvent::ToolExecutionEnd {
                    tool_call_id: retry.intent.tool_call_id.clone(),
                    tool_name: retry.intent.tool_name.clone(),
                    result: result.clone(),
                    is_error: result.is_error,
                });
                if existing_tool_calls.contains(&retry.intent.tool_call_id)
                    && recorded_result_ids.insert(retry.intent.tool_call_id.clone())
                {
                    new_tool_results.push(ContentBlock::from_tool_result(
                        retry.intent.tool_call_id.clone(),
                        Some(retry.intent.tool_name.clone()),
                        &result,
                    ));
                } else {
                    let status = if result.is_error { "error" } else { "ok" };
                    summary_notes.push(format!(
                        "Replayed safe operation `{}` (idempotency_key={}): {status}.",
                        retry.intent.tool_name, retry.idempotency_key
                    ));
                }
            }
            ResumedToolOutcome::Suspended { .. } => {
                summary_notes.push(format!(
                    "Replayed safe operation `{}` suspended and requires interaction.",
                    retry.intent.tool_name
                ));
            }
            ResumedToolOutcome::Cancelled => {
                return Ok((summary_notes, true));
            }
        }
    }

    if !new_tool_results.is_empty() {
        session.commit_entries(
            vec![EntryKind::Message {
                message: Message::tool_results(new_tool_results),
            }],
            DurabilityLevel::PowerLoss,
        )?;
    }

    Ok((summary_notes, false))
}
