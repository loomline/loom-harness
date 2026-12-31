//! Startup hook execution and per-turn context/steering/toolkit preparation
//! for [`super::loop_runner`].

use std::sync::Arc;

use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::AgentEndReason;
use crate::execution::{ExecutionFrame, ReadonlyContext};
use crate::guard::{guard_hook, guard_sync, guarded};
use crate::hooks::{HookEvent, HookRegistry};
use crate::message::AgentInput;
use crate::middleware::MiddlewareRegistry;
use crate::prompt::SystemPrompt;
use crate::provider::ModelProvider;
use crate::run::SteerHandle;
use crate::toolkit::Toolkit;

use super::AgentConfig;
use super::loop_helpers::{PhaseExit, RunState, StepEnv};
use super::model_switch::ModelSwitchSlot;

/// Result of running invocation-level startup hooks before entering the turn
/// loop.
pub(super) enum StartupOutcome {
    Ready,
    Claimed,
    Failed {
        reason: AgentEndReason,
        error: Option<LoomError>,
    },
}

/// Run `AgentStart`, `transform_input`, and `claim_input` for the initial
/// invocation input.
pub(super) async fn run_startup_hooks(
    hooks: &HookRegistry,
    inv_ctx: &ReadonlyContext,
    cancel: &CancellationToken,
    input: &mut AgentInput,
) -> StartupOutcome {
    if let Err(e) = guard_hook(hooks.emit(inv_ctx, &HookEvent::AgentStart)).await {
        return startup_error(cancel, e);
    }
    if let Err(e) = guard_hook(hooks.transform_input(inv_ctx, input)).await {
        return startup_error(cancel, e);
    }
    // `input.claim`: allow hooks to consume the input without calling the model.
    if !input.is_empty() {
        match guard_hook(hooks.claim_input(inv_ctx, input)).await {
            Ok(Some(_claimed)) => return StartupOutcome::Claimed,
            Ok(None) => {}
            Err(e) => return startup_error(cancel, e),
        }
    }
    StartupOutcome::Ready
}

fn startup_error(cancel: &CancellationToken, error: LoomError) -> StartupOutcome {
    if cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
        StartupOutcome::Failed {
            reason: AgentEndReason::Cancelled,
            error: None,
        }
    } else {
        StartupOutcome::Failed {
            reason: AgentEndReason::Error,
            error: Some(error),
        }
    }
}

/// Drain queued steers for turns after the first, running `transform_input` and
/// `claim_input` on each entry and acknowledging discarded steers immediately.
pub(super) async fn drain_turn_steers(
    env: &StepEnv<'_>,
    steering: &SteerHandle,
    state: &mut RunState,
) -> Result<(), PhaseExit> {
    let drained = steering.drain_to_in_flight();
    for (steer_id, mut input) in drained {
        if let Err(e) = guard_hook(env.hooks.transform_input(env.step_ctx, &mut input))
            .instrument(env.turn_span.clone())
            .await
        {
            return Err(hook_exit(env.cancel, env.step_frame, e));
        }
        if input.is_empty() {
            steering.ack_discarded(steer_id);
            continue;
        }
        match guard_hook(env.hooks.claim_input(env.step_ctx, &input))
            .instrument(env.turn_span.clone())
            .await
        {
            Ok(Some(_)) => {
                steering.ack_discarded(steer_id);
                continue;
            }
            Ok(None) => {}
            Err(e) => return Err(hook_exit(env.cancel, env.step_frame, e)),
        }
        let message = input.to_user_message();
        state.messages.push(message.clone());
        state.pending_user_events.push((steer_id, message));
    }
    Ok(())
}

/// Apply any queued turn-boundary model switch, invoking `on_applied` under
/// panic isolation.
pub(super) fn apply_pending_model_switch(
    model_switch: Option<&ModelSwitchSlot>,
    provider: &mut Arc<dyn ModelProvider>,
    config: &mut AgentConfig,
) -> Result<(), LoomError> {
    let Some(slot) = model_switch else {
        return Ok(());
    };
    let Some(switch) = slot.take() else {
        return Ok(());
    };
    let next_model = switch.model.clone();
    *provider = switch.provider;
    config.model = switch.model;
    config.params = switch.params;
    if let Some(on_applied) = switch.on_applied {
        guard_sync(ErrorPhase::Hook, "model switch callback", move || {
            on_applied(&next_model);
        })?;
    }
    Ok(())
}

/// Build the turn's effective system prompt by running `on_system_prompt` hooks
/// followed by system-prompt middleware (fail-closed).
pub(super) async fn prepare_system_prompt(
    env: &StepEnv<'_>,
    base_prompt: &SystemPrompt,
    middlewares: &MiddlewareRegistry,
) -> Result<SystemPrompt, PhaseExit> {
    let mut prompt = base_prompt.clone();
    if let Err(e) = guard_hook(
        env.hooks
            .on_system_prompt(env.step_ctx, &mut prompt.sections),
    )
    .instrument(env.turn_span.clone())
    .await
    {
        return Err(hook_exit(env.cancel, env.step_frame, e));
    }
    match guarded(
        ErrorPhase::Middleware,
        "middleware",
        middlewares.run_system_prompt(prompt, |prompt| Box::pin(async move { prompt })),
    )
    .instrument(env.turn_span.clone())
    .await
    {
        Ok(Ok(prompt)) => Ok(prompt),
        Ok(Err(error)) | Err(error) => Err(PhaseExit::Error {
            frame: env.step_frame.clone(),
            error,
        }),
    }
}

/// Run the `tool_loadout` hook and apply its result to obtain the per-turn
/// toolkit snapshot, if a toolkit is configured.
pub(super) async fn prepare_turn_toolkit(
    env: &StepEnv<'_>,
    toolkit: Option<&Toolkit>,
) -> Result<Option<Toolkit>, PhaseExit> {
    let Some(toolkit) = toolkit else {
        return Ok(None);
    };
    let mut loadout =
        guard_sync(ErrorPhase::Tool, "tool loadout", || toolkit.loadout()).map_err(|error| {
            PhaseExit::Error {
                frame: env.step_frame.clone(),
                error,
            }
        })?;
    if let Err(e) = guard_hook(env.hooks.tool_loadout(env.step_ctx, &mut loadout))
        .instrument(env.turn_span.clone())
        .await
    {
        return Err(hook_exit(env.cancel, env.step_frame, e));
    }
    guard_sync(ErrorPhase::Tool, "tool loadout", || {
        toolkit.apply_loadout(loadout)
    })
    .map(Some)
    .map_err(|error| PhaseExit::Error {
        frame: env.step_frame.clone(),
        error,
    })
}

pub(super) fn hook_exit(
    cancel: &CancellationToken,
    frame: &ExecutionFrame,
    error: LoomError,
) -> PhaseExit {
    if cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
        PhaseExit::Cancelled
    } else {
        PhaseExit::Error {
            frame: frame.clone(),
            error,
        }
    }
}
