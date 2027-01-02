//! Helper types and small pure functions for [`super::loop_runner`].

use std::sync::Arc;

use crate::assistant::PartialAssistant;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorPhase, LoomError};
use crate::event::{AgentEvent, CompactionTrigger};
use crate::execution::{
    AgentEventEnvelope, EffectCommitPort, ExecutionFrame, ExecutionRef, MergedBatchEffects,
    OperationKind, ReadonlyContext, SuspensionRequest,
};
use crate::guard::guard_sync;
use crate::hooks::HookRegistry;
use crate::message::Message;
use crate::run::SteerHandle;
use crate::timing::TurnTiming;
use crate::tool::{Tool, ToolDefinition, ToolSpec};
use crate::toolkit::Toolkit;

/// Ensures any unacknowledged in-flight steers are re-queued to the front of
/// `SteerHandle` in FIFO order even when the run stream future is dropped
/// mid-turn or between multi-steer `MessageStart`/`MessageEnd` yields.
pub(super) struct InFlightSteerGuard(pub(super) SteerHandle);

impl Drop for InFlightSteerGuard {
    fn drop(&mut self) {
        self.0.close_and_requeue_in_flight();
    }
}

/// Mutable conversation and turn-lifecycle state shared across the loop phases
/// so early exits during model streaming still finalize any open assistant
/// message and turn in the epilogue.
pub(super) struct RunState {
    pub(super) messages: Vec<Message>,
    pub(super) initial_message: Option<Message>,
    pub(super) pending_user_events: Vec<(u64, Message)>,
    pub(super) assistant: Option<PartialAssistant>,
    pub(super) turn_open: bool,
    pub(super) open_turn: usize,
    pub(super) turn_end_hook_attempted: bool,
    pub(super) turn_timing: TurnTiming,
    pub(super) turn_timing_pending: bool,
}

impl RunState {
    pub(super) fn new(messages: Vec<Message>, initial_message: Option<Message>) -> Self {
        Self {
            messages,
            initial_message,
            pending_user_events: Vec::new(),
            assistant: None,
            turn_open: false,
            open_turn: 0,
            turn_end_hook_attempted: false,
            turn_timing: TurnTiming::default(),
            turn_timing_pending: false,
        }
    }
}

/// Per-turn immutable context shared across prep and settlement helpers.
pub(super) struct StepEnv<'a> {
    pub(super) hooks: &'a HookRegistry,
    pub(super) inv_ref: &'a ExecutionRef,
    pub(super) step_frame: &'a ExecutionFrame,
    pub(super) step_ctx: &'a ReadonlyContext,
    pub(super) cancel: &'a CancellationToken,
    pub(super) turn_span: &'a tracing::Span,
}

/// Early termination returned by non-streaming loop phase helpers.
pub(super) enum PhaseExit {
    Cancelled,
    Error {
        frame: ExecutionFrame,
        error: LoomError,
    },
}

pub(super) fn envelope(
    execution: &ExecutionRef,
    frame: ExecutionFrame,
    event: AgentEvent,
) -> AgentEventEnvelope {
    AgentEventEnvelope {
        execution: execution.clone(),
        frame,
        event,
    }
}

pub(super) fn compaction_frame(
    trigger: &CompactionTrigger,
    reprojection_attempt: usize,
) -> ExecutionFrame {
    let attempt = match trigger {
        CompactionTrigger::Overflow { attempt } => {
            u32::try_from(*attempt).unwrap_or(u32::MAX).max(1)
        }
        _ => u32::try_from(reprojection_attempt + 1).unwrap_or(u32::MAX),
    };
    ExecutionFrame::Operation {
        kind: OperationKind::Compaction,
        attempt,
    }
}

pub(super) fn resolve_tool_definitions(
    turn_toolkit: Option<&Toolkit>,
    tools: &[Arc<dyn Tool>],
) -> Result<(Vec<ToolDefinition>, Vec<ToolSpec>), LoomError> {
    match turn_toolkit {
        Some(toolkit) => guard_sync(ErrorPhase::Tool, "tool definitions", || {
            let defs = toolkit.active_definitions();
            let specs = toolkit
                .all_tools()
                .iter()
                .map(|t| t.spec())
                .collect::<Vec<ToolSpec>>();
            (defs, specs)
        }),
        None => guard_sync(ErrorPhase::Tool, "tool definitions", || {
            let specs = tools.iter().map(|t| t.spec()).collect::<Vec<ToolSpec>>();
            let defs = specs.iter().map(ToolDefinition::from).collect::<Vec<_>>();
            (defs, specs)
        }),
    }
}

pub(super) async fn commit_model_suspension(
    effect_commit: Option<&Arc<dyn EffectCommitPort>>,
    inv_ref: &ExecutionRef,
    suspension: SuspensionRequest,
) -> Result<(), LoomError> {
    let Some(port) = effect_commit else {
        return Ok(());
    };
    let merged = MergedBatchEffects {
        suspensions: vec![suspension],
        ..Default::default()
    };
    port.commit_effects(inv_ref.clone(), merged).await
}
