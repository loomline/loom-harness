//! Synthetic tool-result reconciliation helpers for turn finalization and
//! abandoned suspensions.

use std::collections::{BTreeMap, HashSet};

use loom_core::{
    AgentEndReason, ContentBlock, ErrorDisposition, ErrorKind, ErrorPhase, ErrorVisibility,
    ExecutionRef, FailureOrigin, FailureRecord, LoomError, Message, SideEffectState, ToolResult,
};
use loom_session::{DurabilityLevel, EntryKind, InvocationEndStatus, SessionStore, WriterLease};

use super::RuntimeSession;

const ABANDONED_SUSPENSION_REASON: &str = "tool call abandoned: superseded by a new user turn";

pub(super) fn failure_record_for_error(
    error: &LoomError,
    end_reason: Option<&AgentEndReason>,
) -> FailureRecord {
    let origin = match error.phase {
        Some(ErrorPhase::Transport) | Some(ErrorPhase::Stream) => FailureOrigin::Provider,
        Some(ErrorPhase::Tool) => FailureOrigin::Tool,
        Some(ErrorPhase::Hook) | Some(ErrorPhase::Middleware) => FailureOrigin::Harness,
        Some(ErrorPhase::Session) => FailureOrigin::Session,
        Some(ErrorPhase::Policy) => FailureOrigin::Policy,
        Some(ErrorPhase::Protocol) => FailureOrigin::Protocol,
        _ => match error.kind {
            ErrorKind::RateLimit
            | ErrorKind::QuotaExhausted
            | ErrorKind::ContextOverflow
            | ErrorKind::ContentFiltered
            | ErrorKind::Auth
            | ErrorKind::UnsupportedMedia
            | ErrorKind::Upstream => FailureOrigin::Provider,
            ErrorKind::ToolError | ErrorKind::ToolTimeout => FailureOrigin::Tool,
            ErrorKind::Session => FailureOrigin::Session,
            ErrorKind::Permission | ErrorKind::PolicyUnavailable => FailureOrigin::Policy,
            ErrorKind::Cancelled if matches!(end_reason, Some(AgentEndReason::Cancelled)) => {
                FailureOrigin::User
            }
            _ => FailureOrigin::Harness,
        },
    };
    let disposition = match error.kind {
        ErrorKind::ContextOverflow => ErrorDisposition::CompactAndRetry,
        ErrorKind::Auth | ErrorKind::QuotaExhausted => ErrorDisposition::AskUser,
        ErrorKind::Permission
            if error.phase == Some(ErrorPhase::Hook)
                && error
                    .details
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(serde_json::Value::as_str)
                    == Some("tool_gate_abort") =>
        {
            ErrorDisposition::AbortTurn
        }
        ErrorKind::Permission
        | ErrorKind::PolicyUnavailable
        | ErrorKind::ApprovalTimeout
        | ErrorKind::UserRejected
        | ErrorKind::SuspensionExpired => ErrorDisposition::DenyAction,
        _ if error.retryable => ErrorDisposition::RetryTransient,
        _ => ErrorDisposition::AbortTurn,
    };
    let visibility = match error.kind {
        ErrorKind::Auth | ErrorKind::QuotaExhausted | ErrorKind::Session => ErrorVisibility::User,
        _ => ErrorVisibility::Both,
    };
    let side_effect = match error.phase {
        Some(ErrorPhase::Tool) => SideEffectState::Unknown,
        _ => SideEffectState::NotStarted,
    };
    FailureRecord::from_error(error, origin, disposition, side_effect, visibility)
}

pub(super) fn suspended_tool_call_ids(
    store: &dyn SessionStore,
    session_id: &str,
) -> HashSet<String> {
    let Ok(loaded) = store.load(session_id) else {
        return HashSet::new();
    };
    let Ok(pending) = loom_session::pending_suspensions(&loaded) else {
        return HashSet::new();
    };
    pending
        .into_iter()
        .map(|(_, req)| req.tool_call_id().to_string())
        .collect()
}

pub(super) fn close_pending_calls_best_effort(
    store: &dyn SessionStore,
    session_id: &str,
    pending_calls: Vec<(String, String)>,
    result_ids: &HashSet<String>,
    end_reason: Option<&AgentEndReason>,
) {
    if pending_calls.is_empty() {
        return;
    }
    let suspended = suspended_tool_call_ids(store, session_id);
    let synthetic_result = synthetic_end_result(end_reason);
    let synthetic: Vec<ContentBlock> = pending_calls
        .into_iter()
        .filter(|(id, _)| !result_ids.contains(id) && !suspended.contains(id))
        .map(|(id, name)| ContentBlock::from_tool_result(id, Some(name), &synthetic_result))
        .collect();
    if !synthetic.is_empty() {
        let _ = store.append(
            session_id,
            EntryKind::Message {
                message: Message::tool_results(synthetic),
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_failed_turn(
    store: &dyn SessionStore,
    raw_store: &dyn SessionStore,
    session_id: &str,
    lease: Option<&WriterLease>,
    branch_id: &str,
    invocation_ref: &ExecutionRef,
    invocation_started_committed: bool,
    mut turn_tool_results: Vec<ContentBlock>,
    pending_calls: Vec<(String, String)>,
    result_ids: &HashSet<String>,
    end_reason: Option<&AgentEndReason>,
    failure_record: &FailureRecord,
) {
    if !turn_tool_results.is_empty() {
        let blocks = std::mem::take(&mut turn_tool_results);
        let _ = store.append(
            session_id,
            EntryKind::Message {
                message: Message::tool_results(blocks),
            },
        );
    }
    if !matches!(end_reason, Some(AgentEndReason::Suspended)) {
        close_pending_calls_best_effort(store, session_id, pending_calls, result_ids, end_reason);
    }
    if invocation_started_committed {
        let status = match end_reason {
            Some(AgentEndReason::Cancelled) => InvocationEndStatus::Cancelled,
            _ => InvocationEndStatus::Error,
        };
        let _ = raw_store.commit_batch(
            session_id,
            lease,
            branch_id,
            vec![EntryKind::InvocationEnded {
                execution: invocation_ref.clone(),
                status,
                error: Some(failure_record.clone()),
            }],
            None,
            None,
            DurabilityLevel::PowerLoss,
        );
    }
}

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
    /// Refresh process-level capability health state from active MCP statuses
    /// and non-destructive extension error summaries.
    pub(crate) fn sync_capability_health(&self) {
        let mut snap = self
            .capability_health
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "mcp")]
        {
            let statuses = self.mcp_statuses();
            snap.sync_mcp_statuses(&statuses);
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = &self.composite_host {
            snap.sync_extension_host(host);
        }
        let _ = &mut *snap;
    }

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
