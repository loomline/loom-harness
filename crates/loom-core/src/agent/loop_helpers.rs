//! Helper types and small pure functions for [`super::loop_runner`].

use std::sync::Arc;

use crate::error::ErrorPhase;
use crate::event::{AgentEvent, CompactionTrigger};
use crate::execution::{
    AgentEventEnvelope, EffectCommitPort, ExecutionFrame, ExecutionRef, MergedBatchEffects,
    OperationKind, SuspensionRequest,
};
use crate::guard::guard_sync;
use crate::run::SteerHandle;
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
) -> Result<(Vec<ToolDefinition>, Vec<ToolSpec>), crate::error::LoomError> {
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
) -> Result<(), crate::error::LoomError> {
    let Some(port) = effect_commit else {
        return Ok(());
    };
    let merged = MergedBatchEffects {
        suspensions: vec![suspension],
        ..Default::default()
    };
    port.commit_effects(inv_ref.clone(), merged).await
}
