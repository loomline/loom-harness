use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use futures::stream::BoxStream;
use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::{AgentEndReason, AgentEvent};
use crate::execution::{ExecutionFrame, InvocationContext, ToolResumeContext};
use crate::guard::{guard_hook, guard_sync};
use crate::hooks::{DEFAULT_MAX_CONTINUATIONS, HookEvent};
use crate::message::{AgentInput, ContentBlock, Message, StopReason};
use crate::observability::{SPAN_AGENT_INVOCATION, SPAN_AGENT_STEP};
use crate::run::{RunControl, SteerHandle};
use crate::timing::TurnTiming;
use crate::tool::Tool;
use crate::tool_batch::{ToolBatchEvent, ToolCallSpec, run_tool_batch};
use crate::tool_exec::ToolExec;
use crate::toolkit::TurnToolkitGuard;

use super::Agent;
use super::loop_helpers::{
    InFlightSteerGuard, PhaseExit, RunState, StepEnv, envelope, resolve_tool_definitions,
};
use super::loop_model_attempt::{ModelAttemptEvent, ModelAttemptInputs, run_model_attempts};
use super::loop_prep::{
    StartupOutcome, apply_pending_model_switch, drain_turn_steers, prepare_system_prompt,
    prepare_turn_toolkit, run_startup_hooks,
};
use super::loop_settle::{run_before_settle, run_turn_end_hooks};

pub(super) fn run_agent_loop(
    agent: Agent,
    context: Vec<Message>,
    mut input: AgentInput,
    resume_contexts: HashMap<String, ToolResumeContext>,
    cancel: CancellationToken,
    control: Arc<RunControl>,
    steering: SteerHandle,
) -> BoxStream<'static, crate::execution::AgentEventEnvelope> {
    Box::pin(async_stream::stream! {
        let _in_flight_steer_guard = InFlightSteerGuard(steering.clone());
        let Agent {
            mut provider,
            tools,
            toolkit,
            active_turn_toolkit,
            hooks,
            middlewares,
            projector,
            invocation_context,
            operation_commit,
            effect_commit,
            model_switch,
            mut config,
            in_flight: _,
        } = agent;
        let invocation = invocation_context
            .map(|ctx| ctx.with_cancel(cancel.clone()))
            .unwrap_or_else(|| InvocationContext::minimal(cancel.clone()));
        let inv_ref = invocation.execution_ref();
        let inv_ctx = invocation.readonly(ExecutionFrame::Invocation);
        let inv_end_ctx = invocation.readonly_with_cancel(
            ExecutionFrame::Invocation,
            CancellationToken::new(),
        );
        let invocation_span = tracing::info_span!(
            SPAN_AGENT_INVOCATION,
            session_id = %inv_ref.session_id,
            agent_id = %inv_ref.agent_id,
            invocation_id = %inv_ref.invocation_id,
            operation_id = inv_ref.operation_id.as_deref().unwrap_or(""),
        );
        let stream_owner = if middlewares.is_empty() {
            "model provider"
        } else {
            "model stream"
        };

        yield envelope(&inv_ref, ExecutionFrame::Invocation, AgentEvent::AgentStart);
        match run_startup_hooks(&hooks, &inv_ctx, &cancel, &mut input).await {
            StartupOutcome::Ready => {}
            StartupOutcome::Claimed => {
                steering.close();
                let _ = guard_hook(hooks.emit(
                    &inv_end_ctx,
                    &HookEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    },
                ))
                .await;
                yield envelope(
                    &inv_ref,
                    ExecutionFrame::Invocation,
                    AgentEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    },
                );
                let _ = guard_hook(hooks.emit(
                    &inv_end_ctx,
                    &HookEvent::RunSettled {
                        reason: AgentEndReason::Completed,
                    },
                ))
                .await;
                return;
            }
            StartupOutcome::Failed { reason, error } => {
                if let Some(error) = error {
                    yield envelope(&inv_ref, ExecutionFrame::Invocation, AgentEvent::Error { error });
                }
                steering.close();
                let _ = guard_hook(hooks.emit(
                    &inv_end_ctx,
                    &HookEvent::AgentEnd {
                        reason: reason.clone(),
                    },
                ))
                .await;
                yield envelope(&inv_ref, ExecutionFrame::Invocation, AgentEvent::AgentEnd { reason: reason.clone() });
                let _ = guard_hook(hooks.emit(
                    &inv_end_ctx,
                    &HookEvent::RunSettled { reason },
                ))
                .await;
                return;
            }
        }

        let mut messages = context;
        let initial_message = if !input.is_empty() {
            let message = input.to_user_message();
            messages.push(message.clone());
            Some(message)
        } else {
            None
        };
        let mut state = RunState::new(messages, initial_message);
        let mut turn: usize = 0;
        let mut consecutive_continuations: usize = 0;

        let end_reason = 'run: loop {
            if cancel.is_cancelled() {
                break 'run AgentEndReason::Cancelled;
            }
            if let Some(max) = config.max_turns
                && turn >= max
            {
                break 'run AgentEndReason::MaxTurns;
            }
            turn += 1;
            state.turn_timing = TurnTiming::default();
            state.turn_timing_pending = true;
            let step_frame = ExecutionFrame::Step {
                index: u32::try_from(turn).unwrap_or(u32::MAX),
            };
            let step_ctx = invocation.readonly(step_frame.clone());
            let turn_span = tracing::info_span!(
                parent: &invocation_span,
                SPAN_AGENT_STEP,
                turn,
                session_id = %inv_ref.session_id,
                agent_id = %inv_ref.agent_id,
                invocation_id = %inv_ref.invocation_id,
                operation_id = inv_ref.operation_id.as_deref().unwrap_or(""),
            );
            let step_env = StepEnv {
                hooks: &hooks,
                inv_ref: &inv_ref,
                step_frame: &step_frame,
                step_ctx: &step_ctx,
                cancel: &cancel,
                turn_span: &turn_span,
            };
            if turn > 1
                && let Err(exit) = drain_turn_steers(&step_env, &steering, &mut state).await
            {
                match exit {
                    PhaseExit::Cancelled => break 'run AgentEndReason::Cancelled,
                    PhaseExit::Error { frame, error } => {
                        yield envelope(&inv_ref, frame, AgentEvent::Error { error });
                        break 'run AgentEndReason::Error;
                    }
                }
            }

            if let Err(error) =
                apply_pending_model_switch(model_switch.as_ref(), &mut provider, &mut config)
            {
                yield envelope(&inv_ref, step_frame.clone(), AgentEvent::Error { error });
                break 'run AgentEndReason::Error;
            }

            let prompt = match prepare_system_prompt(
                &step_env,
                &config.system_prompt,
                &middlewares,
            )
            .await
            {
                Ok(prompt) => prompt,
                Err(PhaseExit::Cancelled) => break 'run AgentEndReason::Cancelled,
                Err(PhaseExit::Error { frame, error }) => {
                    yield envelope(&inv_ref, frame, AgentEvent::Error { error });
                    break 'run AgentEndReason::Error;
                }
            };
            let turn_toolkit = match prepare_turn_toolkit(&step_env, toolkit.as_ref()).await {
                Ok(tk) => tk,
                Err(PhaseExit::Cancelled) => break 'run AgentEndReason::Cancelled,
                Err(PhaseExit::Error { frame, error }) => {
                    yield envelope(&inv_ref, frame, AgentEvent::Error { error });
                    break 'run AgentEndReason::Error;
                }
            };
            let _turn_toolkit_guard = TurnToolkitGuard::install(
                Arc::clone(&active_turn_toolkit),
                turn_toolkit.clone(),
            );
            let (tool_definitions, tool_specs) =
                match resolve_tool_definitions(turn_toolkit.as_ref(), &tools) {
                    Ok(pair) => pair,
                    Err(error) => {
                        yield envelope(&inv_ref, step_frame.clone(), AgentEvent::Error { error });
                        break 'run AgentEndReason::Error;
                    }
                };
            let rendered_system = prompt.render();

            let assistant = {
                let mut attempt_stream = run_model_attempts(
                    ModelAttemptInputs {
                        provider: &provider,
                        hooks: &hooks,
                        middlewares: &middlewares,
                        projector: projector.as_ref(),
                        effect_commit: effect_commit.as_ref(),
                        config: &config,
                        invocation: &invocation,
                        inv_ref: &inv_ref,
                        step_frame: &step_frame,
                        step_ctx: &step_ctx,
                        cancel: &cancel,
                        steering: &steering,
                        prompt: &prompt,
                        rendered_system: &rendered_system,
                        tool_definitions: &tool_definitions,
                        tool_specs: &tool_specs,
                        turn,
                        turn_span: &turn_span,
                        stream_owner,
                    },
                    &mut state,
                );
                loop {
                    match attempt_stream.next().await {
                        Some(ModelAttemptEvent::Envelope(env)) => yield *env,
                        Some(ModelAttemptEvent::Done(msg)) => break Ok(*msg),
                        Some(ModelAttemptEvent::End(reason)) => break Err(reason),
                        None => break Err(AgentEndReason::Error),
                    }
                }
            };
            let assistant = match assistant {
                Ok(msg) => msg,
                Err(reason) => break 'run reason,
            };

            let tool_calls: Vec<ToolCallSpec> = assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        arguments_error,
                    } => Some(ToolCallSpec {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        arguments_error: arguments_error.clone(),
                    }),
                    _ => None,
                })
                .collect();
            let has_tool_calls = !tool_calls.is_empty();

            if cancel.is_cancelled() && !has_tool_calls {
                break 'run AgentEndReason::Cancelled;
            }

            let mut end_invocation_requested = false;
            if has_tool_calls {
                let (active_tools, origins): (Vec<Arc<dyn Tool>>, HashMap<_, _>) =
                    match &turn_toolkit {
                        Some(toolkit) => {
                            match guard_sync(ErrorPhase::Tool, "active tools", || {
                                toolkit.active_tools_with_origins()
                            }) {
                                Ok(pairs) => {
                                    let mut active_tools = Vec::with_capacity(pairs.len());
                                    let mut origins = HashMap::with_capacity(pairs.len());
                                    for (tool, origin) in pairs {
                                        origins.insert(tool.name().to_string(), origin);
                                        active_tools.push(tool);
                                    }
                                    (active_tools, origins)
                                }
                                Err(error) => {
                                    yield envelope(&inv_ref, step_frame.clone(), AgentEvent::Error { error });
                                    break 'run AgentEndReason::Error;
                                }
                            }
                        }
                        None => (tools.clone(), HashMap::new()),
                    };
                let exec = ToolExec {
                    tools: active_tools,
                    origins,
                    hooks: hooks.clone(),
                    middlewares: middlewares.clone(),
                    config: config.clone(),
                    cancel: cancel.clone(),
                    nested_depth: 0,
                    invocation: invocation.clone(),
                    operation_commit: operation_commit.clone(),
                    effect_commit: effect_commit.clone(),
                    resume_contexts: resume_contexts.clone(),
                };
                let mut batch = run_tool_batch(
                    exec,
                    tool_calls,
                    assistant.stop_reason.clone(),
                    turn_span.clone(),
                );
                let batch_result = loop {
                    match batch.next().await {
                        Some(ToolBatchEvent::Event(env)) => yield *env,
                        Some(ToolBatchEvent::Timing {
                            preflight_ms,
                            tool_exec_ms,
                        }) => {
                            state.turn_timing.record_preflight(preflight_ms);
                            state.turn_timing.record_tool_exec(tool_exec_ms);
                        }
                        Some(ToolBatchEvent::Done {
                            blocks,
                            end_invocation,
                        }) => {
                            end_invocation_requested = end_invocation;
                            break Ok((blocks, None));
                        }
                        Some(ToolBatchEvent::Suspended { blocks, .. }) => {
                            break Ok((blocks, Some(AgentEndReason::Suspended)));
                        }
                        Some(ToolBatchEvent::Cancelled { blocks }) => {
                            break Ok((blocks, Some(AgentEndReason::Cancelled)));
                        }
                        Some(ToolBatchEvent::Failed { error, blocks }) => {
                            break Err((error, blocks));
                        }
                        None => {
                            let error = LoomError::new(
                                ErrorKind::Internal,
                                "tool batch stream ended without a result",
                            );
                            yield envelope(&inv_ref, step_frame.clone(), AgentEvent::Error { error });
                            break 'run AgentEndReason::Error;
                        }
                    }
                };
                let (blocks, end_reason) = match batch_result {
                    Ok((blocks, reason)) => (blocks, reason),
                    Err((error, blocks)) => {
                        if !blocks.is_empty() {
                            let message = Message::tool_results(blocks);
                            state.messages.push(message.clone());
                            yield envelope(&inv_ref, step_frame.clone(), AgentEvent::MessageStart {
                                message: message.clone(),
                            });
                            yield envelope(&inv_ref, step_frame.clone(), AgentEvent::MessageEnd { message });
                        }
                        yield envelope(&inv_ref, step_frame.clone(), AgentEvent::Error { error });
                        break 'run AgentEndReason::Error;
                    }
                };
                if !blocks.is_empty() {
                    let message = Message::tool_results(blocks);
                    state.messages.push(message.clone());
                    yield envelope(&inv_ref, step_frame.clone(), AgentEvent::MessageStart {
                        message: message.clone(),
                    });
                    yield envelope(&inv_ref, step_frame.clone(), AgentEvent::MessageEnd { message });
                }
                if let Some(reason) = end_reason {
                    break 'run reason;
                }
            }

            if has_tool_calls {
                consecutive_continuations = 0;
            }
            let continuation_active = consecutive_continuations > 0;
            state.turn_end_hook_attempted = true;
            let turn_end_outcome = match run_turn_end_hooks(
                &step_env,
                turn,
                continuation_active,
                &mut state.messages,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(PhaseExit::Cancelled) => break 'run AgentEndReason::Cancelled,
                Err(PhaseExit::Error { frame, error }) => {
                    yield envelope(&inv_ref, frame, AgentEvent::Error { error });
                    break 'run AgentEndReason::Error;
                }
            };
            for env in turn_end_outcome.events {
                yield env;
            }
            let force_continue_requested = turn_end_outcome.force_continue;

            if let Err(e) = guard_hook(hooks.emit(&step_ctx, &HookEvent::TurnEnd { turn }))
                .instrument(turn_span.clone())
                .await
            {
                if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                    break 'run AgentEndReason::Cancelled;
                }
                yield envelope(&inv_ref, step_frame.clone(), AgentEvent::Error { error: e });
                break 'run AgentEndReason::Error;
            }
            state.turn_open = false;
            turn_span.in_scope(|| {
                state
                    .turn_timing
                    .emit_turn(turn, &inv_ref.session_id, &inv_ref.invocation_id);
            });
            state.turn_timing_pending = false;
            yield envelope(&inv_ref, step_frame.clone(), AgentEvent::TurnEnd { turn });

            if cancel.is_cancelled() {
                break 'run AgentEndReason::Cancelled;
            }
            if end_invocation_requested {
                break 'run AgentEndReason::Completed;
            }
            if has_tool_calls && control.stop_after_batch.load(Ordering::Acquire) {
                break 'run AgentEndReason::Completed;
            }
            if control.stop_after_turn.load(Ordering::Acquire) {
                break 'run AgentEndReason::Completed;
            }
            if has_tool_calls {
                continue 'run;
            }
            let mut continuation_cap_hit = false;
            if force_continue_requested {
                if consecutive_continuations < DEFAULT_MAX_CONTINUATIONS {
                    consecutive_continuations += 1;
                    continue 'run;
                }
                hooks.record_continuation_cap_refusal();
                continuation_cap_hit = true;
            }
            if !continuation_cap_hit && steering.is_empty() {
                let settle_outcome = match run_before_settle(
                    &step_env,
                    &mut consecutive_continuations,
                    &mut state.messages,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(PhaseExit::Cancelled) => break 'run AgentEndReason::Cancelled,
                    Err(PhaseExit::Error { frame, error }) => {
                        yield envelope(&inv_ref, frame, AgentEvent::Error { error });
                        break 'run AgentEndReason::Error;
                    }
                };
                for env in settle_outcome.events {
                    yield env;
                }
                if settle_outcome.force_continue {
                    continue 'run;
                }
            }
            if steering.close_if_empty() {
                break 'run AgentEndReason::Completed;
            }
            continue 'run;
        };

        steering.close_and_requeue_in_flight();
        if state.turn_timing_pending {
            let timing_turn = state.open_turn.max(turn);
            state
                .turn_timing
                .emit_turn(timing_turn, &inv_ref.session_id, &inv_ref.invocation_id);
            state.turn_timing_pending = false;
        }
        let open_step_frame = ExecutionFrame::Step {
            index: u32::try_from(state.open_turn).unwrap_or(u32::MAX),
        };
        if let Some(partial) = state.assistant.take() {
            let stop_reason = match &end_reason {
                AgentEndReason::Cancelled => StopReason::Cancelled,
                _ => StopReason::Error,
            };
            let message = partial.finish(stop_reason);
            state.messages.push(message.clone());
            yield envelope(&inv_ref, open_step_frame.clone(), AgentEvent::MessageEnd { message });
        }
        if state.turn_open {
            let close_ctx = invocation.readonly_with_cancel(
                open_step_frame.clone(),
                CancellationToken::new(),
            );
            if !state.turn_end_hook_attempted
                && let Err(e) = guard_hook(
                    hooks.emit(&close_ctx, &HookEvent::TurnEnd { turn: state.open_turn }),
                )
                .await
            {
                yield envelope(&inv_ref, open_step_frame.clone(), AgentEvent::Error { error: e });
            }
            yield envelope(&inv_ref, open_step_frame, AgentEvent::TurnEnd { turn: state.open_turn });
        }

        let settled_reason = match guard_hook(hooks.emit(
            &inv_end_ctx,
            &HookEvent::AgentEnd {
                reason: end_reason.clone(),
            },
        ))
        .await
        {
            Ok(()) => {
                yield envelope(&inv_ref, ExecutionFrame::Invocation, AgentEvent::AgentEnd {
                    reason: end_reason.clone(),
                });
                end_reason
            }
            Err(e) => {
                yield envelope(&inv_ref, ExecutionFrame::Invocation, AgentEvent::Error { error: e });
                yield envelope(&inv_ref, ExecutionFrame::Invocation, AgentEvent::AgentEnd {
                    reason: AgentEndReason::Error,
                });
                AgentEndReason::Error
            }
        };
        let _ = guard_hook(hooks.emit(
            &inv_end_ctx,
            &HookEvent::RunSettled {
                reason: settled_reason,
            },
        ))
        .await;
    })
}
