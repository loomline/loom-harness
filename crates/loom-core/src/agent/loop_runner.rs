use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use futures::stream::BoxStream;
use tracing::Instrument;

use crate::assistant::PartialAssistant;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::{AgentEndReason, AgentEvent, CompactionOutcome, CompactionTrigger, ModelEvent};
use crate::execution::{InvocationContext, ToolResumeContext};
use crate::guard::{guard_hook, guard_sync, guarded};
use crate::hooks::{
    DEFAULT_MAX_CONTINUATIONS, HookEvent, HookPoint, TurnControl, validate_boundary_entries,
};
use crate::message::{AgentInput, ContentBlock, Message, Role, StopReason};
use crate::observability::{SPAN_AGENT_INVOCATION, SPAN_AGENT_STEP, SPAN_MODEL_CALL};
use crate::projector::{
    AssembleRequestArgs, AssembledModelRequest, NextEvent, StartStreamOutcome,
    assemble_model_request, next_or_cancel, record_model_error, start_model_stream,
};
use crate::run::{RunControl, SteerHandle};
use crate::tool::{Tool, ToolDefinition, ToolSpec};
use crate::tool_batch::{ToolBatchEvent, ToolCallSpec, run_tool_batch};
use crate::tool_exec::ToolExec;
use crate::toolkit::TurnToolkitGuard;

use super::Agent;

/// Ensures any unacknowledged in-flight steers are re-queued to the front of
/// `SteerHandle` in FIFO order even when the run stream future is dropped
/// mid-turn or between multi-steer `MessageStart`/`MessageEnd` yields.
struct InFlightSteerGuard(SteerHandle);

impl Drop for InFlightSteerGuard {
    fn drop(&mut self) {
        self.0.close_and_requeue_in_flight();
    }
}

pub(super) fn run_agent_loop(
    agent: Agent,
    context: Vec<Message>,
    mut input: AgentInput,
    resume_contexts: HashMap<String, ToolResumeContext>,
    cancel: CancellationToken,
    control: Arc<RunControl>,
    steering: SteerHandle,
) -> BoxStream<'static, AgentEvent> {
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

        yield AgentEvent::AgentStart;
        if let Err(e) = guard_hook(hooks.emit_with_cancel(&HookEvent::AgentStart, &cancel)).await {
            let reason = if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                AgentEndReason::Cancelled
            } else {
                yield AgentEvent::Error { error: e };
                AgentEndReason::Error
            };
            steering.close();
            let _ = guard_hook(hooks.emit(&HookEvent::AgentEnd {
                reason: reason.clone(),
            }))
            .await;
            yield AgentEvent::AgentEnd { reason: reason.clone() };
            let _ = guard_hook(hooks.emit(&HookEvent::RunSettled { reason })).await;
            return;
        }

        if let Err(e) = guard_hook(hooks.transform_input_with_cancel(&mut input, &cancel)).await {
            let reason = if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                AgentEndReason::Cancelled
            } else {
                yield AgentEvent::Error { error: e };
                AgentEndReason::Error
            };
            steering.close();
            let _ = guard_hook(hooks.emit(&HookEvent::AgentEnd {
                reason: reason.clone(),
            }))
            .await;
            yield AgentEvent::AgentEnd { reason: reason.clone() };
            let _ = guard_hook(hooks.emit(&HookEvent::RunSettled { reason })).await;
            return;
        }

        // `input.claim`: allow hooks to consume the input without calling the model.
        if !input.is_empty() {
            match guard_hook(hooks.claim_input_with_cancel(&input, &cancel)).await {
                Ok(Some(_claimed)) => {
                    steering.close();
                    let _ = guard_hook(hooks.emit(&HookEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    }))
                    .await;
                    yield AgentEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    };
                    let _ = guard_hook(hooks.emit(&HookEvent::RunSettled {
                        reason: AgentEndReason::Completed,
                    }))
                    .await;
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    let reason = if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                        AgentEndReason::Cancelled
                    } else {
                        yield AgentEvent::Error { error: e };
                        AgentEndReason::Error
                    };
                    steering.close();
                    let _ = guard_hook(hooks.emit(&HookEvent::AgentEnd {
                        reason: reason.clone(),
                    }))
                    .await;
                    yield AgentEvent::AgentEnd { reason: reason.clone() };
                    let _ = guard_hook(hooks.emit(&HookEvent::RunSettled { reason })).await;
                    return;
                }
            }
        }

        let mut messages = context;
        let mut initial_message = if !input.is_empty() {
            let message = input.to_user_message();
            messages.push(message.clone());
            Some(message)
        } else {
            None
        };
        let mut pending_user_events: Vec<(u64, Message)> = Vec::new();

        let mut turn: usize = 0;
        let mut consecutive_continuations: usize = 0;
        let mut assistant: Option<PartialAssistant> = None;
        let mut turn_open = false;
        let mut open_turn = 0usize;
        let mut turn_end_hook_attempted = false;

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
            let turn_span = tracing::info_span!(
                parent: &invocation_span,
                SPAN_AGENT_STEP,
                turn,
                session_id = %inv_ref.session_id,
                agent_id = %inv_ref.agent_id,
                invocation_id = %inv_ref.invocation_id,
                operation_id = inv_ref.operation_id.as_deref().unwrap_or(""),
            );
            if turn > 1 {
                let drained = steering.drain_to_in_flight();
                for (steer_id, mut input) in drained {
                    if let Err(e) = guard_hook(hooks.transform_input_with_cancel(&mut input, &cancel))
                        .instrument(turn_span.clone())
                        .await
                    {
                        if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                    if input.is_empty() {
                        steering.ack_discarded(steer_id);
                        continue;
                    }
                    match guard_hook(hooks.claim_input_with_cancel(&input, &cancel))
                        .instrument(turn_span.clone())
                        .await
                    {
                        Ok(Some(_)) => {
                            steering.ack_discarded(steer_id);
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                break 'run AgentEndReason::Cancelled;
                            }
                            yield AgentEvent::Error { error: e };
                            break 'run AgentEndReason::Error;
                        }
                    }
                    let message = input.to_user_message();
                    messages.push(message.clone());
                    pending_user_events.push((steer_id, message));
                }
            }

            if let Some(slot) = &model_switch
                && let Some(switch) = slot.take()
            {
                let next_model = switch.model.clone();
                provider = switch.provider;
                config.model = switch.model;
                config.params = switch.params;
                if let Some(on_applied) = switch.on_applied
                    && let Err(error) =
                        guard_sync(ErrorPhase::Hook, "model switch callback", move || {
                            on_applied(&next_model);
                        })
                {
                    yield AgentEvent::Error { error };
                    break 'run AgentEndReason::Error;
                }
            }

            let mut prompt = config.system_prompt.clone();
            if let Err(e) = guard_hook(hooks.on_system_prompt_with_cancel(&mut prompt.sections, &cancel))
                .instrument(turn_span.clone())
                .await
            {
                if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                    break 'run AgentEndReason::Cancelled;
                }
                yield AgentEvent::Error { error: e };
                break 'run AgentEndReason::Error;
            }
            let prompt = match guarded(
                ErrorPhase::Middleware,
                "middleware",
                middlewares.run_system_prompt(prompt, |prompt| Box::pin(async move { prompt })),
            )
            .instrument(turn_span.clone())
            .await
            {
                Ok(Ok(prompt)) => prompt,
                Ok(Err(error)) | Err(error) => {
                    yield AgentEvent::Error { error };
                    break 'run AgentEndReason::Error;
                }
            };
            let turn_toolkit = match &toolkit {
                Some(toolkit) => {
                    let mut loadout = match guard_sync(ErrorPhase::Tool, "tool loadout", || {
                        toolkit.loadout()
                    }) {
                        Ok(loadout) => loadout,
                        Err(error) => {
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                    };
                    if let Err(e) = guard_hook(hooks.tool_loadout_with_cancel(&mut loadout, &cancel))
                        .instrument(turn_span.clone())
                        .await
                    {
                        if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                    match guard_sync(ErrorPhase::Tool, "tool loadout", || {
                        toolkit.apply_loadout(loadout)
                    }) {
                        Ok(toolkit) => Some(toolkit),
                        Err(error) => {
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                    }
                }
                None => None,
            };
            let _turn_toolkit_guard = TurnToolkitGuard::install(
                Arc::clone(&active_turn_toolkit),
                turn_toolkit.clone(),
            );
            let (tool_definitions, tool_specs) = match &turn_toolkit {
                Some(toolkit) => {
                    match guard_sync(ErrorPhase::Tool, "tool definitions", || {
                        let defs = toolkit.active_definitions();
                        let specs = toolkit
                            .all_tools()
                            .iter()
                            .map(|t| t.spec())
                            .collect::<Vec<ToolSpec>>();
                        (defs, specs)
                    }) {
                        Ok(pair) => pair,
                        Err(error) => {
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                    }
                }
                None => {
                    match guard_sync(ErrorPhase::Tool, "tool definitions", || {
                        let specs = tools.iter().map(|t| t.spec()).collect::<Vec<ToolSpec>>();
                        let defs = specs.iter().map(ToolDefinition::from).collect::<Vec<_>>();
                        (defs, specs)
                    }) {
                        Ok(pair) => pair,
                        Err(error) => {
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                    }
                }
            };
            let rendered_system = prompt.render();
            let mut reprojection_attempt: usize = 0;
            let mut overflow_compaction_attempt: usize = 0;
            let model_call_id = format!("{}-model-{turn}", invocation.identity().invocation_id);

            let assistant = 'attempt: loop {
                let model_attempt = invocation.model_attempt(
                    model_call_id.clone(),
                    u32::try_from(reprojection_attempt + 1).unwrap_or(u32::MAX),
                    cancel.clone(),
                );
                let AssembledModelRequest {
                    request,
                    gate_approved,
                } = match assemble_model_request(AssembleRequestArgs {
                    model: &config.model,
                    messages: &messages,
                    prompt: &prompt,
                    rendered_system: &rendered_system,
                    tool_definitions: &tool_definitions,
                    tool_specs: &tool_specs,
                    params: &config.params,
                    attempt: &model_attempt,
                    projector: projector.as_ref(),
                    hooks: &hooks,
                    reprojection_attempt,
                    overflow_compaction_attempt,
                    emit_system_prompt_assembled: reprojection_attempt == 0,
                    permission_mode: &config.permission_mode,
                    permission_broker: config.permission_broker.as_ref(),
                    turn_span: &turn_span,
                })
                .await
                {
                    Ok(assembled) => assembled,
                    Err(error) => {
                        if cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                };

                if reprojection_attempt == 0 {
                    yield AgentEvent::TurnStart { turn };
                    turn_open = true;
                    open_turn = turn;
                    turn_end_hook_attempted = false;
                    if let Err(e) =
                        guard_hook(hooks.emit_with_cancel(&HookEvent::TurnStart { turn }, &cancel))
                            .instrument(turn_span.clone())
                            .await
                    {
                        if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                    if turn == 1 {
                        if let Some(message) = initial_message.take() {
                            yield AgentEvent::MessageStart {
                                message: message.clone(),
                            };
                            yield AgentEvent::MessageEnd { message };
                        }
                    } else {
                        for (steer_id, message) in std::mem::take(&mut pending_user_events) {
                            if cancel.is_cancelled() {
                                break 'run AgentEndReason::Cancelled;
                            }
                            yield AgentEvent::MessageStart {
                                message: message.clone(),
                            };
                            // Acknowledge synchronously before yielding MessageEnd
                            // so dropping the stream right after MessageStart
                            // still recovers this steer, while dropping right
                            // after MessageEnd recovers only later steers.
                            steering.ack_delivered(steer_id);
                            yield AgentEvent::MessageEnd { message };
                        }
                    }
                    assistant = Some(PartialAssistant::default());
                    yield AgentEvent::MessageStart {
                        message: Message::assistant(Vec::new()),
                    };
                    if let Err(e) = guard_hook(hooks.emit_with_cancel(
                        &HookEvent::ModelCallStart {
                            model: request.model.clone(),
                        },
                        &cancel,
                    ))
                    .instrument(turn_span.clone())
                    .await
                    {
                        if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                }

                let model_span = tracing::info_span!(
                    parent: &turn_span,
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
                let mut model_stream = match start_model_stream(
                    &provider,
                    &middlewares,
                    &hooks,
                    request,
                    gate_approved,
                    &cancel,
                    &model_span,
                )
                .await
                {
                    StartStreamOutcome::Stream(stream) => stream,
                    StartStreamOutcome::Error(error) => {
                        record_model_error(&model_span, &error);
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                    StartStreamOutcome::Cancelled => break 'run AgentEndReason::Cancelled,
                };

                let mut context_replaced_for_reprojection = false;
                let mut saw_assistant_content = false;
                let mut overflow_compacted = false;

                'stream: loop {
                    match next_or_cancel(
                        &mut model_stream,
                        &cancel,
                        stream_owner,
                        context_replaced_for_reprojection && !saw_assistant_content,
                    )
                    .instrument(model_span.clone())
                    .await
                    {
                        NextEvent::Cancelled => break 'run AgentEndReason::Cancelled,
                        NextEvent::Panicked(error) => {
                            record_model_error(&model_span, &error);
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Ended => {
                            if context_replaced_for_reprojection && !saw_assistant_content {
                                if cancel.is_cancelled() {
                                    break 'run AgentEndReason::Cancelled;
                                }
                                if reprojection_attempt >= config.max_compaction_reprojections {
                                    let error = LoomError::new(
                                        ErrorKind::Internal,
                                        "compaction reprojection limit exceeded",
                                    );
                                    record_model_error(&model_span, &error);
                                    yield AgentEvent::Error { error };
                                    break 'run AgentEndReason::Error;
                                }
                                reprojection_attempt += 1;
                                if overflow_compacted {
                                    overflow_compaction_attempt += 1;
                                }
                                break 'stream;
                            }
                            let error = LoomError::provider(
                                "model stream ended without terminal message",
                            );
                            record_model_error(&model_span, &error);
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Event(event) => match event {
                            ModelEvent::Message(mut msg) => {
                                if let Some(partial) = assistant.as_mut() {
                                    *partial = PartialAssistant::from_message(&msg);
                                }
                                if let Err(e) =
                                    guard_hook(hooks.after_provider_response_with_cancel(&mut msg, &cancel))
                                        .instrument(turn_span.clone())
                                        .await
                                {
                                    if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                        break 'run AgentEndReason::Cancelled;
                                    }
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                if let Some(partial) = assistant.as_mut() {
                                    *partial = PartialAssistant::from_message(&msg);
                                }
                                if let Err(e) = guard_hook(hooks.emit_with_cancel(
                                    &HookEvent::ModelCallEnd {
                                        message: msg.clone(),
                                    },
                                    &cancel,
                                ))
                                .instrument(turn_span.clone())
                                .await
                                {
                                    if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                                        break 'run AgentEndReason::Cancelled;
                                    }
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                messages.push(msg.clone());
                                yield AgentEvent::MessageEnd {
                                    message: msg.clone(),
                                };
                                assistant = None;
                                break 'attempt msg;
                            }
                            ModelEvent::Error(error) => {
                                if error.kind == ErrorKind::Cancelled {
                                    break 'run AgentEndReason::Cancelled;
                                }
                                record_model_error(&model_span, &error);
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                            ModelEvent::RetryStart {
                                attempt,
                                delay_ms,
                                reason,
                            } => {
                                yield AgentEvent::RetryStart {
                                    attempt,
                                    delay_ms,
                                    reason,
                                };
                            }
                            ModelEvent::RetryEnd { attempt, outcome } => {
                                yield AgentEvent::RetryEnd { attempt, outcome };
                            }
                            ModelEvent::CompactionStart { trigger } => {
                                yield AgentEvent::CompactionStart { trigger };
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
                                yield AgentEvent::CompactionEnd {
                                    trigger,
                                    outcome,
                                    error,
                                };
                            }
                            ModelEvent::ContextReplaced {
                                messages: replacement,
                            } => {
                                messages = replacement;
                                context_replaced_for_reprojection = true;
                            }
                            other => {
                                if let Some(delta) = other.to_delta() {
                                    saw_assistant_content = true;
                                    if let Some(partial) = assistant.as_mut() {
                                        partial.apply(&delta);
                                    }
                                    yield AgentEvent::MessageUpdate { delta };
                                }
                            }
                        },
                    }
                }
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
                                    let mut active_tools =
                                        Vec::with_capacity(pairs.len());
                                    let mut origins = HashMap::with_capacity(pairs.len());
                                    for (tool, origin) in pairs {
                                        origins.insert(tool.name().to_string(), origin);
                                        active_tools.push(tool);
                                    }
                                    (active_tools, origins)
                                }
                                Err(error) => {
                                    yield AgentEvent::Error { error };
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
                        Some(ToolBatchEvent::Event(event)) => yield event,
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
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                    }
                };
                let (blocks, end_reason) = match batch_result {
                    Ok((blocks, reason)) => (blocks, reason),
                    Err((error, blocks)) => {
                        if !blocks.is_empty() {
                            let message = Message::tool_results(blocks);
                            messages.push(message.clone());
                            yield AgentEvent::MessageStart {
                                message: message.clone(),
                            };
                            yield AgentEvent::MessageEnd { message };
                        }
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                };
                if !blocks.is_empty() {
                    let message = Message::tool_results(blocks);
                    messages.push(message.clone());
                    yield AgentEvent::MessageStart {
                        message: message.clone(),
                    };
                    yield AgentEvent::MessageEnd { message };
                }
                if let Some(reason) = end_reason {
                    break 'run reason;
                }
            }

            if has_tool_calls {
                consecutive_continuations = 0;
            }
            let continuation_active = consecutive_continuations > 0;
            turn_end_hook_attempted = true;
            let mut force_continue_requested = false;
            match guard_hook(hooks.on_turn_end_with_cancel(turn, continuation_active, &cancel))
                .instrument(turn_span.clone())
                .await
            {
                Ok(action) => {
                    if !action.entries.is_empty() {
                        match validate_boundary_entries(&action.entries) {
                            Ok(()) => {
                                yield AgentEvent::BoundaryEntries {
                                    entries: action.entries,
                                };
                            }
                            Err(reason) => {
                                hooks.record_settle_rejection(HookPoint::TurnEnd, &reason);
                            }
                        }
                    }
                    for item in action.items {
                        let message = Message::new(Role::User, item.content)
                            .with_provenance(item.provenance);
                        messages.push(message.clone());
                        yield AgentEvent::MessageStart {
                            message: message.clone(),
                        };
                        yield AgentEvent::MessageEnd { message };
                    }
                    if action.control == TurnControl::ForceContinue {
                        force_continue_requested = true;
                    }
                }
                Err(e) => {
                    if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                        break 'run AgentEndReason::Cancelled;
                    }
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
            }
            if let Err(e) =
                guard_hook(hooks.emit_with_cancel(&HookEvent::TurnEnd { turn }, &cancel))
                    .instrument(turn_span.clone())
                    .await
            {
                if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                    break 'run AgentEndReason::Cancelled;
                }
                yield AgentEvent::Error { error: e };
                break 'run AgentEndReason::Error;
            }
            turn_open = false;
            yield AgentEvent::TurnEnd { turn };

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
                let continuation_active = consecutive_continuations > 0;
                match guard_hook(hooks.before_settle_with_cancel(continuation_active, &cancel))
                    .instrument(turn_span.clone())
                    .await
                {
                    Ok(Some(action)) => {
                        if let Err(reason) = action.validate_before_settle() {
                            hooks.record_settle_rejection(HookPoint::RunBeforeSettle, &reason);
                            tracing::warn!(reason = %reason, "rejected invalid before_settle action");
                        } else {
                            if !action.entries.is_empty() {
                                yield AgentEvent::BoundaryEntries {
                                    entries: action.entries,
                                };
                            }
                            for item in action.items {
                                let message = Message::new(Role::User, item.content)
                                    .with_provenance(item.provenance);
                                messages.push(message.clone());
                                yield AgentEvent::MessageStart {
                                    message: message.clone(),
                                };
                                yield AgentEvent::MessageEnd { message };
                            }
                            if action.control == TurnControl::ForceContinue {
                                if consecutive_continuations < DEFAULT_MAX_CONTINUATIONS {
                                    consecutive_continuations += 1;
                                    continue 'run;
                                }
                                hooks.record_continuation_cap_refusal();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if cancel.is_cancelled() || e.kind == ErrorKind::Cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                }
            }
            if steering.close_if_empty() {
                break 'run AgentEndReason::Completed;
            }
            continue 'run;
        };

        steering.close_and_requeue_in_flight();
        if let Some(partial) = assistant.take() {
            let stop_reason = match &end_reason {
                AgentEndReason::Cancelled => StopReason::Cancelled,
                _ => StopReason::Error,
            };
            let message = partial.finish(stop_reason);
            messages.push(message.clone());
            yield AgentEvent::MessageEnd { message };
        }
        if turn_open {
            if !turn_end_hook_attempted
                && let Err(e) =
                    guard_hook(hooks.emit(&HookEvent::TurnEnd { turn: open_turn })).await
            {
                yield AgentEvent::Error { error: e };
            }
            yield AgentEvent::TurnEnd { turn: open_turn };
        }

        let settled_reason = match guard_hook(hooks.emit(&HookEvent::AgentEnd {
            reason: end_reason.clone(),
        }))
        .await
        {
            Ok(()) => {
                yield AgentEvent::AgentEnd {
                    reason: end_reason.clone(),
                };
                end_reason
            }
            Err(e) => {
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd {
                    reason: AgentEndReason::Error,
                };
                AgentEndReason::Error
            }
        };
        let _ = guard_hook(hooks.emit(&HookEvent::RunSettled {
            reason: settled_reason,
        }))
        .await;
    })
}
