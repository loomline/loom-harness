//! Sequential preflight phase for tool calls: argument validation/coercion,
//! `before_tool_call` hooks, permission policy evaluation, and either inline
//! broker waiting or durable `ConfirmationRequired` suspension creation.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::Either;

use crate::agent::AgentConfig;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::error_records::{FailureOrigin, SideEffectState};
use crate::execution::{
    ExecutionFrame, ExecutionRef, OperationKind, SuspensionHeader, SuspensionRequest,
};
use crate::guard::{guard_hook, guard_sync, guarded};
use crate::hooks::{HookRegistry, ToolCallContext, ToolCallPayload, ToolGate};
use crate::message::ToolResult;
use crate::middleware::MiddlewareRegistry;
use crate::observability::redact_text;
use crate::permission::{
    ApprovalMode, ApprovalReason, PermissionBroker, PermissionDecision, PermissionRequest,
};
use crate::tool::{ExecutionMode, Tool, ToolAnnotations, ToolOrigin};
use crate::tool_validate::validate_tool_arguments;

/// Owned snapshot of everything a tool call needs so concurrent calls can each
/// own an independent future.
#[derive(Clone)]
pub(crate) struct ToolExec {
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) origins: HashMap<String, ToolOrigin>,
    pub(crate) hooks: HookRegistry,
    pub(crate) middlewares: MiddlewareRegistry,
    pub(crate) config: AgentConfig,
    pub(crate) cancel: CancellationToken,
    pub(crate) nested_depth: usize,
    pub(crate) invocation: crate::execution::InvocationContext,
    pub(crate) operation_commit: Option<Arc<dyn crate::execution::OperationCommitPort>>,
    pub(crate) effect_commit: Option<Arc<dyn crate::execution::EffectCommitPort>>,
    pub(crate) resume_contexts: HashMap<String, crate::execution::ToolResumeContext>,
}

/// Canonical tool identity captured after preflight, `before_tool_call`
/// re-validation, and permission gating. Verified immediately before the tool
/// body executes so post-approval middleware mutations fail closed.
#[derive(Debug, Clone)]
pub(crate) struct ApprovedCall {
    pub(crate) tool_name: String,
    pub(crate) digest: String,
}

/// Result of the sequential preflight phase for one tool call.
pub(crate) enum PreflightOutcome {
    Execute {
        tool: Arc<dyn Tool>,
        call: ToolCallContext,
        sequential: bool,
        approved: ApprovedCall,
    },
    Suspend {
        tool: Arc<dyn Tool>,
        call: ToolCallContext,
        approved: ApprovedCall,
        request: SuspensionRequest,
    },
    Result {
        result: ToolResult,
    },
    Abort {
        error: LoomError,
    },
    Cancelled,
}

enum BrokerOutcome {
    Allow,
    Deny(String),
    UserRejected(String),
    TimedOut(String),
    Ask(String),
    Cancelled,
    Failed(LoomError),
}

fn permission_request(
    ctx: &ToolCallContext,
    config: &AgentConfig,
    is_read_only: bool,
    annotations: ToolAnnotations,
    operation_execution: &ExecutionRef,
    origin: Option<ToolOrigin>,
) -> PermissionRequest {
    let mut request = PermissionRequest::new(
        ctx.call_id.clone(),
        ctx.tool_name.clone(),
        ctx.arguments().clone(),
        config.permission_mode.clone(),
        is_read_only,
    )
    .with_annotations(annotations)
    .with_execution(operation_execution.clone());
    if request.operation_id.is_empty() {
        request.operation_id = ctx.call_id.clone();
    }
    if let Some(origin) = origin {
        request = request.with_origin(origin);
    }
    request
}

async fn await_broker(
    broker: &dyn PermissionBroker,
    request: &PermissionRequest,
    cancel: &CancellationToken,
) -> BrokerOutcome {
    // `select` is left-biased; an already-cancelled token must win over a
    // broker future that is ready immediately.
    if cancel.is_cancelled() {
        return BrokerOutcome::Cancelled;
    }
    let approval = guarded(ErrorPhase::Tool, "permission broker", async {
        broker.request_approval(request).await
    });
    futures::pin_mut!(approval);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(approval, cancel_fut).await {
        Either::Left((Ok(decision), _)) => match decision {
            PermissionDecision::Allow => BrokerOutcome::Allow,
            PermissionDecision::Deny { reason } => BrokerOutcome::Deny(reason),
            PermissionDecision::UserRejected { reason } => BrokerOutcome::UserRejected(reason),
            PermissionDecision::TimedOut { reason } => BrokerOutcome::TimedOut(reason),
            PermissionDecision::Ask { reason, .. } => BrokerOutcome::Ask(reason),
        },
        Either::Left((Err(error), _)) => BrokerOutcome::Failed(error),
        Either::Right((_, _)) => BrokerOutcome::Cancelled,
    }
}

fn denied(reason: impl AsRef<str>) -> ToolResult {
    ToolResult::error_kind(
        ErrorKind::Permission,
        format!("tool call denied: {}", reason.as_ref()),
    )
}

fn user_rejected(reason: impl AsRef<str>) -> ToolResult {
    ToolResult::error_kind(
        ErrorKind::UserRejected,
        format!("tool call rejected by user: {}", reason.as_ref()),
    )
    .with_origin(FailureOrigin::User)
    .with_side_effect(SideEffectState::NotStarted)
    .with_hint("action was rejected by the user and did not run")
}

fn approval_timed_out(reason: impl AsRef<str>) -> ToolResult {
    let error = LoomError::new(
        ErrorKind::ApprovalTimeout,
        format!("approval timed out: {}", reason.as_ref()),
    )
    .with_retryable(false)
    .with_details(serde_json::json!({ "code": "approval_timeout" }));
    ToolResult::with_error(error.clone(), error.message)
        .with_origin(FailureOrigin::Harness)
        .with_side_effect(SideEffectState::NotStarted)
        .with_hint(
            "approval deadline expired before a response arrived; request again if still needed",
        )
}

fn tool_unavailable(state: &str, reason: &str) -> ToolResult {
    let message = format!("tool unavailable in state `{state}`: {reason}");
    let error = LoomError::new(ErrorKind::ToolUnavailable, message.clone())
        .with_retryable(false)
        .with_phase(ErrorPhase::Hook)
        .with_details(serde_json::json!({
            "code": "tool_unavailable_in_state",
            "state": state,
        }));
    ToolResult::with_error(error, message)
        .with_origin(FailureOrigin::Harness)
        .with_side_effect(SideEffectState::NotStarted)
        .with_hint(format!(
            "tool is temporarily unavailable while state `{state}` is active; use an allowed tool or wait for the state to change"
        ))
}

fn approval_required(reason: &str) -> ToolResult {
    denied(format!("approval required: {reason}"))
}

fn unknown_tool(name: &str) -> ToolResult {
    ToolResult::error_kind(ErrorKind::InvalidRequest, format!("unknown tool: {name}"))
}

fn confirmation_suspension(
    request: &PermissionRequest,
    attempt: u32,
    reason_text: &str,
) -> SuspensionRequest {
    let scope_options = if request.approval_mode == ApprovalMode::UserOnce {
        vec!["once".to_string()]
    } else {
        Vec::new()
    };
    let extension_id = match &request.origin {
        Some(ToolOrigin::Extension(id)) => Some(id.clone()),
        _ => None,
    };
    let checkpoint = if request.approval_mode == ApprovalMode::UserOnce
        || request.execution_scope.is_some()
        || request.execution_scope_label.is_some()
    {
        Some(serde_json::json!({
            "approval_mode": request.approval_mode,
            "execution_scope": request.execution_scope,
            "execution_scope_label": request.execution_scope_label,
        }))
    } else {
        None
    };
    SuspensionRequest::ConfirmationRequired {
        header: SuspensionHeader {
            interaction_id: format!("confirm-{}-{attempt}", request.operation_id),
            tool_call_id: request.call_id.clone(),
            operation_id: request.operation_id.clone(),
            attempt,
            argument_digest: Some(request.argument_digest.clone()),
            extension_id,
            extension_generation: request.extension_generation,
            checkpoint,
            ..SuspensionHeader::default()
        },
        tool_name: request.tool_name.clone(),
        reason: redact_text(reason_text),
        suggestions: request.suggestions.clone(),
        scope_options,
    }
}

/// Coerce and validate the arguments against the tool's JSON Schema. The
/// coercion pass writes its result back into `arguments` so hooks, permission
/// checks, and execution all observe the same normalized value.
pub(crate) fn coerce_and_validate(
    tool: &Arc<dyn Tool>,
    tool_name: &str,
    arguments: &mut serde_json::Value,
) -> Option<ToolResult> {
    let schema = match guard_sync(ErrorPhase::Tool, "tool parameters", || tool.parameters()) {
        Ok(schema) => schema,
        Err(error) => {
            return Some(ToolResult::with_error(
                error.clone(),
                format!("tool parameters error: {error}"),
            ));
        }
    };
    match validate_tool_arguments(tool_name, &schema, arguments.clone()) {
        Ok(coerced) => {
            *arguments = coerced;
            None
        }
        Err(error) => Some(ToolResult::with_error(error.clone(), error.message)),
    }
}

async fn broker_decision(
    broker: &Arc<dyn PermissionBroker>,
    request: &PermissionRequest,
    cancel: &CancellationToken,
) -> Result<(), Box<PreflightOutcome>> {
    match await_broker(broker.as_ref(), request, cancel).await {
        BrokerOutcome::Allow => Ok(()),
        BrokerOutcome::Deny(reason) => Err(Box::new(PreflightOutcome::Result {
            result: denied(&reason),
        })),
        BrokerOutcome::UserRejected(reason) => Err(Box::new(PreflightOutcome::Result {
            result: user_rejected(&reason),
        })),
        BrokerOutcome::TimedOut(reason) => Err(Box::new(PreflightOutcome::Result {
            result: approval_timed_out(&reason),
        })),
        BrokerOutcome::Ask(reason) => Err(Box::new(PreflightOutcome::Result {
            result: approval_required(&reason),
        })),
        BrokerOutcome::Cancelled => {
            cancel.cancel();
            Err(Box::new(PreflightOutcome::Cancelled))
        }
        BrokerOutcome::Failed(error) => Err(Box::new(PreflightOutcome::Result {
            result: ToolResult::with_error(
                error.clone(),
                format!("permission broker error: {error}"),
            ),
        })),
    }
}

pub(crate) fn build_payload(
    ctx: &ToolCallContext,
    tool: &Arc<dyn Tool>,
    origins: &HashMap<String, ToolOrigin>,
) -> Result<ToolCallPayload, LoomError> {
    let spec = guard_sync(ErrorPhase::Tool, "tool spec", || tool.spec())?;
    let read_only = guard_sync(ErrorPhase::Tool, "tool read-only", || tool.is_read_only())?;
    let origin = origins.get(&ctx.tool_name).cloned();
    Ok(ToolCallPayload::from_context(ctx, spec, origin, read_only))
}

fn refresh_payload(
    payload: &mut ToolCallPayload,
    tools: &[Arc<dyn Tool>],
    origins: &HashMap<String, ToolOrigin>,
) -> Result<(), LoomError> {
    if let Some(tool) = tools.iter().find(|tool| tool.name() == payload.tool_name) {
        let spec = guard_sync(ErrorPhase::Tool, "tool spec", || tool.spec())?;
        let read_only = guard_sync(ErrorPhase::Tool, "tool read-only", || tool.is_read_only())?;
        payload.origin = origins.get(&payload.tool_name).cloned();
        payload.namespace = spec.namespace.clone();
        payload.exposure = spec.exposure;
        payload.annotations = spec.annotations.clone();
        payload.read_only = read_only;
        payload.spec = spec;
    }
    Ok(())
}

pub(crate) struct ToolCancelGuard {
    token: CancellationToken,
    armed: bool,
}

impl ToolCancelGuard {
    pub(crate) fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ToolCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

/// Preflight one tool call in assistant source order: resolve the tool,
/// validate and coerce arguments, then run `before_tool_call` hooks and the
/// permission policy/broker (or emit a durable `ConfirmationRequired`
/// suspension when `config.durable_confirmations` is enabled without a
/// synchronous broker). No tool body runs here. Preflight failures become
/// error `ToolResult`s and never invoke `after_tool_call`.
pub(crate) async fn preflight_tool_call(
    exec: &ToolExec,
    call_id: String,
    tool_name: String,
    arguments: serde_json::Value,
    arguments_error: Option<String>,
    operation_execution: &ExecutionRef,
) -> PreflightOutcome {
    let ToolExec {
        tools,
        origins,
        hooks,
        config,
        cancel,
        ..
    } = exec;
    let tool_cancel = cancel.child_token();
    let mut cancel_guard = ToolCancelGuard::new(tool_cancel.clone());
    if tool_cancel.is_cancelled() {
        return PreflightOutcome::Cancelled;
    }
    if let Some(error) = arguments_error {
        cancel_guard.disarm();
        return PreflightOutcome::Result {
            result: ToolResult::error_kind(ErrorKind::InvalidRequest, error),
        };
    }
    let mut ctx = ToolCallContext::new(call_id, tool_name, arguments, tool_cancel.clone());

    let Some(initial_tool) = tools
        .iter()
        .find(|tool| tool.name() == ctx.tool_name)
        .cloned()
    else {
        cancel_guard.disarm();
        return PreflightOutcome::Result {
            result: unknown_tool(&ctx.tool_name),
        };
    };

    let initial_name = ctx.tool_name.clone();
    if let Some(result) = coerce_and_validate(&initial_tool, &initial_name, ctx.arguments_mut()) {
        cancel_guard.disarm();
        return PreflightOutcome::Result { result };
    }
    let original_name = ctx.tool_name.clone();
    let original_arguments = ctx.arguments().clone();
    if tool_cancel.is_cancelled() {
        return PreflightOutcome::Cancelled;
    }

    let mut payload = match build_payload(&ctx, &initial_tool, origins) {
        Ok(payload) => payload,
        Err(error) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: ToolResult::with_error(
                    error.clone(),
                    format!("tool metadata error: {error}"),
                ),
            };
        }
    };
    let attempt = exec
        .resume_contexts
        .get(&ctx.call_id)
        .map_or(1, |r| r.attempt);
    let op_frame = ExecutionFrame::Operation {
        kind: OperationKind::Tool,
        attempt,
    };
    let hook_ctx = exec
        .invocation
        .readonly_with_cancel(op_frame.clone(), tool_cancel.clone())
        .with_execution(operation_execution.clone(), op_frame);
    let hook_result = guard_hook(
        hooks.before_tool_call_with(&hook_ctx, &mut payload, |payload| {
            refresh_payload(payload, tools, origins)
        }),
    )
    .await;
    ctx.tool_name = payload.tool_name;
    *ctx.arguments_mut() = payload.arguments;
    if tool_cancel.is_cancelled() || cancel.is_cancelled() {
        return PreflightOutcome::Cancelled;
    }
    let hook_ask = match hook_result {
        Err(error) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: ToolResult::with_error(error.clone(), format!("tool hook error: {error}")),
            };
        }
        Ok(ToolGate::DenyToModel { reason }) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: denied(&reason),
            };
        }
        Ok(ToolGate::Unavailable { state, reason }) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: tool_unavailable(&state, &reason),
            };
        }
        Ok(ToolGate::AbortRun { reason }) => {
            cancel_guard.disarm();
            return PreflightOutcome::Abort {
                error: LoomError::new(
                    ErrorKind::Permission,
                    format!("tool gate aborted run: {reason}"),
                )
                .with_retryable(false)
                .with_phase(ErrorPhase::Hook)
                .with_details(serde_json::json!({ "code": "tool_gate_abort" })),
            };
        }
        Ok(ToolGate::Ask { reason }) => Some(reason),
        Ok(ToolGate::Allow | ToolGate::Rewrite { .. }) => None,
    };

    let effective_tool = if ctx.tool_name == original_name {
        initial_tool
    } else {
        match tools
            .iter()
            .find(|tool| tool.name() == ctx.tool_name)
            .cloned()
        {
            Some(tool) => tool,
            None => {
                cancel_guard.disarm();
                return PreflightOutcome::Result {
                    result: unknown_tool(&ctx.tool_name),
                };
            }
        }
    };
    if ctx.tool_name != original_name || *ctx.arguments() != original_arguments {
        let effective_name = ctx.tool_name.clone();
        if let Some(result) =
            coerce_and_validate(&effective_tool, &effective_name, ctx.arguments_mut())
        {
            cancel_guard.disarm();
            return PreflightOutcome::Result { result };
        }
    }

    if tool_cancel.is_cancelled() || cancel.is_cancelled() {
        return PreflightOutcome::Cancelled;
    }
    let is_read_only = match guard_sync(ErrorPhase::Tool, "tool read-only", || {
        effective_tool.is_read_only()
    }) {
        Ok(value) => value,
        Err(error) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: ToolResult::with_error(
                    error.clone(),
                    format!("tool metadata error: {error}"),
                ),
            };
        }
    };
    let annotations = match guard_sync(ErrorPhase::Tool, "tool annotations", || {
        effective_tool.annotations()
    }) {
        Ok(value) => value,
        Err(error) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: ToolResult::with_error(
                    error.clone(),
                    format!("tool metadata error: {error}"),
                ),
            };
        }
    };
    let origin = origins.get(&ctx.tool_name).cloned();
    let mut request = permission_request(
        &ctx,
        config,
        is_read_only,
        annotations,
        operation_execution,
        origin,
    );
    let approved = ApprovedCall {
        tool_name: ctx.tool_name.clone(),
        digest: request.argument_digest.clone(),
    };
    let policy_decision = match &config.permission_policy {
        Some(policy) => {
            match guard_sync(ErrorPhase::Tool, "permission policy", || {
                policy.evaluate(&request)
            }) {
                Ok(decision) => decision,
                Err(error) => {
                    cancel_guard.disarm();
                    return PreflightOutcome::Result {
                        result: ToolResult::with_error(
                            error.clone(),
                            format!("permission policy error: {error}"),
                        ),
                    };
                }
            }
        }
        None => PermissionDecision::Allow,
    };
    let ask_plan = match (hook_ask, policy_decision) {
        (_, PermissionDecision::Deny { reason }) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: denied(&reason),
            };
        }
        (_, PermissionDecision::UserRejected { reason }) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: user_rejected(&reason),
            };
        }
        (_, PermissionDecision::TimedOut { reason }) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: approval_timed_out(&reason),
            };
        }
        (
            Some(hook_reason),
            PermissionDecision::Ask {
                reason: policy_reason,
                approval_mode,
                execution_scope,
                execution_scope_label,
            },
        ) => {
            let combined = format!("{hook_reason}; {policy_reason}");
            Some((
                ApprovalReason::PolicyMessage {
                    detail: combined.clone(),
                },
                combined,
                approval_mode,
                execution_scope,
                execution_scope_label,
            ))
        }
        (Some(hook_reason), PermissionDecision::Allow) => Some((
            ApprovalReason::HookAsk {
                source: hook_reason.clone(),
            },
            hook_reason,
            ApprovalMode::Standard,
            None,
            None,
        )),
        (
            None,
            PermissionDecision::Ask {
                reason,
                approval_mode,
                execution_scope,
                execution_scope_label,
            },
        ) => Some((
            ApprovalReason::PolicyMessage {
                detail: reason.clone(),
            },
            reason,
            approval_mode,
            execution_scope,
            execution_scope_label,
        )),
        (None, PermissionDecision::Allow) => None,
    };
    if let Some((
        reason_record,
        reason_text,
        approval_mode,
        execution_scope,
        execution_scope_label,
    )) = ask_plan
    {
        if request.reason.is_none() {
            request.reason = Some(reason_record);
        }
        request.approval_mode = approval_mode;
        if execution_scope.is_some() {
            request.execution_scope = execution_scope;
        }
        if execution_scope_label.is_some() {
            request.execution_scope_label = execution_scope_label;
        }
        if let Some(broker) = &config.permission_broker {
            if let Err(outcome) = broker_decision(broker, &request, &tool_cancel).await {
                if !matches!(*outcome, PreflightOutcome::Cancelled) {
                    cancel_guard.disarm();
                }
                return *outcome;
            }
            if tool_cancel.is_cancelled() || cancel.is_cancelled() {
                return PreflightOutcome::Cancelled;
            }
        } else if config.durable_confirmations {
            cancel_guard.disarm();
            return PreflightOutcome::Suspend {
                tool: effective_tool,
                call: ctx,
                approved,
                request: confirmation_suspension(&request, attempt, &reason_text),
            };
        } else {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: approval_required(&reason_text),
            };
        }
    }
    let sequential = match guard_sync(ErrorPhase::Tool, "tool execution mode", || {
        effective_tool.execution_mode() == ExecutionMode::Sequential
            || !effective_tool.is_concurrency_safe()
    }) {
        Ok(sequential) => sequential,
        Err(error) => {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: ToolResult::with_error(
                    error.clone(),
                    format!("tool metadata error: {error}"),
                ),
            };
        }
    };
    cancel_guard.disarm();
    PreflightOutcome::Execute {
        tool: effective_tool,
        call: ctx,
        sequential,
        approved,
    }
}
