//! Internal types and helpers shared across tool-batch orchestration.

use std::sync::Arc;

use serde_json::Value;

use crate::cancellation::CancellationToken;
use crate::error::LoomError;
use crate::event::AgentEvent;
use crate::execution::{
    AgentEventEnvelope, ExecutionEffects, ExecutionFrame, ExecutionRef, OperationCommitPort,
    OperationKind, OperationOutcomeRecord, OperationOutcomeStatus, SuspensionRequest,
};
use crate::message::{ContentBlock, ToolResult};
use crate::tool::Tool;
use crate::tool_exec::ApprovedCall;
use crate::tool_failure::batch_terminal_result;

pub(crate) const TRUNCATED_TOOL_CALL_MESSAGE: &str = "tool call not executed: response was truncated by the token limit; arguments may be incomplete";

#[derive(Debug, Clone)]
pub(crate) struct ToolCallSpec {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: Value,
    pub(crate) arguments_error: Option<String>,
}

pub(crate) enum PreparedState {
    Execute {
        tool: Arc<dyn Tool>,
        call: crate::hooks::ToolCallContext,
        sequential: bool,
        approved: ApprovedCall,
    },
    Suspend {
        tool: Arc<dyn Tool>,
        call: crate::hooks::ToolCallContext,
        approved: ApprovedCall,
        request: SuspensionRequest,
    },
    Result(ToolResult),
}

pub(crate) struct PreparedCall {
    pub(crate) index: usize,
    pub(crate) state: PreparedState,
}

pub(crate) enum BatchEnd {
    Completed,
    Cancelled,
    Failed(LoomError),
}

pub(crate) enum ToolBatchEvent {
    Event(Box<AgentEventEnvelope>),
    /// All calls finished; append these tool-result blocks to the transcript.
    Done {
        blocks: Vec<ContentBlock>,
        end_invocation: bool,
    },
    /// Critical-path durations captured for the completed or aborted batch.
    Timing {
        preflight_ms: u64,
        tool_exec_ms: u64,
    },
    /// One or more calls requested suspension. `blocks` holds completed
    /// siblings' results in source order.
    Suspended {
        blocks: Vec<ContentBlock>,
        #[allow(dead_code)]
        suspensions: Vec<SuspensionRequest>,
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

pub(crate) struct CallTokensGuard {
    tokens: Vec<Option<CancellationToken>>,
}

impl CallTokensGuard {
    pub(crate) fn new(count: usize) -> Self {
        Self {
            tokens: vec![None; count],
        }
    }

    pub(crate) fn set(&mut self, index: usize, token: CancellationToken) {
        self.tokens[index] = Some(token);
    }

    pub(crate) fn finish(&mut self, index: usize) {
        self.tokens[index] = None;
    }

    pub(crate) fn cancel_unfinished(&self, started: &[bool], ended: &[bool]) {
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

pub(crate) fn tool_event_envelope(
    exec: &ExecutionRef,
    attempt: u32,
    event: AgentEvent,
) -> AgentEventEnvelope {
    AgentEventEnvelope {
        execution: exec.clone(),
        frame: ExecutionFrame::Operation {
            kind: OperationKind::Tool,
            attempt,
        },
        event,
    }
}

pub(crate) fn tool_result_block(call: &ToolCallSpec, result: &ToolResult) -> ContentBlock {
    ContentBlock::from_tool_result(call.id.clone(), Some(call.name.clone()), result)
}

pub(crate) fn terminal_result(end: &BatchEnd, started: bool) -> ToolResult {
    match end {
        BatchEnd::Cancelled => batch_terminal_result(None, true, started),
        BatchEnd::Failed(error) => batch_terminal_result(Some(error), false, started),
        BatchEnd::Completed => batch_terminal_result(None, false, started),
    }
}

pub(crate) async fn commit_outcome_if_configured(
    port: Option<&Arc<dyn OperationCommitPort>>,
    op_exec: &ExecutionRef,
    call: &ToolCallSpec,
    attempt: u32,
    status: OperationOutcomeStatus,
    result: Option<&ToolResult>,
    effects: Option<&ExecutionEffects>,
) -> Result<(), LoomError> {
    let Some(port) = port else {
        return Ok(());
    };
    let suspension = effects.and_then(|e| e.suspension.clone());
    let artifacts = if suspension.is_some() {
        Vec::new()
    } else {
        effects.map(|e| e.artifacts.clone()).unwrap_or_default()
    };
    let record = OperationOutcomeRecord {
        execution: op_exec.clone(),
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        attempt,
        status,
        result: result.cloned(),
        error_kind: result.and_then(ToolResult::error_kind_of),
        artifacts,
        suspension,
    };
    port.commit_outcome(record).await
}

pub(crate) enum ParallelStep {
    Outcome(Option<(usize, crate::tool_exec::ToolOutcome)>),
    Update(Option<(usize, Value)>),
}
