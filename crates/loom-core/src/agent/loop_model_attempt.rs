//! Model-request assembly, turn-start/steer emission, and streaming
//! consumption (including compaction re-projection draining) for
//! [`super::loop_runner`].

use std::sync::Arc;

use futures::stream::BoxStream;
use tracing::Instrument;

use crate::assistant::PartialAssistant;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
use crate::event::{
    AgentEndReason, AgentEvent, CompactionOutcome, CompactionTrigger, MessageDelta, ModelEvent,
};
use crate::execution::{
    AgentEventEnvelope, EffectCommitPort, ExecutionFrame, ExecutionRef, InvocationContext,
    ReadonlyContext,
};
use crate::guard::guard_hook;
use crate::hooks::{HookEvent, HookRegistry};
use crate::message::Message;
use crate::middleware::MiddlewareRegistry;
use crate::observability::SPAN_MODEL_CALL;
use crate::projector::{
    AssembleRequestArgs, AssembledModelRequest, ModelRequestAssembly, NextEvent, RequestProjector,
    StartModelStreamArgs, StartStreamOutcome, assemble_model_request, next_or_cancel,
    record_model_error, start_model_stream,
};
use crate::prompt::SystemPrompt;
use crate::provider::ModelProvider;
use crate::run::SteerHandle;
use crate::timing::StreamTimer;
use crate::tool::{ToolDefinition, ToolSpec};

use super::AgentConfig;
use super::loop_helpers::{RunState, commit_model_suspension, compaction_frame, envelope};

/// Items emitted by [`run_model_attempts`] so the outer loop yields every event
/// immediately without buffering and preserves exact drop/ack ordering.
pub(super) enum ModelAttemptEvent {
    Envelope(Box<AgentEventEnvelope>),
    Done(Box<Message>),
    End(AgentEndReason),
}

pub(super) struct ModelAttemptInputs<'a> {
    pub(super) provider: &'a Arc<dyn ModelProvider>,
    pub(super) hooks: &'a HookRegistry,
    pub(super) middlewares: &'a MiddlewareRegistry,
    pub(super) projector: &'a dyn RequestProjector,
    pub(super) effect_commit: Option<&'a Arc<dyn EffectCommitPort>>,
    pub(super) config: &'a AgentConfig,
    pub(super) invocation: &'a InvocationContext,
    pub(super) inv_ref: &'a ExecutionRef,
    pub(super) step_frame: &'a ExecutionFrame,
    pub(super) step_ctx: &'a ReadonlyContext,
    pub(super) cancel: &'a CancellationToken,
    pub(super) steering: &'a SteerHandle,
    pub(super) prompt: &'a SystemPrompt,
    pub(super) rendered_system: &'a str,
    pub(super) tool_definitions: &'a [ToolDefinition],
    pub(super) tool_specs: &'a [ToolSpec],
    pub(super) turn: usize,
    pub(super) turn_span: &'a tracing::Span,
    pub(super) stream_owner: &'static str,
}

/// Assemble and stream model attempts for a single turn, looping on post-commit
/// compaction re-projections until a terminal assistant message arrives or the
/// run exits.
pub(super) fn run_model_attempts<'a>(
    inputs: ModelAttemptInputs<'a>,
    state: &'a mut RunState,
) -> BoxStream<'a, ModelAttemptEvent> {
    Box::pin(async_stream::stream! {
        let ModelAttemptInputs {
            provider,
            hooks,
            middlewares,
            projector,
            effect_commit,
            config,
            invocation,
            inv_ref,
            step_frame,
            step_ctx,
            cancel,
            steering,
            prompt,
            rendered_system,
            tool_definitions,
            tool_specs,
            turn,
            turn_span,
            stream_owner,
        } = inputs;
        let mut reprojection_attempt: usize = 0;
        let mut overflow_compaction_attempt: usize = 0;
        let model_call_id = format!("{}-model-{turn}", invocation.identity().invocation_id);

        loop {
            let model_attempt = invocation.model_attempt(
                model_call_id.clone(),
                u32::try_from(reprojection_attempt + 1).unwrap_or(u32::MAX),
                cancel.clone(),
            );
            let mut current_model_attempt = model_attempt.attempt;
            let attempt_frame = model_attempt.frame();
            let attempt_ctx = invocation.readonly(attempt_frame.clone());
            let AssembledModelRequest {
                request,
                gate_approved,
            } = match assemble_model_request(AssembleRequestArgs {
                model: &config.model,
                messages: &state.messages,
                prompt,
                rendered_system,
                tool_definitions,
                tool_specs,
                params: &config.params,
                attempt: &model_attempt,
                ctx: &attempt_ctx,
                projector,
                hooks,
                reprojection_attempt,
                overflow_compaction_attempt,
                emit_system_prompt_assembled: reprojection_attempt == 0,
                permission_mode: &config.permission_mode,
                permission_broker: config.permission_broker.as_ref(),
                durable_confirmations: config.durable_confirmations,
                turn_span,
            })
            .await
            {
                Ok(ModelRequestAssembly::Ready(assembled)) => *assembled,
                Ok(ModelRequestAssembly::Suspended(suspension)) => {
                    if let Err(error) =
                        commit_model_suspension(effect_commit, inv_ref, *suspension).await
                    {
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            attempt_frame,
                            AgentEvent::Error { error },
                        )));
                        yield ModelAttemptEvent::End(AgentEndReason::Error);
                        return;
                    }
                    yield ModelAttemptEvent::End(AgentEndReason::Suspended);
                    return;
                }
                Err(error) => {
                    if cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
                        yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                        return;
                    }
                    yield ModelAttemptEvent::Envelope(Box::new(envelope(
                        inv_ref,
                        attempt_frame,
                        AgentEvent::Error { error },
                    )));
                    yield ModelAttemptEvent::End(AgentEndReason::Error);
                    return;
                }
            };

            if reprojection_attempt == 0 {
                yield ModelAttemptEvent::Envelope(Box::new(envelope(
                    inv_ref,
                    step_frame.clone(),
                    AgentEvent::TurnStart { turn },
                )));
                state.turn_open = true;
                state.open_turn = turn;
                state.turn_end_hook_attempted = false;
                if let Err(e) = guard_hook(hooks.emit(step_ctx, &HookEvent::TurnStart { turn }))
                    .instrument(turn_span.clone())
                    .await
                {
                    if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                        yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                        return;
                    }
                    yield ModelAttemptEvent::Envelope(Box::new(envelope(
                        inv_ref,
                        step_frame.clone(),
                        AgentEvent::Error { error: e },
                    )));
                    yield ModelAttemptEvent::End(AgentEndReason::Error);
                    return;
                }
                if turn == 1 {
                    if let Some(message) = state.initial_message.take() {
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            step_frame.clone(),
                            AgentEvent::MessageStart {
                                message: message.clone(),
                            },
                        )));
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            step_frame.clone(),
                            AgentEvent::MessageEnd { message },
                        )));
                    }
                } else {
                    for (steer_id, message) in std::mem::take(&mut state.pending_user_events) {
                        if cancel.is_cancelled() {
                            yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                            return;
                        }
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            step_frame.clone(),
                            AgentEvent::MessageStart {
                                message: message.clone(),
                            },
                        )));
                        // Acknowledge synchronously before yielding MessageEnd so
                        // dropping the stream right after MessageStart still
                        // recovers this steer, while dropping right after
                        // MessageEnd recovers only later steers.
                        steering.ack_delivered(steer_id);
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            step_frame.clone(),
                            AgentEvent::MessageEnd { message },
                        )));
                    }
                }
                state.assistant = Some(PartialAssistant::default());
                yield ModelAttemptEvent::Envelope(Box::new(envelope(
                    inv_ref,
                    attempt_frame.clone(),
                    AgentEvent::MessageStart {
                        message: Message::assistant(Vec::new()),
                    },
                )));
                if let Err(e) = guard_hook(hooks.emit(
                    &attempt_ctx,
                    &HookEvent::ModelCallStart {
                        model: request.model.clone(),
                    },
                ))
                .instrument(turn_span.clone())
                .await
                {
                    if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                        yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                        return;
                    }
                    yield ModelAttemptEvent::Envelope(Box::new(envelope(
                        inv_ref,
                        attempt_frame,
                        AgentEvent::Error { error: e },
                    )));
                    yield ModelAttemptEvent::End(AgentEndReason::Error);
                    return;
                }
            }

            let model_span = tracing::info_span!(
                parent: turn_span,
                SPAN_MODEL_CALL,
                model = %request.model,
                session_id = %inv_ref.session_id,
                agent_id = %inv_ref.agent_id,
                invocation_id = %inv_ref.invocation_id,
                operation_id = inv_ref.operation_id.as_deref().unwrap_or(""),
                model_call_id = %request.attempt.model_call_id,
                attempt = request.attempt.attempt,
                error = tracing::field::Empty,
            );
            let mut stream_timer = StreamTimer::start();
            let mut model_stream = match start_model_stream(StartModelStreamArgs {
                provider,
                middlewares,
                hooks,
                invocation,
                request,
                gate_approved,
                cancel,
                model_span: &model_span,
            })
            .await
            {
                StartStreamOutcome::Stream(stream) => stream,
                StartStreamOutcome::Error(error) => {
                    let (ttft_ms, stream_ms) = stream_timer.finish();
                    state.turn_timing.record_stream(ttft_ms, stream_ms);
                    record_model_error(&model_span, &error);
                    yield ModelAttemptEvent::Envelope(Box::new(envelope(
                        inv_ref,
                        attempt_frame,
                        AgentEvent::Error { error },
                    )));
                    yield ModelAttemptEvent::End(AgentEndReason::Error);
                    return;
                }
                StartStreamOutcome::Cancelled => {
                    let (ttft_ms, stream_ms) = stream_timer.finish();
                    state.turn_timing.record_stream(ttft_ms, stream_ms);
                    yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                    return;
                }
            };

            let mut context_replaced_for_reprojection = false;
            let mut saw_assistant_content = false;
            let mut overflow_compacted = false;

            'stream: loop {
                let live_attempt_frame = ExecutionFrame::ModelAttempt {
                    model_call_id: model_call_id.clone(),
                    attempt: current_model_attempt,
                };
                match next_or_cancel(
                    &mut model_stream,
                    cancel,
                    stream_owner,
                    context_replaced_for_reprojection && !saw_assistant_content,
                )
                .instrument(model_span.clone())
                .await
                {
                    NextEvent::Cancelled => {
                        let (ttft_ms, stream_ms) = stream_timer.finish();
                        state.turn_timing.record_stream(ttft_ms, stream_ms);
                        yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                        return;
                    }
                    NextEvent::Panicked(error) => {
                        let (ttft_ms, stream_ms) = stream_timer.finish();
                        state.turn_timing.record_stream(ttft_ms, stream_ms);
                        record_model_error(&model_span, &error);
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            live_attempt_frame,
                            AgentEvent::Error { error },
                        )));
                        yield ModelAttemptEvent::End(AgentEndReason::Error);
                        return;
                    }
                    NextEvent::Ended => {
                        let (ttft_ms, stream_ms) = stream_timer.finish();
                        state.turn_timing.record_stream(ttft_ms, stream_ms);
                        if context_replaced_for_reprojection && !saw_assistant_content {
                            if cancel.is_cancelled() {
                                yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                                return;
                            }
                            if reprojection_attempt >= config.max_compaction_reprojections {
                                let error = LoomError::new(
                                    ErrorKind::Internal,
                                    "compaction reprojection limit exceeded",
                                );
                                record_model_error(&model_span, &error);
                                yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                    inv_ref,
                                    live_attempt_frame,
                                    AgentEvent::Error { error },
                                )));
                                yield ModelAttemptEvent::End(AgentEndReason::Error);
                                return;
                            }
                            reprojection_attempt += 1;
                            if overflow_compacted {
                                overflow_compaction_attempt += 1;
                            }
                            break 'stream;
                        }
                        let error =
                            LoomError::provider("model stream ended without terminal message");
                        record_model_error(&model_span, &error);
                        yield ModelAttemptEvent::Envelope(Box::new(envelope(
                            inv_ref,
                            live_attempt_frame,
                            AgentEvent::Error { error },
                        )));
                        yield ModelAttemptEvent::End(AgentEndReason::Error);
                        return;
                    }
                    NextEvent::Event(event) => match event {
                        ModelEvent::Message(mut msg) => {
                            stream_timer.mark_first_token();
                            let (ttft_ms, stream_ms) = stream_timer.finish();
                            state.turn_timing.record_stream(ttft_ms, stream_ms);
                            let live_attempt_ctx =
                                invocation.readonly(live_attempt_frame.clone());
                            if let Some(partial) = state.assistant.as_mut() {
                                *partial = PartialAssistant::from_message(&msg);
                            }
                            if let Err(e) = guard_hook(
                                hooks.after_provider_response(&live_attempt_ctx, &mut msg),
                            )
                            .instrument(turn_span.clone())
                            .await
                            {
                                if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                    yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                                    return;
                                }
                                yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                    inv_ref,
                                    live_attempt_frame,
                                    AgentEvent::Error { error: e },
                                )));
                                yield ModelAttemptEvent::End(AgentEndReason::Error);
                                return;
                            }
                            if let Some(partial) = state.assistant.as_mut() {
                                *partial = PartialAssistant::from_message(&msg);
                            }
                            if let Err(e) = guard_hook(hooks.emit(
                                &live_attempt_ctx,
                                &HookEvent::ModelCallEnd {
                                    message: msg.clone(),
                                },
                            ))
                            .instrument(turn_span.clone())
                            .await
                            {
                                if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                    yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                                    return;
                                }
                                yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                    inv_ref,
                                    live_attempt_frame,
                                    AgentEvent::Error { error: e },
                                )));
                                yield ModelAttemptEvent::End(AgentEndReason::Error);
                                return;
                            }
                            state.messages.push(msg.clone());
                            yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                inv_ref,
                                live_attempt_frame,
                                AgentEvent::MessageEnd {
                                    message: msg.clone(),
                                },
                            )));
                            state.assistant = None;
                            yield ModelAttemptEvent::Done(Box::new(msg));
                            return;
                        }
                        ModelEvent::Error(error) => {
                            let (ttft_ms, stream_ms) = stream_timer.finish();
                            state.turn_timing.record_stream(ttft_ms, stream_ms);
                            if error.kind == ErrorKind::Cancelled {
                                yield ModelAttemptEvent::End(AgentEndReason::Cancelled);
                                return;
                            }
                            record_model_error(&model_span, &error);
                            yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                inv_ref,
                                live_attempt_frame,
                                AgentEvent::Error { error },
                            )));
                            yield ModelAttemptEvent::End(AgentEndReason::Error);
                            return;
                        }
                        ModelEvent::RetryStart {
                            attempt,
                            delay_ms,
                            reason,
                        } => {
                            current_model_attempt = attempt.saturating_add(1);
                            yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                inv_ref,
                                ExecutionFrame::ModelAttempt {
                                    model_call_id: model_call_id.clone(),
                                    attempt: current_model_attempt,
                                },
                                AgentEvent::RetryStart {
                                    attempt,
                                    delay_ms,
                                    reason,
                                },
                            )));
                        }
                        ModelEvent::RetryEnd { attempt, outcome } => {
                            let retry_attempt = attempt.saturating_add(1);
                            yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                inv_ref,
                                ExecutionFrame::ModelAttempt {
                                    model_call_id: model_call_id.clone(),
                                    attempt: retry_attempt,
                                },
                                AgentEvent::RetryEnd { attempt, outcome },
                            )));
                        }
                        ModelEvent::CompactionStart { trigger } => {
                            let frame = compaction_frame(&trigger, reprojection_attempt);
                            yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                inv_ref,
                                frame,
                                AgentEvent::CompactionStart { trigger },
                            )));
                        }
                        ModelEvent::CompactionEnd {
                            trigger,
                            outcome,
                            error,
                        } => {
                            if matches!(trigger, CompactionTrigger::Overflow { .. })
                                && outcome == CompactionOutcome::Compacted
                            {
                                overflow_compacted = true;
                            }
                            let frame = compaction_frame(&trigger, reprojection_attempt);
                            yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                inv_ref,
                                frame,
                                AgentEvent::CompactionEnd {
                                    trigger,
                                    outcome,
                                    error,
                                },
                            )));
                        }
                        ModelEvent::ContextReplaced {
                            messages: replacement,
                        } => {
                            state.messages = replacement;
                            context_replaced_for_reprojection = true;
                        }
                        other => {
                            if let Some(delta) = other.to_delta() {
                                if !matches!(delta, MessageDelta::BlockEnd { .. }) {
                                    stream_timer.mark_first_token();
                                }
                                saw_assistant_content = true;
                                if let Some(partial) = state.assistant.as_mut() {
                                    partial.apply(&delta);
                                }
                                yield ModelAttemptEvent::Envelope(Box::new(envelope(
                                    inv_ref,
                                    live_attempt_frame,
                                    AgentEvent::MessageUpdate { delta },
                                )));
                            }
                        }
                    },
                }
            }
        }
    })
}
