//! Turn-end hook settlement and pre-settle continuation handling for
//! [`super::loop_runner`].

use tracing::Instrument;

use crate::event::AgentEvent;
use crate::execution::AgentEventEnvelope;
use crate::guard::guard_hook;
use crate::hooks::{DEFAULT_MAX_CONTINUATIONS, HookPoint, TurnControl, validate_boundary_entries};
use crate::message::{Message, Role};

use super::loop_helpers::{PhaseExit, StepEnv, envelope};
use super::loop_prep::hook_exit;

pub(super) struct TurnEndOutcome {
    pub(super) events: Vec<AgentEventEnvelope>,
    pub(super) force_continue: bool,
}

pub(super) struct BeforeSettleOutcome {
    pub(super) events: Vec<AgentEventEnvelope>,
    pub(super) force_continue: bool,
}

/// Run `hooks.on_turn_end`, validating any emitted boundary entries and
/// appending injected user items to `messages`.
pub(super) async fn run_turn_end_hooks(
    env: &StepEnv<'_>,
    turn: usize,
    continuation_active: bool,
    messages: &mut Vec<Message>,
) -> Result<TurnEndOutcome, PhaseExit> {
    let action = guard_hook(
        env.hooks
            .on_turn_end(env.step_ctx, turn, continuation_active),
    )
    .instrument(env.turn_span.clone())
    .await
    .map_err(|e| hook_exit(env.cancel, env.step_frame, e))?;

    let mut events = Vec::new();
    if !action.entries.is_empty() {
        match validate_boundary_entries(&action.entries) {
            Ok(()) => {
                events.push(envelope(
                    env.inv_ref,
                    env.step_frame.clone(),
                    AgentEvent::BoundaryEntries {
                        entries: action.entries,
                    },
                ));
            }
            Err(reason) => {
                env.hooks
                    .record_settle_rejection(HookPoint::TurnEnd, &reason);
            }
        }
    }
    for item in action.items {
        let message = Message::new(Role::User, item.content).with_provenance(item.provenance);
        messages.push(message.clone());
        events.push(envelope(
            env.inv_ref,
            env.step_frame.clone(),
            AgentEvent::MessageStart {
                message: message.clone(),
            },
        ));
        events.push(envelope(
            env.inv_ref,
            env.step_frame.clone(),
            AgentEvent::MessageEnd { message },
        ));
    }
    Ok(TurnEndOutcome {
        events,
        force_continue: action.control == TurnControl::ForceContinue,
    })
}

/// Run `hooks.before_settle` when no steers are pending and the continuation
/// cap has not already fired.
pub(super) async fn run_before_settle(
    env: &StepEnv<'_>,
    consecutive_continuations: &mut usize,
    messages: &mut Vec<Message>,
) -> Result<BeforeSettleOutcome, PhaseExit> {
    let continuation_active = *consecutive_continuations > 0;
    let action = guard_hook(env.hooks.before_settle(env.step_ctx, continuation_active))
        .instrument(env.turn_span.clone())
        .await
        .map_err(|e| hook_exit(env.cancel, env.step_frame, e))?;

    let Some(action) = action else {
        return Ok(BeforeSettleOutcome {
            events: Vec::new(),
            force_continue: false,
        });
    };
    if let Err(reason) = action.validate_before_settle() {
        env.hooks
            .record_settle_rejection(HookPoint::RunBeforeSettle, &reason);
        tracing::warn!(reason = %reason, "rejected invalid before_settle action");
        return Ok(BeforeSettleOutcome {
            events: Vec::new(),
            force_continue: false,
        });
    }

    let mut events = Vec::new();
    if !action.entries.is_empty() {
        events.push(envelope(
            env.inv_ref,
            env.step_frame.clone(),
            AgentEvent::BoundaryEntries {
                entries: action.entries,
            },
        ));
    }
    for item in action.items {
        let message = Message::new(Role::User, item.content).with_provenance(item.provenance);
        messages.push(message.clone());
        events.push(envelope(
            env.inv_ref,
            env.step_frame.clone(),
            AgentEvent::MessageStart {
                message: message.clone(),
            },
        ));
        events.push(envelope(
            env.inv_ref,
            env.step_frame.clone(),
            AgentEvent::MessageEnd { message },
        ));
    }
    let mut force_continue = false;
    if action.control == TurnControl::ForceContinue {
        if *consecutive_continuations < DEFAULT_MAX_CONTINUATIONS {
            *consecutive_continuations += 1;
            force_continue = true;
        } else {
            env.hooks.record_continuation_cap_refusal();
        }
    }
    Ok(BeforeSettleOutcome {
        events,
        force_continue,
    })
}
