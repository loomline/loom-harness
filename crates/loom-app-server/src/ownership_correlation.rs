//! Optimistic concurrency checks, interaction correlation, fallback event
//! correlation, and pure cold-read snapshot assembly.

use std::time::Instant;

use loom_core::{
    CommitSeq, ErrorKind, ExecutionFrame, ExecutionRef, LoomError, OperationKind,
    PendingInteraction,
};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::RpcError;
use loom_protocol::params::InteractionResolveParams;
use loom_protocol::results::{SNAPSHOT_MESSAGE_LIMIT, SessionStatus, Snapshot};
use loom_protocol::{SessionEvent, SessionInfo};
use loom_session::{Session, SessionStore};
use serde_json::json;

use crate::error::map_store_error;
use crate::runtime::{latest_session_model_identity, latest_session_name};

/// Validates an optional optimistic-concurrency `expected_revision` against the
/// session's current canonical `CommitSeq`. Fails closed with a `Conflict` error
/// (`details.code = "stale_revision"`) on mismatch.
pub fn check_expected_revision(
    store: &dyn SessionStore,
    session_id: &str,
    expected: Option<CommitSeq>,
) -> Result<CommitSeq, RpcError> {
    let session = store.load(session_id).map_err(map_store_error)?;
    let current = session.commit_seq;
    if let Some(expected_rev) = expected
        && expected_rev != current
    {
        let err = LoomError::new(
            ErrorKind::Conflict,
            format!("stale revision for session {session_id}: expected {expected_rev}, current {current}"),
        )
        .with_details(json!({
            "code": "stale_revision",
            "session_id": session_id,
            "expected": expected_rev.as_u64(),
            "current": current.as_u64(),
        }));
        return Err(RpcError::with_error_info(error_codes::CONFLICT, err));
    }
    Ok(current)
}

/// Validates required authoritative correlation fields on
/// `interaction/resolve` against the persisted pending interaction.
pub fn verify_interaction_correlation(
    pending: &PendingInteraction,
    params: &InteractionResolveParams,
) -> Result<(), RpcError> {
    if let Some(expected_session) = &pending.session_id
        && expected_session != &params.session_id
    {
        return Err(RpcError::invalid_params(format!(
            "interaction session mismatch: expected {expected_session}, got {}",
            params.session_id
        )));
    }
    if params.invocation_id.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "interaction invocation_id is required for {}",
            params.interaction_id
        )));
    }
    if params.operation_id.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "interaction operation_id is required for {}",
            params.interaction_id
        )));
    }
    if params.argument_digest.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "interaction argument_digest is required for {}",
            params.interaction_id
        )));
    }
    if pending.invocation_id.as_deref() != Some(params.invocation_id.as_str()) {
        return Err(RpcError::invalid_params(format!(
            "interaction invocation_id mismatch for {}",
            params.interaction_id
        )));
    }
    if pending.operation_id.as_deref() != Some(params.operation_id.as_str()) {
        return Err(RpcError::invalid_params(format!(
            "interaction operation_id mismatch for {}",
            params.interaction_id
        )));
    }
    if pending.attempt != Some(params.attempt) {
        return Err(RpcError::invalid_params(format!(
            "interaction attempt mismatch for {}",
            params.interaction_id
        )));
    }
    if pending.argument_digest.as_deref() != Some(params.argument_digest.as_str()) {
        return Err(RpcError::invalid_params(format!(
            "interaction argument_digest mismatch for {}",
            params.interaction_id
        )));
    }
    Ok(())
}

/// Computes `remaining_timeout_ms` for a pending interaction given its deadline.
/// Returns `None` if the interaction has already expired.
pub fn apply_interaction_timeout(
    mut interaction: PendingInteraction,
    deadline: Option<Instant>,
    now: Instant,
) -> Option<PendingInteraction> {
    if let Some(deadline) = deadline {
        if now >= deadline {
            return None;
        }
        interaction.remaining_timeout_ms = Some(deadline.duration_since(now).as_millis() as u64);
    }
    Some(interaction)
}

/// Derives fallback `(ExecutionRef, ExecutionFrame)` correlation metadata for
/// non-core server-synthesized events or backends that do not emit
/// [`loom_core::AgentEventEnvelope`]. Core run events should pass the
/// authoritative envelope directly.
pub fn event_correlation(
    session_id: &str,
    active_turn_id: Option<&str>,
    event: &SessionEvent,
) -> (ExecutionRef, ExecutionFrame) {
    let invocation_id = match event {
        SessionEvent::TurnStart { turn_id, .. }
        | SessionEvent::TurnEnd { turn_id, .. }
        | SessionEvent::MessageStart { turn_id, .. } => turn_id.clone(),
        SessionEvent::Error {
            turn_id: Some(turn_id),
            ..
        } => turn_id.clone(),
        _ => active_turn_id.unwrap_or("").to_string(),
    };
    let mut exec_ref = ExecutionRef::new(session_id, "agent", invocation_id.clone());
    let frame = match event {
        SessionEvent::TurnStart { index, .. } | SessionEvent::TurnEnd { index, .. } => {
            ExecutionFrame::Step {
                index: *index as u32,
            }
        }
        SessionEvent::ToolStart { tool_call_id, .. }
        | SessionEvent::ToolUpdate { tool_call_id, .. }
        | SessionEvent::ToolEnd { tool_call_id, .. } => {
            exec_ref.operation_id = Some(tool_call_id.clone());
            ExecutionFrame::Operation {
                kind: OperationKind::Tool,
                attempt: 1,
            }
        }
        SessionEvent::RetryStart { attempt, .. } | SessionEvent::RetryEnd { attempt, .. } => {
            ExecutionFrame::ModelAttempt {
                model_call_id: invocation_id,
                attempt: *attempt,
            }
        }
        _ => ExecutionFrame::Invocation,
    };
    (exec_ref, frame)
}

/// Performs a pure cold read of `session_id` directly from `store`: creates no
/// live runtime owner, acquires no writer lease, and produces no side effects.
pub fn cold_read_snapshot(
    store: &dyn SessionStore,
    session_id: &str,
) -> Result<Snapshot, RpcError> {
    let session = store.load(session_id).map_err(map_store_error)?;
    build_cold_snapshot(&session)
}

fn build_cold_snapshot(session: &Session) -> Result<Snapshot, RpcError> {
    let mut entries = session.project_client_entries().map_err(map_store_error)?;
    crate::translate::sanitize_projected_messages(&mut entries);
    let (messages, history_cursor) = crate::runtime::preview_and_bound_messages(
        entries,
        SNAPSHOT_MESSAGE_LIMIT,
        crate::runtime::TRANSCRIPT_PAGE_BYTE_BUDGET,
    );
    let pending_interactions: Vec<loom_core::PendingInteraction> =
        loom_session::pending_interactions(session)
            .map_err(map_store_error)?
            .into_iter()
            .map(|interaction| {
                if interaction.session_id.is_none() {
                    interaction.with_session_id(&session.id)
                } else {
                    interaction
                }
            })
            .collect();
    let extension_states =
        crate::runtime::extension_state_snapshots(session).map_err(map_store_error)?;
    let mut info = SessionInfo::default();
    info.name = latest_session_name(session);
    let (model, provider) = latest_session_model_identity(session);
    info.model = model;
    info.provider = provider;
    Ok(Snapshot {
        session_id: session.id.clone(),
        log_epoch: 0,
        seq: 0,
        commit_seq: session.commit_seq,
        writer_epoch: session.writer_epoch,
        branch_id: Some(session.branch_id.clone()),
        head: session.leaf.clone(),
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: crate::runtime::has_abandoned_invocation(session),
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info,
        messages,
        history_cursor,
        pending_ui_prompt_count: pending_interactions.len(),
        pending_extension_ui: Vec::new(),
        pending_interactions,
        usage: None,
        extension_states,
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    })
}
