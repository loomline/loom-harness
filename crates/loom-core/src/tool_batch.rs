//! Tool-batch orchestration: sequential preflight followed by execution.
//!
//! Preflight resolves, validates, and permission-gates every call in assistant
//! source order before any tool body runs. That keeps approval prompts and
//! hook side effects deterministic even when allowed calls execute in parallel.
//! The stream yields `AgentEvent`s for the loop and terminates with either the
//! tool-result blocks to append to the transcript or a cancellation/error.
//! Cancellation and failure still close every started call, synthesize paired
//! lifecycle events for calls preflight never started, and return blocks for
//! every requested call in source order so the transcript never strands a tool
//! call without a result.

use std::sync::Arc;

use futures::future::Either;
use futures::{StreamExt, stream::BoxStream};
use serde_json::Value;
use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
use crate::event::AgentEvent;
use crate::guard::guard_hook;
use crate::hooks::{HookEvent, ToolCallContext};
use crate::message::{ContentBlock, StopReason, ToolResult};
use crate::tool::{Tool, ToolUpdateSender};
use crate::tool_exec::{
    PreflightOutcome, ToolExec, ToolOutcome, execute_tool_call, preflight_tool_call,
};

const TRUNCATED_TOOL_CALL_MESSAGE: &str = "tool call not executed: response was truncated by the token limit; arguments may be incomplete";

#[derive(Debug, Clone)]
pub(crate) struct ToolCallSpec {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: Value,
    pub(crate) arguments_error: Option<String>,
}

enum PreparedState {
    Execute {
        tool: Arc<dyn Tool>,
        call: ToolCallContext,
        sequential: bool,
    },
    Result(ToolResult),
}

struct PreparedCall {
    index: usize,
    state: PreparedState,
}

enum BatchEnd {
    Completed,
    Cancelled,
    Failed(LoomError),
}

pub(crate) enum ToolBatchEvent {
    Event(AgentEvent),
    /// All calls finished; append these tool-result blocks to the transcript.
    Done {
        blocks: Vec<ContentBlock>,
    },
    /// The batch was cancelled; blocks cover every call in source order.
    Cancelled {
        blocks: Vec<ContentBlock>,
    },
    /// The batch failed; blocks cover every call in source order.
    Failed {
        error: LoomError,
        blocks: Vec<ContentBlock>,
    },
}

struct CallTokensGuard {
    tokens: Vec<Option<CancellationToken>>,
}

impl CallTokensGuard {
    fn new(count: usize) -> Self {
        Self {
            tokens: vec![None; count],
        }
    }

    fn set(&mut self, index: usize, token: CancellationToken) {
        self.tokens[index] = Some(token);
    }

    fn finish(&mut self, index: usize) {
        self.tokens[index] = None;
    }

    fn cancel_unfinished(&self, started: &[bool], ended: &[bool]) {
        for (index, token) in self.tokens.iter().enumerate() {
            if started[index]
                && !ended[index]
                && let Some(token) = token
            {
                token.cancel();
            }
        }
    }
}

impl Drop for CallTokensGuard {
    fn drop(&mut self) {
        for token in self.tokens.iter().flatten() {
            token.cancel();
        }
    }
}

fn tool_result_block(call: &ToolCallSpec, result: &ToolResult) -> ContentBlock {
    ContentBlock::tool_result(
        call.id.clone(),
        Some(call.name.clone()),
        result.content.clone(),
        result.is_error,
    )
}

fn terminal_result(end: &BatchEnd) -> ToolResult {
    match end {
        BatchEnd::Cancelled => ToolResult::error_kind(ErrorKind::Cancelled, "tool call cancelled"),
        BatchEnd::Failed(error) => ToolResult::with_error(error.clone(), error.message.clone()),
        BatchEnd::Completed => {
            ToolResult::error_kind(ErrorKind::Internal, "tool call produced no result")
        }
    }
}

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
            let mut blocks = Vec::with_capacity(tool_calls.len());
            for call in &tool_calls {
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                // Truncated arguments may be semantically broken; hooks and
                // execution are skipped for this synthetic error result.
                let result = ToolResult::error_kind(
                    ErrorKind::InvalidRequest,
                    TRUNCATED_TOOL_CALL_MESSAGE,
                );
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    result: result.clone(),
                    is_error: true,
                });
                blocks.push(tool_result_block(call, &result));
            }
            yield ToolBatchEvent::Done { blocks };
            return;
        }

        let calls = tool_calls;
        let count = calls.len();
        let mut results: Vec<Option<ToolResult>> = (0..count).map(|_| None).collect();
        let mut started = vec![false; count];
        let mut ended = vec![false; count];
        let mut end = BatchEnd::Completed;
        let mut prepared: Vec<PreparedCall> = Vec::with_capacity(count);

        for (index, call) in calls.iter().enumerate() {
            if exec.cancel.is_cancelled() {
                end = BatchEnd::Cancelled;
                break;
            }
            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
            started[index] = true;
            if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                arguments: call.arguments.clone(),
            }))
            .instrument(turn_span.clone())
            .await
            {
                end = BatchEnd::Failed(e);
                break;
            }
            match preflight_tool_call(
                &exec,
                call.id.clone(),
                call.name.clone(),
                call.arguments.clone(),
                call.arguments_error.clone(),
            )
            .await
            {
                PreflightOutcome::Cancelled => {
                    end = BatchEnd::Cancelled;
                    break;
                }
                PreflightOutcome::Execute {
                    tool,
                    call: ctx,
                    sequential,
                } => {
                    prepared.push(PreparedCall {
                        index,
                        state: PreparedState::Execute {
                            tool,
                            call: ctx,
                            sequential,
                        },
                    });
                }
                PreflightOutcome::Result { result } => {
                    // Preflight failures are already final. Record them now so
                    // a later cancellation or hook failure in preflight still
                    // closes this call with its real diagnostic instead of a
                    // synthetic batch-level error.
                    results[index] = Some(result.clone());
                    prepared.push(PreparedCall {
                        index,
                        state: PreparedState::Result(result),
                    });
                }
            }
        }

        if matches!(&end, BatchEnd::Completed) {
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
                        PreparedState::Result(result) => {
                            results[index] = Some(result.clone());
                            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                result: result.clone(),
                                is_error: result.is_error,
                            });
                            ended[index] = true;
                            if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                is_error: result.is_error,
                            }))
                            .instrument(turn_span.clone())
                            .await
                            {
                                end = BatchEnd::Failed(e);
                                break 'sequential;
                            }
                        }
                        PreparedState::Execute { tool, call: ctx, .. } => {
                            let (tx, mut rx) =
                                futures::channel::mpsc::unbounded::<Value>();
                            let mut call_fut = Box::pin(
                                execute_tool_call(
                                    exec.clone(),
                                    tool,
                                    ctx,
                                    Some(ToolUpdateSender::new(tx)),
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
                                        yield ToolBatchEvent::Event(
                                            AgentEvent::ToolExecutionUpdate {
                                                tool_call_id: call.id.clone(),
                                                tool_name: call.name.clone(),
                                                update,
                                            },
                                        );
                                    }
                                    Err(None) => updates_open = false,
                                }
                            };
                            while let Ok(update) = rx.try_recv() {
                                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    update,
                                });
                            }
                            match outcome {
                                ToolOutcome::Cancelled => {
                                    end = BatchEnd::Cancelled;
                                    break 'sequential;
                                }
                                ToolOutcome::Done { result } => {
                                    results[index] = Some(result.clone());
                                    yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        result: result.clone(),
                                        is_error: result.is_error,
                                    });
                                    ended[index] = true;
                                    if let Err(e) =
                                        guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                                            tool_call_id: call.id.clone(),
                                            tool_name: call.name.clone(),
                                            is_error: result.is_error,
                                        }))
                                        .instrument(turn_span.clone())
                                        .await
                                    {
                                        end = BatchEnd::Failed(e);
                                        break 'sequential;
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
                        PreparedState::Result(result) => {
                            results[index] = Some(result.clone());
                            let call = &calls[index];
                            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                result: result.clone(),
                                is_error: result.is_error,
                            });
                            ended[index] = true;
                            if let Err(e) =
                                guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    is_error: result.is_error,
                                }))
                                .instrument(turn_span.clone())
                                .await
                            {
                                end = BatchEnd::Failed(e);
                                break;
                            }
                            if exec.cancel.is_cancelled() {
                                end = BatchEnd::Cancelled;
                                break;
                            }
                        }
                        PreparedState::Execute { tool, call: ctx, .. } => {
                            pending_count += 1;
                            call_tokens.set(index, ctx.cancel.clone());
                            let exec = exec.clone();
                            let tool = tool.clone();
                            let shared_tx = update_tx.clone();
                            let call_span = turn_span.clone();
                            pending.push(async move {
                                let (tx, mut rx) =
                                    futures::channel::mpsc::unbounded::<Value>();
                                let mut call_fut = Box::pin(
                                    execute_tool_call(
                                        exec,
                                        tool,
                                        ctx,
                                        Some(ToolUpdateSender::new(tx)),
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
                                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    update,
                                });
                            }
                            match outcome {
                                ToolOutcome::Cancelled => {
                                    end = BatchEnd::Cancelled;
                                    break 'parallel;
                                }
                                ToolOutcome::Done { result } => {
                                    results[index] = Some(result.clone());
                                    let call = &calls[index];
                                    yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        result: result.clone(),
                                        is_error: result.is_error,
                                    });
                                    ended[index] = true;
                                    call_tokens.finish(index);
                                    if let Err(e) =
                                        guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                                            tool_call_id: call.id.clone(),
                                            tool_name: call.name.clone(),
                                            is_error: result.is_error,
                                        }))
                                        .instrument(turn_span.clone())
                                        .await
                                    {
                                        end = BatchEnd::Failed(e);
                                        break 'parallel;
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
                            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                update,
                            });
                        }
                        ParallelStep::Update(None) => updates_open = false,
                    }
                }
                // Aborting a parallel batch drops the remaining futures, so
                // cancel their call tokens as well; otherwise a sibling tool
                // that handed its token to background work keeps running.
                if !matches!(&end, BatchEnd::Completed) {
                    call_tokens.cancel_unfinished(&started, &ended);
                }
                while let Ok((index, update)) = update_rx.try_recv() {
                    let call = &calls[index];
                    yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        update,
                    });
                }
            }
        }

        // Close every started call that has no terminal event yet, synthesizing
        // a cancellation/failure result. Calls that preflight aborted before
        // starting still produce result blocks, so match the MaxTokens branch
        // and emit synthetic start/end lifecycle events without hooks. Then
        // emit source-ordered blocks for every requested call.
        for index in 0..count {
            let call = &calls[index];
            if !started[index] {
                let result = results[index]
                    .clone()
                    .unwrap_or_else(|| terminal_result(&end));
                results[index] = Some(result.clone());
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                let is_error = result.is_error;
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    result,
                    is_error,
                });
            } else if !ended[index] {
                let result = results[index]
                    .clone()
                    .unwrap_or_else(|| terminal_result(&end));
                results[index] = Some(result.clone());
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    result: result.clone(),
                    is_error: result.is_error,
                });
                if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    is_error: result.is_error,
                }))
                .instrument(turn_span.clone())
                .await
                {
                    // Keep the batch reason that already closed these calls;
                    // a hook failure here must not mask the original error.
                    if matches!(&end, BatchEnd::Completed) {
                        end = BatchEnd::Failed(e);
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
        let mut blocks = Vec::with_capacity(count);
        for (index, call) in calls.iter().enumerate() {
            let result = results[index]
                .clone()
                .unwrap_or_else(|| terminal_result(&end));
            blocks.push(tool_result_block(call, &result));
        }
        match end {
            BatchEnd::Completed => yield ToolBatchEvent::Done { blocks },
            BatchEnd::Cancelled => yield ToolBatchEvent::Cancelled { blocks },
            BatchEnd::Failed(error) => yield ToolBatchEvent::Failed { error, blocks },
        }
    }
    .boxed()
}

enum ParallelStep {
    Outcome(Option<(usize, ToolOutcome)>),
    Update(Option<(usize, Value)>),
}
