//! Tool body execution phase: middleware onion, TOCTOU digest verification,
//! timeout/cancellation/panic isolation, and `after_tool_call` hooks.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::future::Either;
use tracing::Instrument;

use crate::error::{ErrorKind, ErrorPhase};
use crate::execution::{
    Deadline, ExecutionEffects, ExecutionFrame, ExecutionRef, OperationKind, PostDeliveryCallbacks,
    canonical_arguments_digest,
};
use crate::guard::{guard_hook, guard_sync, guarded};
use crate::hooks::ToolCallContext;
use crate::message::ToolResult;
use crate::observability::SPAN_TOOL_CALL;
use crate::tool::{Tool, ToolAnnotations, ToolContext, ToolUpdateSender};
use crate::tool_failure::finalize_body_result;
pub(crate) use crate::tool_preflight::{
    ApprovedCall, PreflightOutcome, ToolCancelGuard, ToolExec, build_payload, coerce_and_validate,
    preflight_tool_call,
};

pub(crate) enum ToolOutcome {
    Done {
        result: Box<ToolResult>,
        effects: Box<ExecutionEffects>,
        post_delivery: PostDeliveryCallbacks,
    },
    Cancelled,
}

enum AfterHookOutcome {
    Done(Result<(), crate::error::LoomError>),
    TimedOut,
    Cancelled,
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
    #[derive(Default)]
    struct BodyState {
        ran: bool,
        executed_call: Option<ToolCallContext>,
        cancelled_before_body: bool,
    }
    let body_state = Arc::new(Mutex::new(BodyState::default()));
    let body_state_for_call = body_state.clone();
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
                let result = body_tool
                    .execute(executed_call.arguments().clone(), tool_ctx)
                    .await;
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
                    if cancel.is_cancelled() || tool_cancel.is_cancelled() {
                        tool_cancel.cancel();
                        return ToolOutcome::Cancelled;
                    }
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
            let hook = Box::pin(guard_hook(hooks.after_tool_call(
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
                // A failing post-hook invalidates the tool result, so discard
                // all uncommitted effects alongside post-delivery callbacks.
                op_ctx.discard_effects();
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

    let mut effects = if finished && body_ran && after_hook_ok {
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::*;
    use crate::agent::AgentConfig;
    use crate::artifact::ArtifactRef;
    use crate::cancellation::CancellationToken;
    use crate::error::LoomError;
    use crate::execution::{
        ExecutionControl, ExecutionTrigger, InvocationContext, InvocationIdentity,
        MemoryStateAccessor, NoopExecutionServices, ReadonlyContext, StateDelta, StateKey,
        StateOperation, StateScope,
    };
    use crate::hooks::{Hook, HookRegistry, ToolCallPayload, ToolResultAction};
    use crate::message::AgentInput;
    use crate::middleware::MiddlewareRegistry;

    struct EffectRecordingTool;

    #[async_trait]
    impl Tool for EffectRecordingTool {
        fn name(&self) -> &str {
            "record_effects"
        }

        fn description(&self) -> &str {
            "records state, artifact, end_invocation, and post-delivery callback"
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }

        async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
            let key = StateKey::new(StateScope::Session, "ns", "flag");
            ctx.record_state_delta(StateDelta {
                key,
                operation: StateOperation::Set(json!(true)),
                base_revision: None,
            })
            .unwrap();
            ctx.record_artifact(ArtifactRef {
                id: "art-1".to_string(),
                location: "blob:1".to_string(),
                bytes: 4,
                sha256: None,
            })
            .unwrap();
            ctx.request_end_invocation();
            ToolResult::text("ok")
        }
    }

    struct FailingAfterHook;

    #[async_trait]
    impl Hook for FailingAfterHook {
        async fn after_tool_call(
            &self,
            _ctx: &ReadonlyContext,
            _call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            Err(LoomError::new(ErrorKind::Internal, "after hook failure"))
        }
    }

    #[test]
    fn after_tool_call_error_discards_all_uncommitted_effects_and_callbacks() {
        let delivered = Arc::new(AtomicBool::new(false));
        let delivered_flag = Arc::clone(&delivered);

        struct CallbackTool {
            delivered: Arc<AtomicBool>,
        }

        #[async_trait]
        impl Tool for CallbackTool {
            fn name(&self) -> &str {
                "record_effects"
            }

            fn description(&self) -> &str {
                "records state, artifact, end_invocation, and post-delivery callback"
            }

            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }

            async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
                let delivered = Arc::clone(&self.delivered);
                assert!(ctx.on_result_delivered(move |_| {
                    delivered.store(true, Ordering::SeqCst);
                }));
                EffectRecordingTool.execute(json!({}), ctx).await
            }
        }

        let cancel = CancellationToken::new();
        let invocation = InvocationContext::new(
            InvocationIdentity::root("s1", "a1", "inv-1", ExecutionTrigger::UserInput),
            ExecutionControl::new(cancel.clone()),
            Arc::new(NoopExecutionServices),
            Arc::new(MemoryStateAccessor::new()),
            AgentInput::default(),
        );
        let op_exec = invocation.identity().to_execution_ref().for_operation("c1");
        let mut hooks = HookRegistry::default();
        hooks.add(Arc::new(FailingAfterHook));

        let tool: Arc<dyn Tool> = Arc::new(CallbackTool {
            delivered: delivered_flag,
        });
        let exec = ToolExec {
            tools: vec![Arc::clone(&tool)],
            origins: HashMap::new(),
            hooks,
            middlewares: MiddlewareRegistry::default(),
            config: AgentConfig::default(),
            cancel: cancel.clone(),
            nested_depth: 0,
            invocation,
            operation_commit: None,
            effect_commit: None,
            resume_contexts: HashMap::new(),
        };
        let args = json!({});
        let approved = ApprovedCall {
            tool_name: "record_effects".to_string(),
            digest: canonical_arguments_digest(&args),
        };
        let call = ToolCallContext::new("c1", "record_effects", args, cancel);

        let outcome = futures::executor::block_on(execute_tool_call(
            exec, tool, call, None, op_exec, 1, approved,
        ));
        match outcome {
            ToolOutcome::Done {
                result,
                effects,
                post_delivery,
            } => {
                assert!(result.is_error);
                assert_eq!(result.error_kind_of(), Some(ErrorKind::Internal));
                assert!(
                    effects.state.is_empty(),
                    "state deltas must be discarded on after_tool_call error: {:?}",
                    effects.state
                );
                assert!(
                    effects.artifacts.is_empty(),
                    "artifacts must be discarded on after_tool_call error: {:?}",
                    effects.artifacts
                );
                assert!(
                    !effects.end_invocation,
                    "end_invocation must be discarded on after_tool_call error"
                );
                post_delivery.run(&result);
                assert!(
                    !delivered.load(Ordering::SeqCst),
                    "post-delivery callbacks must be discarded on after_tool_call error"
                );
            }
            ToolOutcome::Cancelled => panic!("expected Done outcome"),
        }
    }
}
