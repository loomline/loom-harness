//! Tool-batch orchestration: sequential preflight followed by execution.
//!
//! Preflight resolves, validates, and permission-gates every call in assistant
//! source order before any tool body runs. When an [`OperationCommitPort`] is
//! configured, intents for all admitted calls are committed in source order
//! before any sibling executes, and outcomes are committed immediately as each
//! call settles. Completed sibling effects merge deterministically in source
//! order; suspended siblings discard their uncommitted overlays and halt
//! further model calls until resolved.

use std::time::Instant;

use futures::future::Either;
use futures::{StreamExt, stream::BoxStream};
use serde_json::Value;
use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::ErrorKind;
use crate::event::AgentEvent;
use crate::execution::{
    ExecutionEffects, ExecutionFrame, ExecutionRef, OperationIntentRecord, OperationKind,
    OperationOutcomeStatus, ReadonlyContext, merge_batch_effects,
};
use crate::guard::guard_hook;
use crate::hooks::HookEvent;
use crate::message::{StopReason, ToolResult};
use crate::timing::elapsed_ms;
use crate::tool::ToolUpdateSender;
use crate::tool_batch_types::{
    BatchEnd, CallTokensGuard, ParallelStep, PreparedCall, PreparedState,
    TRUNCATED_TOOL_CALL_MESSAGE, commit_outcome_if_configured, terminal_result,
    tool_event_envelope, tool_result_block,
};
pub(crate) use crate::tool_batch_types::{ToolBatchEvent, ToolCallSpec};
use crate::tool_exec::{
    PreflightOutcome, ToolExec, ToolOutcome, execute_tool_call, preflight_tool_call,
};
use crate::tool_failure::{
    finalize_preflight_result, status_for_result, truncated_tool_call_result,
};

/// Runs a whole tool batch. `stop_reason` is the assistant message's stop
/// reason; when it is [`StopReason::MaxTokens`] every tool call is answered
/// with a truncation error and neither hooks nor tools run, so the model can
/// recover on the next turn.
pub(crate) fn run_tool_batch(
    exec: ToolExec,
    tool_calls: Vec<ToolCallSpec>,
    stop_reason: Option<StopReason>,
    turn_span: tracing::Span,
) -> BoxStream<'static, ToolBatchEvent> {
    async_stream::stream! {
        if stop_reason == Some(StopReason::MaxTokens) {
            let inv_ref = exec.invocation.execution_ref();
            let mut blocks = Vec::with_capacity(tool_calls.len());
            for call in &tool_calls {
                let op_exec = inv_ref.for_operation(&call.id);
                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                    &op_exec,
                    1,
                    AgentEvent::ToolExecutionStart {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    },
                )));
                let result = truncated_tool_call_result(TRUNCATED_TOOL_CALL_MESSAGE);
                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                    &op_exec,
                    1,
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        result: result.clone(),
                        is_error: true,
                    },
                )));
                blocks.push(tool_result_block(call, &result));
            }
            yield ToolBatchEvent::Done { blocks, end_invocation: false };
            return;
        }

        let calls = tool_calls;
        let count = calls.len();
        let inv_ref = exec.invocation.execution_ref();
        let op_execs: Vec<ExecutionRef> = (0..count)
            .map(|_| inv_ref.for_operation(exec.invocation.next_operation_id()))
            .collect();
        let attempts: Vec<u32> = calls
            .iter()
            .map(|call| exec.resume_contexts.get(&call.id).map_or(1, |r| r.attempt))
            .collect();
        let op_hook_ctxs: Vec<ReadonlyContext> = (0..count)
            .map(|index| {
                let frame = ExecutionFrame::Operation {
                    kind: OperationKind::Tool,
                    attempt: attempts[index],
                };
                exec.invocation
                    .readonly_with_cancel(frame.clone(), exec.cancel.clone())
                    .with_execution(op_execs[index].clone(), frame)
            })
            .collect();
        let mut results: Vec<Option<ToolResult>> = (0..count).map(|_| None).collect();
        let mut effects_slots: Vec<Option<ExecutionEffects>> = (0..count).map(|_| None).collect();
        let mut outcome_committed = vec![false; count];
        let mut intent_commit_failed = false;
        let mut started = vec![false; count];
        let mut ended = vec![false; count];
        let mut end = BatchEnd::Completed;
        let mut prepared: Vec<PreparedCall> = Vec::with_capacity(count);
        let mut preflight_ms: u64 = 0;
        let mut tool_exec_ms: u64 = 0;

        for (index, call) in calls.iter().enumerate() {
            if exec.cancel.is_cancelled() {
                end = BatchEnd::Cancelled;
                break;
            }
            yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                &op_execs[index],
                attempts[index],
                AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
            )));
            started[index] = true;
            if let Err(e) = guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                &HookEvent::ToolCallStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                }))
            .instrument(turn_span.clone())
            .await
            {
                end = if exec.cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                    BatchEnd::Cancelled
                } else {
                    BatchEnd::Failed(e)
                };
                break;
            }
            let preflight_started = Instant::now();
            let preflight = preflight_tool_call(
                &exec,
                call.id.clone(),
                call.name.clone(),
                call.arguments.clone(),
                call.arguments_error.clone(),
                &op_execs[index],
            )
            .await;
            preflight_ms = preflight_ms.saturating_add(elapsed_ms(preflight_started));
            match preflight {
                PreflightOutcome::Cancelled => {
                    end = BatchEnd::Cancelled;
                    break;
                }
                PreflightOutcome::Abort { error } => {
                    end = BatchEnd::Failed(error);
                    break;
                }
                PreflightOutcome::Execute {
                    tool,
                    call: ctx,
                    sequential,
                    approved,
                } => {
                    prepared.push(PreparedCall {
                        index,
                        state: PreparedState::Execute {
                            tool,
                            call: ctx,
                            sequential,
                            approved,
                        },
                    });
                }
                PreflightOutcome::Suspend {
                    tool,
                    call: ctx,
                    approved,
                    request,
                } => {
                    prepared.push(PreparedCall {
                        index,
                        state: PreparedState::Suspend {
                            tool,
                            call: ctx,
                            approved,
                            request,
                        },
                    });
                }
                PreflightOutcome::Result { mut result } => {
                    finalize_preflight_result(&mut result);
                    results[index] = Some(result.clone());
                    prepared.push(PreparedCall {
                        index,
                        state: PreparedState::Result(result),
                    });
                }
            }
        }

        // Write-ahead intents for every admitted tool in assistant source order
        // MUST commit before any sibling tool body runs.
        if matches!(&end, BatchEnd::Completed)
            && let Some(port) = &exec.operation_commit
        {
            let intents: Vec<OperationIntentRecord> = prepared
                .iter()
                .filter_map(|item| match &item.state {
                    PreparedState::Execute {
                        tool,
                        call,
                        approved,
                        ..
                    }
                    | PreparedState::Suspend {
                        tool,
                        call,
                        approved,
                        ..
                    } => Some(OperationIntentRecord {
                        execution: op_execs[item.index].clone(),
                        tool_call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        source_ordinal: item.index,
                        attempt: attempts[item.index],
                        argument_digest: approved.digest.clone(),
                        arguments: Some(call.arguments().clone()),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: tool.replay_safety(),
                    }),
                    PreparedState::Result(_) => None,
                })
                .collect();
            if !intents.is_empty()
                && let Err(error) = port.commit_intents(intents).await
            {
                intent_commit_failed = true;
                end = BatchEnd::Failed(error);
            }
        }

        if matches!(&end, BatchEnd::Completed) {
            let exec_started = Instant::now();
            let sequential = prepared.iter().any(|item| {
                matches!(
                    &item.state,
                    PreparedState::Execute {
                        sequential: true,
                        ..
                    }
                )
            });
            if sequential {
                'sequential: for PreparedCall { index, state } in prepared {
                    if exec.cancel.is_cancelled() {
                        end = BatchEnd::Cancelled;
                        break 'sequential;
                    }
                    let call = &calls[index];
                    match state {
                        PreparedState::Suspend { request, .. } => {
                            let effects = ExecutionEffects {
                                suspension: Some(request),
                                ..Default::default()
                            };
                            if let Err(error) = commit_outcome_if_configured(
                                exec.operation_commit.as_ref(),
                                &op_execs[index],
                                call,
                                attempts[index],
                                OperationOutcomeStatus::Interrupted {
                                    outcome_unknown: false,
                                },
                                None,
                                Some(&effects),
                            )
                            .await
                            {
                                end = BatchEnd::Failed(error);
                                break 'sequential;
                            }
                            outcome_committed[index] = true;
                            effects_slots[index] = Some(effects);
                            ended[index] = true;
                        }
                        PreparedState::Result(result) => {
                            if let Err(error) = commit_outcome_if_configured(
                                exec.operation_commit.as_ref(),
                                &op_execs[index],
                                call,
                                attempts[index],
                                status_for_result(&result, true),
                                Some(&result),
                                None,
                            )
                            .await
                            {
                                end = BatchEnd::Failed(error);
                                break 'sequential;
                            }
                            outcome_committed[index] = true;
                            results[index] = Some(result.clone());
                            yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                &op_execs[index],
                                attempts[index],
                                AgentEvent::ToolExecutionEnd {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    result: result.clone(),
                                    is_error: result.is_error,
                                },
                            )));
                            ended[index] = true;
                            if let Err(e) = guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                &HookEvent::ToolCallEnd {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    is_error: result.is_error,
                                }))
                            .instrument(turn_span.clone())
                            .await
                            {
                                end = if exec.cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                    BatchEnd::Cancelled
                                } else {
                                    BatchEnd::Failed(e)
                                };
                                break 'sequential;
                            }
                        }
                        PreparedState::Execute {
                            tool,
                            call: ctx,
                            approved,
                            ..
                        } => {
                            let (tx, mut rx) =
                                futures::channel::mpsc::unbounded::<Value>();
                            let mut call_fut = Box::pin(
                                execute_tool_call(
                                    exec.clone(),
                                    tool,
                                    ctx,
                                    Some(ToolUpdateSender::new(tx)),
                                    op_execs[index].clone(),
                                    attempts[index],
                                    approved,
                                )
                                .instrument(turn_span.clone()),
                            );
                            let mut updates_open = true;
                            let outcome = loop {
                                if !updates_open {
                                    break call_fut.as_mut().await;
                                }
                                let step = {
                                    let next_update = rx.next();
                                    futures::pin_mut!(next_update);
                                    match futures::future::select(call_fut.as_mut(), next_update)
                                        .await
                                    {
                                        Either::Left((outcome, _)) => Ok(outcome),
                                        Either::Right((update, _)) => Err(update),
                                    }
                                };
                                match step {
                                    Ok(outcome) => break outcome,
                                    Err(Some(update)) => {
                                        let _ = guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                            &HookEvent::ToolProgress {
                                                tool_call_id: call.id.clone(),
                                                tool_name: call.name.clone(),
                                                update: update.clone(),
                                            }))
                                        .instrument(turn_span.clone())
                                        .await;
                                        yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                            &op_execs[index],
                                            attempts[index],
                                            AgentEvent::ToolExecutionUpdate {
                                                tool_call_id: call.id.clone(),
                                                tool_name: call.name.clone(),
                                                update,
                                            },
                                        )));
                                    }
                                    Err(None) => updates_open = false,
                                }
                            };
                            while let Ok(update) = rx.try_recv() {
                                let _ = guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                    &HookEvent::ToolProgress {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        update: update.clone(),
                                    }))
                                .instrument(turn_span.clone())
                                .await;
                                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                    &op_execs[index],
                                    attempts[index],
                                    AgentEvent::ToolExecutionUpdate {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        update,
                                    },
                                )));
                            }
                            match outcome {
                                ToolOutcome::Cancelled => {
                                    end = BatchEnd::Cancelled;
                                    break 'sequential;
                                }
                                ToolOutcome::Done {
                                    result,
                                    effects,
                                    post_delivery,
                                } => {
                                    let result = *result;
                                    let effects = *effects;
                                    let suspended = effects.is_suspended();
                                    let status = if suspended {
                                        OperationOutcomeStatus::Interrupted {
                                            outcome_unknown: false,
                                        }
                                    } else {
                                        status_for_result(&result, false)
                                    };
                                    if let Err(error) = commit_outcome_if_configured(
                                        exec.operation_commit.as_ref(),
                                        &op_execs[index],
                                        call,
                                        attempts[index],
                                        status,
                                        if suspended { None } else { Some(&result) },
                                        Some(&effects),
                                    )
                                    .await
                                    {
                                        end = BatchEnd::Failed(error);
                                        break 'sequential;
                                    }
                                    outcome_committed[index] = true;
                                    effects_slots[index] = Some(effects);
                                    ended[index] = true;
                                    if !suspended {
                                        results[index] = Some(result.clone());
                                        post_delivery.run(&result);
                                        yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                            &op_execs[index],
                                            attempts[index],
                                            AgentEvent::ToolExecutionEnd {
                                                tool_call_id: call.id.clone(),
                                                tool_name: call.name.clone(),
                                                result: result.clone(),
                                                is_error: result.is_error,
                                            },
                                        )));
                                        if let Err(e) =
                                            guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                                &HookEvent::ToolCallEnd {
                                                    tool_call_id: call.id.clone(),
                                                    tool_name: call.name.clone(),
                                                    is_error: result.is_error,
                                                }))
                                            .instrument(turn_span.clone())
                                            .await
                                        {
                                            end = if exec.cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                                BatchEnd::Cancelled
                                            } else {
                                                BatchEnd::Failed(e)
                                            };
                                            break 'sequential;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if exec.cancel.is_cancelled() {
                        end = BatchEnd::Cancelled;
                        break 'sequential;
                    }
                }
            } else {
                let (update_tx, mut update_rx) =
                    futures::channel::mpsc::unbounded::<(usize, Value)>();
                let mut pending = futures::stream::FuturesUnordered::new();
                let mut pending_count = 0usize;
                let mut call_tokens = CallTokensGuard::new(count);
                for PreparedCall { index, state } in prepared {
                    match state {
                        PreparedState::Suspend { request, .. } => {
                            let call = &calls[index];
                            let effects = ExecutionEffects {
                                suspension: Some(request),
                                ..Default::default()
                            };
                            if let Err(error) = commit_outcome_if_configured(
                                exec.operation_commit.as_ref(),
                                &op_execs[index],
                                call,
                                attempts[index],
                                OperationOutcomeStatus::Interrupted {
                                    outcome_unknown: false,
                                },
                                None,
                                Some(&effects),
                            )
                            .await
                            {
                                end = BatchEnd::Failed(error);
                                break;
                            }
                            outcome_committed[index] = true;
                            effects_slots[index] = Some(effects);
                            ended[index] = true;
                        }
                        PreparedState::Result(result) => {
                            let call = &calls[index];
                            if let Err(error) = commit_outcome_if_configured(
                                exec.operation_commit.as_ref(),
                                &op_execs[index],
                                call,
                                attempts[index],
                                status_for_result(&result, true),
                                Some(&result),
                                None,
                            )
                            .await
                            {
                                end = BatchEnd::Failed(error);
                                break;
                            }
                            outcome_committed[index] = true;
                            results[index] = Some(result.clone());
                            yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                &op_execs[index],
                                attempts[index],
                                AgentEvent::ToolExecutionEnd {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    result: result.clone(),
                                    is_error: result.is_error,
                                },
                            )));
                            ended[index] = true;
                            if let Err(e) =
                                guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                    &HookEvent::ToolCallEnd {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        is_error: result.is_error,
                                    }))
                                .instrument(turn_span.clone())
                                .await
                            {
                                end = if exec.cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                    BatchEnd::Cancelled
                                } else {
                                    BatchEnd::Failed(e)
                                };
                                break;
                            }
                            if exec.cancel.is_cancelled() {
                                end = BatchEnd::Cancelled;
                                break;
                            }
                        }
                        PreparedState::Execute {
                            tool,
                            call: ctx,
                            approved,
                            ..
                        } => {
                            pending_count += 1;
                            call_tokens.set(index, ctx.cancel.clone());
                            let exec = exec.clone();
                            let tool = tool.clone();
                            let shared_tx = update_tx.clone();
                            let call_span = turn_span.clone();
                            let op_exec = op_execs[index].clone();
                            let attempt = attempts[index];
                            pending.push(async move {
                                let (tx, mut rx) =
                                    futures::channel::mpsc::unbounded::<Value>();
                                let mut call_fut = Box::pin(
                                    execute_tool_call(
                                        exec,
                                        tool,
                                        ctx,
                                        Some(ToolUpdateSender::new(tx)),
                                        op_exec,
                                        attempt,
                                        approved,
                                    )
                                    .instrument(call_span),
                                );
                                let mut updates_open = true;
                                let outcome = loop {
                                    if !updates_open {
                                        break call_fut.as_mut().await;
                                    }
                                    let step = {
                                        let next_update = rx.next();
                                        futures::pin_mut!(next_update);
                                        match futures::future::select(
                                            call_fut.as_mut(),
                                            next_update,
                                        )
                                        .await
                                        {
                                            Either::Left((outcome, _)) => Ok(outcome),
                                            Either::Right((update, _)) => Err(update),
                                        }
                                    };
                                    match step {
                                        Ok(outcome) => break outcome,
                                        Err(Some(update)) => {
                                            let _ = shared_tx.unbounded_send((index, update));
                                        }
                                        Err(None) => updates_open = false,
                                    }
                                };
                                while let Ok(update) = rx.try_recv() {
                                    let _ = shared_tx.unbounded_send((index, update));
                                }
                                (index, outcome)
                            });
                        }
                    }
                }
                drop(update_tx);

                let mut remaining = pending_count;
                let mut updates_open = true;
                'parallel: while remaining > 0 && matches!(&end, BatchEnd::Completed) {
                    let step = if updates_open {
                        match futures::future::select(pending.next(), update_rx.next()).await {
                            Either::Left((outcome, _)) => ParallelStep::Outcome(outcome),
                            Either::Right((update, _)) => ParallelStep::Update(update),
                        }
                    } else {
                        ParallelStep::Outcome(pending.next().await)
                    };
                    match step {
                        ParallelStep::Outcome(Some((index, outcome))) => {
                            remaining -= 1;
                            while let Ok((update_index, update)) = update_rx.try_recv() {
                                let call = &calls[update_index];
                                let _ = guard_hook(exec.hooks.emit(&op_hook_ctxs[update_index],
                                    &HookEvent::ToolProgress {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        update: update.clone(),
                                    }))
                                .instrument(turn_span.clone())
                                .await;
                                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                    &op_execs[update_index],
                                    attempts[update_index],
                                    AgentEvent::ToolExecutionUpdate {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        update,
                                    },
                                )));
                            }
                            match outcome {
                                ToolOutcome::Cancelled => {
                                    end = BatchEnd::Cancelled;
                                    break 'parallel;
                                }
                                ToolOutcome::Done {
                                    result,
                                    effects,
                                    post_delivery,
                                } => {
                                    let call = &calls[index];
                                    let result = *result;
                                    let effects = *effects;
                                    let suspended = effects.is_suspended();
                                    let status = if suspended {
                                        OperationOutcomeStatus::Interrupted {
                                            outcome_unknown: false,
                                        }
                                    } else {
                                        status_for_result(&result, false)
                                    };
                                    if let Err(error) = commit_outcome_if_configured(
                                        exec.operation_commit.as_ref(),
                                        &op_execs[index],
                                        call,
                                        attempts[index],
                                        status,
                                        if suspended { None } else { Some(&result) },
                                        Some(&effects),
                                    )
                                    .await
                                    {
                                        end = BatchEnd::Failed(error);
                                        break 'parallel;
                                    }
                                    outcome_committed[index] = true;
                                    effects_slots[index] = Some(effects);
                                    ended[index] = true;
                                    call_tokens.finish(index);
                                    if !suspended {
                                        results[index] = Some(result.clone());
                                        post_delivery.run(&result);
                                        yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                            &op_execs[index],
                                            attempts[index],
                                            AgentEvent::ToolExecutionEnd {
                                                tool_call_id: call.id.clone(),
                                                tool_name: call.name.clone(),
                                                result: result.clone(),
                                                is_error: result.is_error,
                                            },
                                        )));
                                        if let Err(e) =
                                            guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                                &HookEvent::ToolCallEnd {
                                                    tool_call_id: call.id.clone(),
                                                    tool_name: call.name.clone(),
                                                    is_error: result.is_error,
                                                }))
                                            .instrument(turn_span.clone())
                                            .await
                                        {
                                            end = if exec.cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                                BatchEnd::Cancelled
                                            } else {
                                                BatchEnd::Failed(e)
                                            };
                                            break 'parallel;
                                        }
                                    }
                                    if exec.cancel.is_cancelled() {
                                        end = BatchEnd::Cancelled;
                                        break 'parallel;
                                    }
                                }
                            }
                        }
                        ParallelStep::Outcome(None) => break 'parallel,
                        ParallelStep::Update(Some((index, update))) => {
                            let call = &calls[index];
                            let _ = guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                                &HookEvent::ToolProgress {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    update: update.clone(),
                                }))
                            .instrument(turn_span.clone())
                            .await;
                            yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                                &op_execs[index],
                                attempts[index],
                                AgentEvent::ToolExecutionUpdate {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    update,
                                },
                            )));
                        }
                        ParallelStep::Update(None) => updates_open = false,
                    }
                }
                if !matches!(&end, BatchEnd::Completed) {
                    call_tokens.cancel_unfinished(&started, &ended);
                }
                while let Ok((index, update)) = update_rx.try_recv() {
                    let call = &calls[index];
                    let _ = guard_hook(exec.hooks.emit(&op_hook_ctxs[index],
                        &HookEvent::ToolProgress {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            update: update.clone(),
                        }))
                    .instrument(turn_span.clone())
                    .await;
                    yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                        &op_execs[index],
                        attempts[index],
                        AgentEvent::ToolExecutionUpdate {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            update,
                        },
                    )));
                }
            }
            tool_exec_ms = elapsed_ms(exec_started);
        }

        // Close every started call that has no terminal event yet, synthesizing
        // a cancellation/failure result and paired lifecycle events.
        for index in 0..count {
            let call = &calls[index];
            if !started[index] {
                let result = results[index]
                    .clone()
                    .unwrap_or_else(|| terminal_result(&end, false));
                results[index] = Some(result.clone());
                if !outcome_committed[index] && !intent_commit_failed {
                    let status = if matches!(&end, BatchEnd::Cancelled) {
                        OperationOutcomeStatus::Cancelled
                    } else {
                        OperationOutcomeStatus::NotStarted
                    };
                    let _ = commit_outcome_if_configured(
                        exec.operation_commit.as_ref(),
                        &op_execs[index],
                        call,
                        attempts[index],
                        status,
                        Some(&result),
                        None,
                    )
                    .await;
                }
                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                    &op_execs[index],
                    attempts[index],
                    AgentEvent::ToolExecutionStart {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    },
                )));
                let is_error = result.is_error;
                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                    &op_execs[index],
                    attempts[index],
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        result,
                        is_error,
                    },
                )));
            } else if !ended[index] {
                let result = results[index]
                    .clone()
                    .unwrap_or_else(|| terminal_result(&end, true));
                results[index] = Some(result.clone());
                if !outcome_committed[index] && !intent_commit_failed {
                    let _ = commit_outcome_if_configured(
                        exec.operation_commit.as_ref(),
                        &op_execs[index],
                        call,
                        attempts[index],
                        status_for_result(&result, false),
                        Some(&result),
                        None,
                    )
                    .await;
                }
                yield ToolBatchEvent::Event(Box::new(tool_event_envelope(
                    &op_execs[index],
                    attempts[index],
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        result: result.clone(),
                        is_error: result.is_error,
                    },
                )));
                let end_frame = ExecutionFrame::Operation {
                    kind: OperationKind::Tool,
                    attempt: attempts[index],
                };
                let end_ctx = exec
                    .invocation
                    .readonly_with_cancel(end_frame.clone(), CancellationToken::new())
                    .with_execution(op_execs[index].clone(), end_frame);
                if let Err(e) = guard_hook(exec.hooks.emit(
                    &end_ctx,
                    &HookEvent::ToolCallEnd {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        is_error: result.is_error,
                    },
                ))
                .instrument(turn_span.clone())
                .await
                {
                    if matches!(&end, BatchEnd::Completed) {
                        end = if exec.cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                            BatchEnd::Cancelled
                        } else {
                            BatchEnd::Failed(e)
                        };
                    } else {
                        tracing::debug!(
                            error = %e,
                            tool_call_id = %call.id,
                            "tool call end hook failed while closing an aborted batch"
                        );
                    }
                }
            }
        }

        if matches!(&end, BatchEnd::Completed) {
            let ordered_effects: Vec<ExecutionEffects> = effects_slots
                .into_iter()
                .map(Option::unwrap_or_default)
                .collect();
            match merge_batch_effects(&ordered_effects) {
                Err(error) => {
                    end = BatchEnd::Failed(error);
                }
                Ok(merged) => {
                    let should_commit = !merged.state.is_empty()
                        || !merged.artifacts.is_empty()
                        || !merged.suspensions.is_empty();
                    if should_commit
                        && let Some(effect_commit) = &exec.effect_commit
                        && let Err(error) = effect_commit
                            .commit_effects(inv_ref.clone(), merged.clone())
                            .await
                    {
                        end = BatchEnd::Failed(error);
                    }
                    if matches!(&end, BatchEnd::Completed) {
                        if !merged.suspensions.is_empty() {
                            let mut blocks = Vec::new();
                            for (index, call) in calls.iter().enumerate() {
                                if ordered_effects[index].is_suspended() {
                                    continue;
                                }
                                if let Some(result) = &results[index] {
                                    blocks.push(tool_result_block(call, result));
                                }
                            }
                            yield ToolBatchEvent::Timing {
                                preflight_ms,
                                tool_exec_ms,
                            };
                            yield ToolBatchEvent::Suspended {
                                blocks,
                                suspensions: merged.suspensions,
                            };
                            return;
                        }
                        let mut blocks = Vec::with_capacity(count);
                        for (index, call) in calls.iter().enumerate() {
                            let result = results[index]
                                .clone()
                                .unwrap_or_else(|| terminal_result(&end, started[index]));
                            blocks.push(tool_result_block(call, &result));
                        }
                        yield ToolBatchEvent::Timing {
                            preflight_ms,
                            tool_exec_ms,
                        };
                        yield ToolBatchEvent::Done {
                            blocks,
                            end_invocation: merged.end_invocation,
                        };
                        return;
                    }
                }
            }
        }

        let mut blocks = Vec::with_capacity(count);
        for (index, call) in calls.iter().enumerate() {
            let result = results[index]
                .clone()
                .unwrap_or_else(|| terminal_result(&end, started[index]));
            blocks.push(tool_result_block(call, &result));
        }
        yield ToolBatchEvent::Timing {
            preflight_ms,
            tool_exec_ms,
        };
        match end {
            BatchEnd::Completed => yield ToolBatchEvent::Done {
                blocks,
                end_invocation: false,
            },
            BatchEnd::Cancelled => yield ToolBatchEvent::Cancelled { blocks },
            BatchEnd::Failed(error) => yield ToolBatchEvent::Failed { error, blocks },
        }
    }
    .boxed()
}
