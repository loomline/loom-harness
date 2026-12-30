use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::future::Either;
use tracing::Instrument;

use crate::agent::AgentConfig;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::error_records::{FailureOrigin, SideEffectState};
use crate::execution::{
    Deadline, EffectCommitPort, ExecutionEffects, ExecutionFrame, ExecutionRef, InvocationContext,
    OperationCommitPort, OperationKind, PostDeliveryCallbacks, ToolResumeContext,
    canonical_arguments_digest,
};
use crate::guard::{guard_hook, guard_sync, guarded};
use crate::hooks::{HookRegistry, ToolCallContext, ToolCallPayload, ToolGate};
use crate::message::ToolResult;
use crate::middleware::MiddlewareRegistry;
use crate::observability::SPAN_TOOL_CALL;
use crate::permission::{
    ApprovalMode, ApprovalReason, PermissionBroker, PermissionDecision, PermissionRequest,
};
use crate::tool::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolOrigin, ToolUpdateSender,
};
use crate::tool_failure::finalize_body_result;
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
    pub(crate) invocation: InvocationContext,
    pub(crate) operation_commit: Option<Arc<dyn OperationCommitPort>>,
    pub(crate) effect_commit: Option<Arc<dyn EffectCommitPort>>,
    pub(crate) resume_contexts: HashMap<String, ToolResumeContext>,
}

pub(crate) enum ToolOutcome {
    Done {
        result: Box<ToolResult>,
        effects: Box<ExecutionEffects>,
        post_delivery: PostDeliveryCallbacks,
    },
    Cancelled,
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
    Result {
        result: ToolResult,
    },
    Abort {
        error: LoomError,
    },
    Cancelled,
}

enum AfterHookOutcome {
    Done(Result<(), LoomError>),
    TimedOut,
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

fn build_payload(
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

struct ToolCancelGuard {
    token: CancellationToken,
    armed: bool,
}

impl ToolCancelGuard {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn disarm(&mut self) {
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
/// permission policy/broker. No tool body runs here. Preflight failures become
/// error `ToolResult`s and never invoke `after_tool_call` (that hook only sees
/// calls whose tool body actually returned).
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
    // (0) Malformed tool arguments fail immediately before tool lookup,
    // schema validation, before_tool_call hooks, permissions, or execution.
    if let Some(error) = arguments_error {
        cancel_guard.disarm();
        return PreflightOutcome::Result {
            result: ToolResult::error_kind(ErrorKind::InvalidRequest, error),
        };
    }
    let mut ctx = ToolCallContext::new(call_id, tool_name, arguments, tool_cancel.clone());

    // (1) Unknown tools fail before hooks or validation.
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

    // (2) Validate and coerce before any hook or approval can observe the call.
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

    // (3) Sequentially gate in source order so approvals cannot race.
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
    let hook_result = guard_hook(hooks.before_tool_call_with_ctx(
        &hook_ctx,
        &mut payload,
        |payload| refresh_payload(payload, tools, origins),
    ))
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

    // A hook may rewrite the tool name or arguments. Resolve the effective
    // tool and validate again when either changed so the tool body still only
    // sees schema-valid arguments and approval prompts observe the effective
    // call rather than a rewrite that would have been rejected.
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
    // Evaluate the hook ask and policy ask together so a policy deny wins
    // before any broker prompt and a combined ask consults the broker once.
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
        let Some(broker) = &config.permission_broker else {
            cancel_guard.disarm();
            return PreflightOutcome::Result {
                result: approval_required(&reason_text),
            };
        };
        if let Err(outcome) = broker_decision(broker, &request, &tool_cancel).await {
            if !matches!(*outcome, PreflightOutcome::Cancelled) {
                cancel_guard.disarm();
            }
            return *outcome;
        }
        if tool_cancel.is_cancelled() || cancel.is_cancelled() {
            return PreflightOutcome::Cancelled;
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

/// Execute a preflighted call through middleware, timeout/cancel, and panic
/// isolation. `after_tool_call` runs only when the tool body actually returned
/// (not on preflight failures, denials, timeouts, panics, or cancellation).
pub(crate) async fn execute_tool_call(
    exec: ToolExec,
    tool: Arc<dyn Tool>,
    ctx: ToolCallContext,
    updates: Option<ToolUpdateSender>,
    operation_execution: ExecutionRef,
    attempt: u32,
    approved: ApprovedCall,
) -> ToolOutcome {
    // Info-level canonical span: the library only emits spans and the host
    // decides filtering and export.
    let span = tracing::info_span!(
        SPAN_TOOL_CALL,
        tool = %ctx.tool_name,
        call_id = %ctx.call_id,
        session_id = %operation_execution.session_id,
        agent_id = %operation_execution.agent_id,
        invocation_id = %operation_execution.invocation_id,
        operation_id = operation_execution.operation_id.as_deref().unwrap_or(""),
        attempt,
        is_error = tracing::field::Empty,
    );
    let outcome = execute_tool_call_inner(
        exec,
        tool,
        ctx,
        updates,
        operation_execution,
        attempt,
        approved,
    )
    .instrument(span.clone())
    .await;
    if let ToolOutcome::Done { result, .. } = &outcome {
        span.record("is_error", result.is_error);
    }
    outcome
}

async fn execute_tool_call_inner(
    exec: ToolExec,
    tool: Arc<dyn Tool>,
    ctx: ToolCallContext,
    updates: Option<ToolUpdateSender>,
    operation_execution: ExecutionRef,
    attempt: u32,
    approved: ApprovedCall,
) -> ToolOutcome {
    let ToolExec {
        origins,
        hooks,
        middlewares,
        cancel,
        ..
    } = &exec;
    let tool_cancel = ctx.cancel.clone();
    let mut cancel_guard = ToolCancelGuard::new(tool_cancel.clone());
    if cancel.is_cancelled() || tool_cancel.is_cancelled() {
        return ToolOutcome::Cancelled;
    }
    let mut result;
    let mut finished = false;
    // Set when the executor itself cancels the child token to stop a body
    // after a timeout or panic; that is not an external cancellation.
    let mut child_cancelled_by_executor = false;

    let timeout = match guard_sync(ErrorPhase::Tool, "tool timeout", || tool.timeout()) {
        Ok(timeout) => timeout,
        Err(error) => {
            let mut result =
                ToolResult::with_error(error.clone(), format!("tool metadata error: {error}"));
            finalize_body_result(&mut result, false, false, &ToolAnnotations::default());
            cancel_guard.disarm();
            return ToolOutcome::Done {
                result: Box::new(result),
                effects: Box::default(),
                post_delivery: PostDeliveryCallbacks::default(),
            };
        }
    };
    let (timeout, deadline) = match timeout {
        Some(d) => match Instant::now().checked_add(d) {
            Some(deadline) => (Some(d), Some(deadline)),
            None => (None, None),
        },
        None => (None, None),
    };
    let call = ToolCallContext::new(
        ctx.call_id.clone(),
        ctx.tool_name.clone(),
        ctx.arguments().clone(),
        tool_cancel.clone(),
    );
    let updates_for_call = updates.clone();
    let body_cancel = tool_cancel.clone();
    let parent_cancel = (*cancel).clone();
    let body_tool = tool.clone();
    let nested_depth = exec.nested_depth;
    let op_kind = if nested_depth > 0 {
        OperationKind::NestedTool
    } else {
        OperationKind::Tool
    };
    let op_ctx = exec.invocation.operation_context(
        operation_execution.clone(),
        ExecutionFrame::Operation {
            kind: op_kind,
            attempt,
        },
        tool_cancel.clone(),
        deadline.map(Deadline::from_instant),
    );
    let op_ctx_for_call = op_ctx.clone();
    let op_exec_for_call = operation_execution.clone();
    let resume_for_call = exec.resume_contexts.get(&call.call_id).cloned();
    let approved_digest_for_suspension = approved.digest.clone();
    // Shared across the middleware onion so after_tool_call can tell whether
    // the body actually returned and which context it executed with.
    #[derive(Default)]
    struct BodyState {
        ran: bool,
        executed_call: Option<ToolCallContext>,
        cancelled_before_body: bool,
    }
    let body_state = Arc::new(Mutex::new(BodyState::default()));
    let body_state_for_call = body_state.clone();
    // Timeout and cancellation race the whole middleware onion,
    // not just the inner tool call.
    let (exec_fut, _mw_report) = middlewares.run_tool_call_with_report(
        operation_execution.clone(),
        crate::execution::ExecutionControl {
            cancel: tool_cancel.clone(),
            deadline: deadline.map(Deadline::from_instant),
            drain: Default::default(),
            budget: None,
            trace: Default::default(),
        },
        call,
        move |call| {
            let body_cancel = body_cancel.clone();
            let parent_cancel = parent_cancel.clone();
            let body_state_for_call = body_state_for_call.clone();
            let updates_for_call = updates_for_call.clone();
            let op_exec_for_call = op_exec_for_call.clone();
            let resume_for_call = resume_for_call.clone();
            let op_ctx_for_call = op_ctx_for_call.clone();
            let body_tool = body_tool.clone();
            let approved_tool_name = approved.tool_name.clone();
            let approved_digest = approved.digest.clone();
            Box::pin(async move {
                // A synchronous body future is ready immediately; never enter it
                // once cancellation has been requested.
                if call.cancel.is_cancelled()
                    || body_cancel.is_cancelled()
                    || parent_cancel.is_cancelled()
                {
                    body_state_for_call
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .cancelled_before_body = true;
                    return ToolResult::error_kind(ErrorKind::Cancelled, "tool call cancelled");
                }
                // Fail closed if any `tool_call` middleware replaced the tool name
                // or arguments after approval was bound.
                if call.tool_name != approved_tool_name
                    || canonical_arguments_digest(call.arguments()) != approved_digest
                {
                    return ToolResult::error_kind(
                        ErrorKind::Permission,
                        "post-approval tool argument or name mutation rejected (TOCTOU digest mismatch)",
                    );
                }
                let executed_call = call.clone();
                let tool_ctx = ToolContext {
                    call_id: call.call_id,
                    tool_name: call.tool_name,
                    cancel: call.cancel,
                    updates: updates_for_call,
                    nested_depth,
                    execution: op_exec_for_call,
                    attempt,
                    resume: resume_for_call,
                    context: Some(op_ctx_for_call),
                };
                let result = body_tool.execute(executed_call.arguments().clone(), tool_ctx).await;
                let mut state = body_state_for_call
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                state.ran = true;
                state.executed_call = Some(executed_call);
                drop(state);
                result
            })
        },
    );
    let guarded_exec = guarded(crate::error::ErrorPhase::Tool, "tool", exec_fut);
    let mut guarded_exec = Box::pin(guarded_exec);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);

    match timeout {
        Some(d) => {
            let remaining = deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(d);
            let delay = futures_timer::Delay::new(remaining);
            futures::pin_mut!(delay);
            match futures::future::select(futures::future::select(guarded_exec, delay), cancel_fut)
                .await
            {
                Either::Right(_) => {
                    tool_cancel.cancel();
                    return ToolOutcome::Cancelled;
                }
                Either::Left((Either::Left((Ok(res), _)), _)) => {
                    result = res;
                    finished = true;
                }
                Either::Left((Either::Left((Err(error), _)), _)) => {
                    child_cancelled_by_executor = true;
                    tool_cancel.cancel();
                    result = ToolResult::with_error(error.clone(), error.message.clone());
                }
                Either::Left((Either::Right((_, _)), _)) => {
                    // Cancellation may have raced the timeout (including a
                    // tool cancelling its own call token); cancelled wins.
                    if cancel.is_cancelled() || tool_cancel.is_cancelled() {
                        tool_cancel.cancel();
                        return ToolOutcome::Cancelled;
                    }
                    // Cancelling the child token stops the body; this is a
                    // timeout result, not an external cancellation.
                    child_cancelled_by_executor = true;
                    tool_cancel.cancel();
                    result = ToolResult::error_kind(
                        ErrorKind::ToolTimeout,
                        format!("tool timed out after {}s", d.as_secs_f64()),
                    );
                }
            }
        }
        None => match futures::future::select(guarded_exec.as_mut(), cancel_fut).await {
            Either::Right(_) => {
                tool_cancel.cancel();
                return ToolOutcome::Cancelled;
            }
            Either::Left((Ok(res), _)) => {
                result = res;
                finished = true;
            }
            Either::Left((Err(error), _)) => {
                child_cancelled_by_executor = true;
                tool_cancel.cancel();
                result = ToolResult::with_error(error.clone(), error.message.clone());
            }
        },
    }

    let (body_ran, executed_call, cancelled_before_body) = {
        let state = body_state.lock().unwrap_or_else(|e| e.into_inner());
        (
            state.ran,
            state.executed_call.clone(),
            state.cancelled_before_body,
        )
    };
    if cancelled_before_body
        || cancel.is_cancelled()
        || (!child_cancelled_by_executor && tool_cancel.is_cancelled())
    {
        op_ctx.discard_effects();
        // Cancellation may race a ready body or be requested by the body
        // itself; cancelled calls end as cancelled and never run after hooks.
        return ToolOutcome::Cancelled;
    }

    let entered_body = (finished && body_ran) || (!finished && !cancelled_before_body);
    let read_only_meta = || {
        let is_read_only =
            guard_sync(ErrorPhase::Tool, "tool read-only", || tool.is_read_only()).unwrap_or(false);
        let annotations = guard_sync(ErrorPhase::Tool, "tool annotations", || tool.annotations())
            .unwrap_or_default();
        (is_read_only, annotations)
    };
    let is_suspended = finished && body_ran && op_ctx.collector().has_suspension();
    let mut after_hook_ok = true;
    if finished && body_ran && !is_suspended {
        // Hooks observe the approved context the body executed with (post-approval
        // middleware mutations are rejected by the TOCTOU digest check above), and
        // never run for short-circuited or suspended calls. The post-hook stays
        // inside the same timeout/cancellation budget as the body so a hanging
        // hook cannot strand the call.
        let after_call = executed_call.as_ref().unwrap_or(&ctx);
        let after_payload = match build_payload(after_call, &tool, origins) {
            Ok(payload) => payload,
            Err(error) => {
                op_ctx.discard_effects();
                let mut result =
                    ToolResult::with_error(error.clone(), format!("tool metadata error: {error}"));
                let (ro, ann) = read_only_meta();
                finalize_body_result(&mut result, true, ro, &ann);
                cancel_guard.disarm();
                return ToolOutcome::Done {
                    result: Box::new(result),
                    effects: Box::default(),
                    post_delivery: PostDeliveryCallbacks::default(),
                };
            }
        };
        let after_hook_ctx = op_ctx.readonly();
        let hook_outcome = {
            let hook = Box::pin(guard_hook(hooks.after_tool_call_with_ctx(
                &after_hook_ctx,
                &after_payload,
                &mut result,
            )));
            match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let delay = futures_timer::Delay::new(remaining);
                    futures::pin_mut!(delay);
                    match futures::future::select(
                        futures::future::select(hook, delay),
                        cancel.cancelled(),
                    )
                    .await
                    {
                        Either::Right(_) => AfterHookOutcome::Cancelled,
                        Either::Left((Either::Right(_), _)) => AfterHookOutcome::TimedOut,
                        Either::Left((Either::Left((outcome, _)), _)) => {
                            AfterHookOutcome::Done(outcome)
                        }
                    }
                }
                None => match futures::future::select(hook, cancel.cancelled()).await {
                    Either::Right(_) => AfterHookOutcome::Cancelled,
                    Either::Left((outcome, _)) => AfterHookOutcome::Done(outcome),
                },
            }
        };
        match hook_outcome {
            AfterHookOutcome::Done(Ok(())) => {}
            AfterHookOutcome::Done(Err(e)) => {
                after_hook_ok = false;
                op_ctx.collector().discard_post_delivery();
                result = ToolResult::with_error(e.clone(), format!("tool hook error: {e}"));
            }
            AfterHookOutcome::Cancelled => {
                op_ctx.discard_effects();
                tool_cancel.cancel();
                return ToolOutcome::Cancelled;
            }
            AfterHookOutcome::TimedOut => {
                op_ctx.discard_effects();
                if cancel.is_cancelled() || tool_cancel.is_cancelled() {
                    tool_cancel.cancel();
                    return ToolOutcome::Cancelled;
                }
                tool_cancel.cancel();
                let d = timeout.unwrap_or_default();
                let mut result = ToolResult::error_kind(
                    ErrorKind::ToolTimeout,
                    format!("tool timed out after {}s", d.as_secs_f64()),
                );
                let (ro, ann) = read_only_meta();
                finalize_body_result(&mut result, true, ro, &ann);
                cancel_guard.disarm();
                return ToolOutcome::Done {
                    result: Box::new(result),
                    effects: Box::default(),
                    post_delivery: PostDeliveryCallbacks::default(),
                };
            }
        }
        if cancel.is_cancelled() || tool_cancel.is_cancelled() {
            op_ctx.discard_effects();
            return ToolOutcome::Cancelled;
        }
    }

    let post_delivery = if finished && body_ran && !is_suspended && after_hook_ok {
        op_ctx.collector().take_post_delivery()
    } else {
        op_ctx.collector().discard_post_delivery();
        PostDeliveryCallbacks::default()
    };

    let mut effects = if finished && body_ran {
        op_ctx.take_effects()
    } else {
        op_ctx.discard_effects();
        ExecutionEffects::default()
    };
    if let Some(suspension) = effects.suspension.take() {
        let missing_digest = suspension
            .argument_digest()
            .is_none_or(|d| d.trim().is_empty());
        let stamped = if missing_digest {
            suspension.with_argument_digest(approved_digest_for_suspension)
        } else {
            suspension
        };
        effects.suspension = Some(stamped);
    }

    if result.is_error {
        let (ro, ann) = read_only_meta();
        finalize_body_result(&mut result, entered_body, ro, &ann);
    }
    cancel_guard.disarm();
    ToolOutcome::Done {
        result: Box::new(result),
        effects: Box::new(effects),
        post_delivery,
    }
}
