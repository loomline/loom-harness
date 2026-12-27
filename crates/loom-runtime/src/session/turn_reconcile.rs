//! Synthetic tool-result reconciliation helpers for turn finalization and
//! abandoned suspensions.

use std::collections::{BTreeMap, HashSet};

use loom_core::{
    AgentEndReason, ContentBlock, ErrorKind, FailureOrigin, LoomError, Message, SideEffectState,
    ToolResult,
};
use loom_session::{DurabilityLevel, EntryKind};

use super::RuntimeSession;

const ABANDONED_SUSPENSION_REASON: &str = "tool call abandoned: superseded by a new user turn";

pub(super) fn synthetic_end_result(end_reason: Option<&AgentEndReason>) -> ToolResult {
    match end_reason {
        Some(AgentEndReason::Cancelled) => {
            ToolResult::synthetic_error_kind(ErrorKind::Cancelled, "tool call cancelled")
                .with_origin(FailureOrigin::Harness)
                .with_side_effect(SideEffectState::Unknown)
                .with_hint("outcome unknown; verify current state before retrying")
        }
        Some(AgentEndReason::Error) => ToolResult::synthetic_error_kind(
            ErrorKind::Internal,
            "tool call aborted: agent run ended with error",
        )
        .with_origin(FailureOrigin::Harness)
        .with_side_effect(SideEffectState::Unknown)
        .with_hint("outcome unknown; verify current state before retrying"),
        Some(AgentEndReason::MaxTurns) => ToolResult::synthetic_error_kind(
            ErrorKind::BudgetExhausted,
            "tool call not completed: maximum turns reached",
        )
        .with_origin(FailureOrigin::Harness)
        .with_side_effect(SideEffectState::Unknown)
        .with_hint("outcome unknown; verify current state before retrying"),
        Some(AgentEndReason::Suspended) | Some(AgentEndReason::Completed) | None => {
            ToolResult::synthetic_error_kind(
                ErrorKind::Internal,
                "tool call ended without a result",
            )
            .with_origin(FailureOrigin::Harness)
            .with_side_effect(SideEffectState::Unknown)
            .with_hint("outcome unknown; verify current state before retrying")
        }
    }
}

impl RuntimeSession {
    /// Close any unresolved durable suspensions when a new unrelated user turn
    /// begins, emitting `SuspensionResolved(denied)` and synthetic error
    /// `ToolResult` blocks so provider `tool_use`/`tool_result` pairing stays
    /// valid.
    pub(super) fn abandon_pending_suspensions(&self) -> Result<(), LoomError> {
        let loaded = self.load_session()?;
        let pending = loom_session::pending_suspensions(&loaded)?;
        if pending.is_empty() {
            return Ok(());
        }
        let path = loaded.current_path()?;
        let mut tool_names = BTreeMap::<String, String>::new();
        let mut answered_calls = HashSet::<String>::new();
        for entry in path {
            if let EntryKind::Message { message } = &entry.kind {
                for block in &message.content {
                    match block {
                        ContentBlock::ToolCall { id, name, .. } => {
                            tool_names.insert(id.clone(), name.clone());
                        }
                        ContentBlock::ToolResult { tool_call_id, .. } => {
                            answered_calls.insert(tool_call_id.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        let mut entries = Vec::new();
        let mut result_blocks = Vec::new();
        for (execution, request) in pending {
            let reason = ABANDONED_SUSPENSION_REASON.to_string();
            entries.push(EntryKind::SuspensionResolved {
                execution,
                interaction_id: request.interaction_id().to_string(),
                resolution: loom_core::InteractionResolution::denied(Some(reason.clone())),
                grant_ref: None,
            });
            let call_id = request.tool_call_id().to_string();
            if answered_calls.insert(call_id.clone()) {
                let tool_name = request
                    .tool_name()
                    .map(str::to_string)
                    .or_else(|| tool_names.get(&call_id).cloned());
                let result = ToolResult::synthetic_error_kind(ErrorKind::SuspensionExpired, reason)
                    .with_origin(FailureOrigin::Harness)
                    .with_side_effect(SideEffectState::NotStarted)
                    .with_hint("previous pending action was abandoned and did not run");
                result_blocks.push(ContentBlock::from_tool_result(call_id, tool_name, &result));
            }
        }
        if !result_blocks.is_empty() {
            entries.push(EntryKind::Message {
                message: Message::tool_results(result_blocks),
            });
        }
        self.commit_entries(entries, DurabilityLevel::PowerLoss)?;
        Ok(())
    }
}
