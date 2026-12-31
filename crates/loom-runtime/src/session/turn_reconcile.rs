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

pub(super) fn is_tool_gate_abort(error: &LoomError) -> bool {
    error.kind == ErrorKind::Permission
        && error.phase == Some(ErrorPhase::Hook)
        && error
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(serde_json::Value::as_str)
            == Some("tool_gate_abort")
}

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
        ErrorKind::Permission if is_tool_gate_abort(error) => ErrorDisposition::AbortTurn,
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
) -> Result<HashSet<String>, LoomError> {
    let loaded = store.load(session_id)?;
    let pending = loom_session::pending_suspensions(&loaded)?;
    Ok(pending
        .into_iter()
        .map(|(_, req)| req.tool_call_id().to_string())
        .collect())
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
    let suspended = match suspended_tool_call_ids(store, session_id) {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(
                session_id,
                error = %err,
                "skipping synthetic tool-result closing because live suspensions could not be read"
            );
            return;
        }
    };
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

pub(super) struct FailedTurnReconcile<'a> {
    pub(super) store: &'a dyn SessionStore,
    pub(super) raw_store: &'a dyn SessionStore,
    pub(super) session_id: &'a str,
    pub(super) lease: Option<&'a WriterLease>,
    pub(super) branch_id: &'a str,
    pub(super) invocation_ref: &'a ExecutionRef,
    pub(super) invocation_started_committed: bool,
    pub(super) turn_tool_results: Vec<ContentBlock>,
    pub(super) pending_calls: Vec<(String, String)>,
    pub(super) result_ids: &'a HashSet<String>,
    pub(super) end_reason: Option<&'a AgentEndReason>,
    pub(super) failure_record: &'a FailureRecord,
}

pub(super) fn reconcile_failed_turn(mut input: FailedTurnReconcile<'_>) {
    if !input.turn_tool_results.is_empty() {
        let blocks = std::mem::take(&mut input.turn_tool_results);
        let _ = input.store.append(
            input.session_id,
            EntryKind::Message {
                message: Message::tool_results(blocks),
            },
        );
    }
    if !matches!(input.end_reason, Some(AgentEndReason::Suspended)) {
        close_pending_calls_best_effort(
            input.store,
            input.session_id,
            input.pending_calls,
            input.result_ids,
            input.end_reason,
        );
    }
    if input.invocation_started_committed {
        let status = if matches!(input.end_reason, Some(AgentEndReason::Cancelled))
            || input.failure_record.kind == ErrorKind::Cancelled
        {
            InvocationEndStatus::Cancelled
        } else {
            InvocationEndStatus::Error
        };
        let _ = input.raw_store.commit_batch(
            input.session_id,
            input.lease,
            input.branch_id,
            vec![EntryKind::InvocationEnded {
                execution: input.invocation_ref.clone(),
                status,
                error: Some(input.failure_record.clone()),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use loom_core::{
        AgentEndReason, CommitSeq, ContentBlock, ErrorDisposition, ErrorVisibility, ExecutionRef,
        FailureOrigin, FailureRecord, LoomError, SideEffectState,
    };
    use loom_session::{
        CommitReceipt, DurabilityLevel, EntryId, EntryKind, InvocationEndStatus, Session,
        SessionEntry, SessionStore, SessionSummary, WriterLease,
    };
    use loom_testing::MemorySessionStore;

    use super::{
        FailedTurnReconcile, close_pending_calls_best_effort, reconcile_failed_turn,
        suspended_tool_call_ids,
    };

    struct FailLoadStore {
        inner: Arc<MemorySessionStore>,
    }

    impl SessionStore for FailLoadStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, _id: &str) -> Result<Session, LoomError> {
            Err(LoomError::session("load failed"))
        }
        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }
        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            self.inner.append(id, kind)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }
        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
        fn commit_batch(
            &self,
            id: &str,
            lease: Option<&WriterLease>,
            branch_id: &str,
            entries: Vec<EntryKind>,
            parent_id: Option<&EntryId>,
            expected_revision: Option<CommitSeq>,
            durability: DurabilityLevel,
        ) -> Result<CommitReceipt, LoomError> {
            self.inner.commit_batch(
                id,
                lease,
                branch_id,
                entries,
                parent_id,
                expected_revision,
                durability,
            )
        }
    }

    #[test]
    fn suspended_tool_call_ids_fails_closed_and_skips_synthetic_close() {
        let inner = Arc::new(MemorySessionStore::new());
        let session = inner.create().unwrap();
        let failing = FailLoadStore {
            inner: Arc::clone(&inner),
        };
        assert!(suspended_tool_call_ids(&failing, &session.id).is_err());

        close_pending_calls_best_effort(
            &failing,
            &session.id,
            vec![("c1".to_string(), "tool_a".to_string())],
            &Default::default(),
            Some(&AgentEndReason::Error),
        );
        let reloaded = inner.load(&session.id).unwrap();
        let has_synthetic = reloaded.entries.iter().any(|e| match &e.kind {
            EntryKind::Message { message } => message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. })),
            _ => false,
        });
        assert!(
            !has_synthetic,
            "must not synthesize tool results when load fails"
        );

        let failure = FailureRecord::from_error(
            &LoomError::cancel(),
            FailureOrigin::User,
            ErrorDisposition::AbortTurn,
            SideEffectState::NotStarted,
            ErrorVisibility::Both,
        );
        let exec = ExecutionRef::new(&session.id, "runtime", "inv-cancel");
        reconcile_failed_turn(FailedTurnReconcile {
            store: inner.as_ref(),
            raw_store: inner.as_ref(),
            session_id: &session.id,
            lease: None,
            branch_id: loom_session::DEFAULT_BRANCH_ID,
            invocation_ref: &exec,
            invocation_started_committed: true,
            turn_tool_results: vec![],
            pending_calls: vec![],
            result_ids: &Default::default(),
            end_reason: Some(&AgentEndReason::Error),
            failure_record: &failure,
        });
        let reloaded = inner.load(&session.id).unwrap();
        let status = reloaded.entries.iter().find_map(|e| match &e.kind {
            EntryKind::InvocationEnded { status, .. } => Some(*status),
            _ => None,
        });
        assert_eq!(status, Some(InvocationEndStatus::Cancelled));
    }
}
