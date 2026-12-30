//! Durable suspension verification, resolution commit, and re-entry execution.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ApprovalAuditEvent, ApprovalReason, CancellationToken,
    ContentBlock, DecisionSource, EffectCommitPort, ErrorKind, ExecutionControl, ExecutionFrame,
    ExecutionRef, ExecutionTrigger, InteractionResolution, InvocationContext, InvocationIdentity,
    LoomError, Message, OperationCommitPort, OperationIntentRecord, OperationKind,
    PermissionDecision, PermissionPolicy, PermissionRequest, ResumedToolOutcome, SuspensionRequest,
    SuspensionResolutionEntry, ToolOrigin, ToolResult, ToolResumeContext,
    canonical_arguments_digest,
};
use loom_session::{DurabilityLevel, EntryKind, replay_branch_state};

use crate::execution::{
    InvocationStateStore, RuntimeEffectCommitPort, RuntimeExecutionServices,
    RuntimeOperationCommitPort, RuntimeStateAccessor,
};

use super::super::RuntimeSession;
use super::SuspensionResumePlan;

struct VerifiedOperationArgs {
    tool_name: Option<String>,
    arguments: serde_json::Value,
    digest: String,
}

fn digest_mismatch_error(
    message: impl Into<String>,
    expected: Option<&str>,
    actual: Option<&str>,
) -> LoomError {
    let mut details = serde_json::Map::new();
    details.insert(
        "code".to_string(),
        serde_json::Value::String("argument_digest_mismatch".to_string()),
    );
    if let Some(expected) = expected {
        details.insert(
            "expected".to_string(),
            serde_json::Value::String(expected.to_string()),
        );
    }
    if let Some(actual) = actual {
        details.insert(
            "actual".to_string(),
            serde_json::Value::String(actual.to_string()),
        );
    }
    LoomError::new(ErrorKind::Conflict, message)
        .with_retryable(false)
        .with_details(serde_json::Value::Object(details))
}

fn verify_suspension_arguments_and_digest(
    interaction_id: &str,
    execution: &ExecutionRef,
    request: &SuspensionRequest,
    matched_intent: Option<&OperationIntentRecord>,
    intent_exists_for_call_or_op: bool,
    call_entry: Option<&(String, serde_json::Value)>,
) -> Result<VerifiedOperationArgs, LoomError> {
    let call_args = call_entry.map(|(_, args)| args);
    let recorded_digest = request.argument_digest();
    let extension_id = request.extension_id();
    let is_confirmation = matches!(request, SuspensionRequest::ConfirmationRequired { .. });

    if let Some(intent) = matched_intent {
        // When a write-ahead OperationIntent exists for this exact
        // (operation_id, attempt), verify every binding field fail-closed:
        // attempt, operation_id, invocation_id, tool_call_id, tool_name,
        // argument_digest, and the committed effective arguments payload.
        if intent.attempt != request.attempt() {
            return Err(digest_mismatch_error(
                format!(
                    "suspension interaction `{interaction_id}` attempt {} disagrees with committed operation intent attempt {}",
                    request.attempt(),
                    intent.attempt
                ),
                Some(&request.attempt().to_string()),
                Some(&intent.attempt.to_string()),
            ));
        }
        if intent.execution.operation_id.as_deref() != Some(request.operation_id()) {
            return Err(digest_mismatch_error(
                format!(
                    "suspension interaction `{interaction_id}` operation_id disagrees with committed operation intent"
                ),
                Some(request.operation_id()),
                intent.execution.operation_id.as_deref(),
            ));
        }
        if intent.execution.invocation_id != execution.invocation_id {
            return Err(digest_mismatch_error(
                format!(
                    "suspension interaction `{interaction_id}` invocation_id disagrees with committed operation intent"
                ),
                Some(&execution.invocation_id),
                Some(&intent.execution.invocation_id),
            ));
        }
        if intent.tool_call_id != request.tool_call_id() {
            return Err(digest_mismatch_error(
                format!(
                    "suspension interaction `{interaction_id}` tool_call_id disagrees with committed operation intent"
                ),
                Some(request.tool_call_id()),
                Some(&intent.tool_call_id),
            ));
        }
        if let Some(req_tool) = request.tool_name()
            && req_tool != intent.tool_name
        {
            return Err(digest_mismatch_error(
                format!(
                    "suspension interaction `{interaction_id}` tool_name `{req_tool}` disagrees with committed operation intent `{}`",
                    intent.tool_name
                ),
                Some(req_tool),
                Some(&intent.tool_name),
            ));
        }
        if intent.argument_digest.trim().is_empty() {
            return Err(digest_mismatch_error(
                format!(
                    "committed operation intent for suspension `{interaction_id}` has an empty argument_digest"
                ),
                None,
                None,
            ));
        }
        let digest = match recorded_digest {
            Some(d) if !d.trim().is_empty() => d,
            _ => {
                return Err(digest_mismatch_error(
                    format!(
                        "suspension interaction `{interaction_id}` is missing required argument_digest"
                    ),
                    None,
                    None,
                ));
            }
        };
        if digest != intent.argument_digest {
            return Err(digest_mismatch_error(
                format!("suspension interaction `{interaction_id}` argument digest mismatch"),
                Some(digest),
                Some(&intent.argument_digest),
            ));
        }

        // Never fall back to raw assistant ToolCall args or `{}` when an
        // OperationIntent's effective arguments are absent (for example after
        // Tier 4 security erasure).
        let Some(effective_args) = &intent.arguments else {
            return Err(digest_mismatch_error(
                format!(
                    "committed operation intent for suspension `{interaction_id}` is missing effective arguments"
                ),
                Some(&intent.argument_digest),
                None,
            ));
        };
        let recomputed = canonical_arguments_digest(effective_args);
        if recomputed != intent.argument_digest {
            return Err(digest_mismatch_error(
                format!("suspension interaction `{interaction_id}` argument digest mismatch"),
                Some(&intent.argument_digest),
                Some(&recomputed),
            ));
        }

        return Ok(VerifiedOperationArgs {
            tool_name: Some(intent.tool_name.clone()),
            arguments: effective_args.clone(),
            digest: intent.argument_digest.clone(),
        });
    }

    if intent_exists_for_call_or_op {
        // An OperationIntent exists for this tool_call_id or operation_id, but
        // not for this exact (operation_id, attempt). Fail closed rather than
        // falling back to another attempt or raw pre-rewrite ToolCall args.
        return Err(digest_mismatch_error(
            format!(
                "suspension interaction `{interaction_id}` has no matching committed operation intent for operation `{}` attempt {}",
                request.operation_id(),
                request.attempt()
            ),
            recorded_digest,
            None,
        ));
    }

    if let (Some(req_tool), Some((call_name, _))) = (request.tool_name(), call_entry)
        && req_tool != call_name
    {
        return Err(digest_mismatch_error(
            format!(
                "suspension interaction `{interaction_id}` tool_name `{req_tool}` disagrees with tool call `{call_name}`"
            ),
            Some(req_tool),
            Some(call_name),
        ));
    }

    let effective_args = call_args.cloned().unwrap_or_else(|| serde_json::json!({}));
    let resolved_tool_name = request
        .tool_name()
        .map(str::to_string)
        .or_else(|| call_entry.map(|(name, _)| name.clone()));
    let effective_digest = match recorded_digest {
        Some(digest) if digest.trim().is_empty() => {
            return Err(digest_mismatch_error(
                format!("suspension interaction `{interaction_id}` has an empty argument_digest"),
                None,
                None,
            ));
        }
        Some(digest) => {
            let recomputed = canonical_arguments_digest(&effective_args);
            if recomputed != digest {
                return Err(digest_mismatch_error(
                    format!("suspension interaction `{interaction_id}` argument digest mismatch"),
                    Some(digest),
                    Some(&recomputed),
                ));
            }
            digest.to_string()
        }
        None if is_confirmation || call_args.is_some() || extension_id.is_some() => {
            return Err(digest_mismatch_error(
                format!(
                    "suspension interaction `{interaction_id}` is missing required argument_digest"
                ),
                None,
                None,
            ));
        }
        None => String::new(),
    };

    Ok(VerifiedOperationArgs {
        tool_name: resolved_tool_name,
        arguments: effective_args,
        digest: effective_digest,
    })
}

impl RuntimeSession {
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
        let mut intents_by_op_attempt: BTreeMap<(String, u32), OperationIntentRecord> =
            BTreeMap::new();
        let mut ops_with_intent: BTreeSet<String> = BTreeSet::new();
        let mut call_ids_with_intent: BTreeSet<String> = BTreeSet::new();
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
                    if !intent.tool_call_id.is_empty() {
                        call_ids_with_intent.insert(intent.tool_call_id.clone());
                    }
                    if let Some(op_id) = &intent.execution.operation_id {
                        let slot = max_attempt_by_op.entry(op_id.clone()).or_insert(0);
                        *slot = (*slot).max(intent.attempt);
                        ops_with_intent.insert(op_id.clone());
                        intents_by_op_attempt
                            .insert((op_id.clone(), intent.attempt), intent.clone());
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
        let is_expired = matches!(
            &request,
            SuspensionRequest::CredentialRequired {
                remaining_timeout_ms: Some(0),
                ..
            } | SuspensionRequest::ConfirmationRequired {
                remaining_timeout_ms: Some(0),
                ..
            } | SuspensionRequest::UserInput {
                remaining_timeout_ms: Some(0),
                ..
            }
        );
        if is_expired {
            return Err(LoomError::new(
                ErrorKind::SuspensionExpired,
                format!("suspension interaction expired: {interaction_id}"),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({ "code": "suspension_expired" })));
        }

        let operation_id = request.operation_id().to_string();
        let next_attempt = max_attempt_by_op
            .get(&operation_id)
            .copied()
            .unwrap_or_else(|| request.attempt())
            .saturating_add(1);

        let tool_call_id = request.tool_call_id().to_string();
        let call_entry = tool_calls_by_id.get(&tool_call_id);
        let matched_intent = intents_by_op_attempt.get(&(operation_id.clone(), request.attempt()));
        let intent_exists_for_call_or_op =
            ops_with_intent.contains(&operation_id) || call_ids_with_intent.contains(&tool_call_id);
        let extension_id = request.extension_id().map(str::to_string);
        let extension_generation = request.extension_generation();
        let is_confirmation = matches!(request, SuspensionRequest::ConfirmationRequired { .. });

        // 1. Verify argument digest and resolve committed effective arguments
        //    for ALL THREE suspension kinds.
        let verified = verify_suspension_arguments_and_digest(
            interaction_id,
            &execution,
            &request,
            matched_intent,
            intent_exists_for_call_or_op,
            call_entry,
        )?;
        let resolved_tool_name = verified.tool_name;
        let effective_args = verified.arguments;
        let effective_digest = verified.digest;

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
        //    suspension kinds using the effective committed arguments and fail
        //    closed when policy denies or when an unconfirmed `Ask` has no
        //    broker authorization.
        let audit_tool_name = resolved_tool_name
            .clone()
            .unwrap_or_else(|| "suspended_tool".to_string());
        let active_tool = self
            .toolkit
            .active_tools()
            .into_iter()
            .find(|tool| tool.name() == audit_tool_name)
            .or_else(|| {
                self.tools
                    .iter()
                    .find(|tool| tool.name() == audit_tool_name)
                    .cloned()
            });
        let origin = extension_id
            .as_ref()
            .map(|id| ToolOrigin::extension(id.clone()))
            .or_else(|| self.toolkit.origin_of(&audit_tool_name))
            .or_else(|| self.tool_origins.get(&audit_tool_name).cloned());
        let (annotations, is_read_only) = active_tool
            .as_ref()
            .map(|tool| (tool.annotations(), tool.is_read_only()))
            .unwrap_or_else(|| (loom_core::ToolAnnotations::default(), false));
        let mut req = PermissionRequest::new(
            tool_call_id.clone(),
            audit_tool_name.clone(),
            effective_args.clone(),
            self.permission_mode.clone(),
            is_read_only,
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
        let is_denied_by_policy = decision.is_denied();
        let is_unbrokered_ask = matches!(decision, PermissionDecision::Ask { .. })
            && !(is_confirmation
                && matches!(
                    resolution,
                    InteractionResolution::Approved { .. } | InteractionResolution::ApprovedAlways
                ));
        let outcome = if is_user_denial {
            "resume_user_denied"
        } else if is_denied_by_policy {
            "resume_denied_by_policy"
        } else if is_unbrokered_ask {
            "resume_ask_unbrokered_denied"
        } else {
            match &resolution {
                InteractionResolution::Approved { .. } | InteractionResolution::ApprovedAlways => {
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
                PermissionDecision::UserRejected { reason } => {
                    return Err(LoomError::new(
                        ErrorKind::UserRejected,
                        format!(
                            "suspension resume for `{audit_tool_name}` rejected by user: {reason}"
                        ),
                    )
                    .with_retryable(false));
                }
                PermissionDecision::TimedOut { reason } => {
                    return Err(LoomError::new(
                        ErrorKind::ApprovalTimeout,
                        format!(
                            "suspension resume for `{audit_tool_name}` approval timed out: {reason}"
                        ),
                    )
                    .with_retryable(false));
                }
                PermissionDecision::Ask { reason, .. } if is_unbrokered_ask => {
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
            tool_arguments: effective_args,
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
        let mut forward = |env: &loom_core::AgentEventEnvelope| on_event(&env.event);
        self.execute_prepared_suspension_envelopes(plan, cancel, &mut forward)
            .await
    }

    pub async fn execute_prepared_suspension_envelopes<
        F: FnMut(&loom_core::AgentEventEnvelope) + ?Sized,
    >(
        &mut self,
        plan: SuspensionResumePlan,
        cancel: CancellationToken,
        on_envelope: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let resolution = plan.resolution.clone();
        let tool_exec_ref = plan.execution.clone();
        let tool_frame = loom_core::ExecutionFrame::Operation {
            kind: loom_core::OperationKind::Tool,
            attempt: plan.next_attempt,
        };
        let inv_exec_ref = loom_core::ExecutionRef::new(
            self.session_id.clone(),
            "runtime",
            plan.execution.invocation_id.clone(),
        )
        .with_branch(plan.execution.branch_id.clone());
        let sink = self.services.event_sink();
        let mut emit = |execution: &loom_core::ExecutionRef,
                        frame: loom_core::ExecutionFrame,
                        event: AgentEvent| {
            let env = loom_core::AgentEventEnvelope {
                execution: execution.clone(),
                frame,
                event,
            };
            on_envelope(&env);
            if let Some(sink) = &sink {
                sink.on_event(&env.event);
            }
        };

        let tool_name = plan
            .tool_name
            .clone()
            .unwrap_or_else(|| "suspended_tool".to_string());

        if let InteractionResolution::Denied { reason } = &resolution {
            let msg = reason
                .clone()
                .unwrap_or_else(|| "suspended tool call rejected by user".to_string());
            let result = ToolResult::synthetic_error_kind(ErrorKind::UserRejected, msg)
                .with_origin(loom_core::FailureOrigin::User)
                .with_side_effect(loom_core::SideEffectState::NotStarted)
                .with_hint("action was rejected by the user and did not run");
            self.commit_entries(
                vec![EntryKind::Message {
                    message: Message::tool_results(vec![ContentBlock::from_tool_result(
                        plan.tool_call_id.clone(),
                        Some(tool_name.clone()),
                        &result,
                    )]),
                }],
                DurabilityLevel::PowerLoss,
            )?;
            emit(
                &tool_exec_ref,
                tool_frame.clone(),
                AgentEvent::ToolExecutionEnd {
                    tool_call_id: plan.tool_call_id,
                    tool_name,
                    result,
                    is_error: true,
                },
            );
        } else {
            if let Some(expected_digest) = plan.argument_digest.as_deref() {
                let actual_digest = canonical_arguments_digest(&plan.tool_arguments);
                if actual_digest != expected_digest {
                    return Err(digest_mismatch_error(
                        format!(
                            "suspension plan `{}` tool_arguments digest mismatch before re-entry",
                            plan.interaction_id
                        ),
                        Some(expected_digest),
                        Some(&actual_digest),
                    ));
                }
            }
            let loaded_session = self.load_session()?;
            let branch_id = self.update_branch_from_snapshot(&loaded_session.branch_id);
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
            .with_branch(Some(branch_id.clone()));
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
                branch_id.clone(),
                lease.clone(),
            ));
            let effect_port: Arc<dyn EffectCommitPort> = Arc::new(RuntimeEffectCommitPort::new(
                Arc::clone(&self.raw_store),
                self.session_id.clone(),
                branch_id,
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
                    emit(
                        &inv_exec_ref,
                        loom_core::ExecutionFrame::Invocation,
                        AgentEvent::AgentEnd {
                            reason: AgentEndReason::Suspended,
                        },
                    );
                    return Ok(AgentEndReason::Suspended);
                }
                ResumedToolOutcome::Cancelled => {
                    let result = ToolResult::synthetic_error_kind(
                        ErrorKind::Cancelled,
                        "tool call cancelled",
                    )
                    .with_origin(loom_core::FailureOrigin::Harness)
                    .with_side_effect(loom_core::SideEffectState::Unknown)
                    .with_hint("outcome unknown; verify current state before retrying");
                    self.commit_entries(
                        vec![EntryKind::Message {
                            message: Message::tool_results(vec![ContentBlock::from_tool_result(
                                plan.tool_call_id.clone(),
                                Some(tool_name.clone()),
                                &result,
                            )]),
                        }],
                        DurabilityLevel::PowerLoss,
                    )?;
                    emit(
                        &tool_exec_ref,
                        tool_frame.clone(),
                        AgentEvent::ToolExecutionEnd {
                            tool_call_id: plan.tool_call_id,
                            tool_name,
                            result,
                            is_error: true,
                        },
                    );
                    emit(
                        &inv_exec_ref,
                        loom_core::ExecutionFrame::Invocation,
                        AgentEvent::AgentEnd {
                            reason: AgentEndReason::Cancelled,
                        },
                    );
                    return Ok(AgentEndReason::Cancelled);
                }
                ResumedToolOutcome::Completed { result } => {
                    self.commit_entries(
                        vec![EntryKind::Message {
                            message: Message::tool_results(vec![ContentBlock::from_tool_result(
                                plan.tool_call_id.clone(),
                                Some(tool_name.clone()),
                                &result,
                            )]),
                        }],
                        DurabilityLevel::PowerLoss,
                    )?;
                    emit(
                        &tool_exec_ref,
                        tool_frame.clone(),
                        AgentEvent::ToolExecutionEnd {
                            tool_call_id: plan.tool_call_id,
                            tool_name,
                            result: result.clone(),
                            is_error: result.is_error,
                        },
                    );
                }
            }
        }

        // If sibling suspensions from the same batch are still unresolved, stay
        // suspended until every pending call has settled.
        let reloaded = self.load_session()?;
        let branch_id = self.update_branch_from_snapshot(&reloaded.branch_id);
        if !loom_session::pending_suspensions(&reloaded)?.is_empty() {
            emit(
                &inv_exec_ref,
                loom_core::ExecutionFrame::Invocation,
                AgentEvent::AgentEnd {
                    reason: AgentEndReason::Suspended,
                },
            );
            return Ok(AgentEndReason::Suspended);
        }

        let cont_identity = InvocationIdentity::root(
            self.session_id.clone(),
            "runtime",
            format!("inv-{}", uuid::Uuid::new_v4().simple()),
            ExecutionTrigger::Custom("resume_suspension".to_string()),
        )
        .with_branch(Some(branch_id))
        .with_parent(
            plan.execution.invocation_id.clone(),
            plan.execution.invocation_id,
        );
        self.run_continuation_turn_envelopes(cont_identity, cancel, on_envelope)
            .await
    }
}
