//! Shared helpers for turn execution and boundary entry persistence.

use loom_core::{
    AgentEndReason, ErrorKind, LoomError, PendingBoundaryEntry, validate_boundary_entries,
};
use loom_session::{EntryKind, InvocationEndStatus, Session};

use crate::execution::InvocationStateStore;

pub(super) fn end_status_for_reason(reason: &AgentEndReason) -> InvocationEndStatus {
    match reason {
        AgentEndReason::Completed | AgentEndReason::MaxTurns => InvocationEndStatus::Completed,
        AgentEndReason::Suspended => InvocationEndStatus::Suspended,
        AgentEndReason::Cancelled => InvocationEndStatus::Cancelled,
        AgentEndReason::Error => InvocationEndStatus::Error,
    }
}

pub(super) fn find_admitted_request_outcome(
    session: &Session,
    client_request_id: &str,
) -> Result<Option<AgentEndReason>, LoomError> {
    let path = session.current_path()?;
    let mut matched_invocation_id: Option<String> = None;
    let mut ended_status: Option<InvocationEndStatus> = None;
    for entry in path {
        match &entry.kind {
            EntryKind::InvocationStarted {
                execution,
                client_request_id: Some(req_id),
                ..
            } if req_id == client_request_id => {
                matched_invocation_id = Some(execution.invocation_id.clone());
                ended_status = None;
            }
            EntryKind::InvocationEnded {
                execution, status, ..
            } if matched_invocation_id.as_deref() == Some(execution.invocation_id.as_str()) => {
                ended_status = Some(*status);
            }
            _ => {}
        }
    }
    Ok(matched_invocation_id.map(|_| match ended_status {
        Some(InvocationEndStatus::Suspended) => AgentEndReason::Suspended,
        Some(InvocationEndStatus::Cancelled) => AgentEndReason::Cancelled,
        Some(InvocationEndStatus::Error) | Some(InvocationEndStatus::Interrupted) => {
            AgentEndReason::Error
        }
        Some(InvocationEndStatus::Completed) | None => AgentEndReason::Completed,
    }))
}

pub(super) struct InvocationStateCleanup(pub(super) InvocationStateStore);

impl Drop for InvocationStateCleanup {
    fn drop(&mut self) {
        self.0.clear();
    }
}

pub(super) fn convert_boundary_entries(
    entries: &[PendingBoundaryEntry],
) -> Result<Vec<EntryKind>, LoomError> {
    validate_boundary_entries(entries)
        .map_err(|msg| LoomError::new(ErrorKind::InvalidRequest, msg))?;
    Ok(entries
        .iter()
        .map(|entry| match entry {
            PendingBoundaryEntry::Custom { custom_type, data } => EntryKind::Custom {
                data: data.clone(),
                namespace: Some(custom_type.clone()),
            },
            PendingBoundaryEntry::CustomMessage {
                custom_type,
                content,
                display,
                details,
            } => EntryKind::CustomMessage {
                custom_type: custom_type.clone(),
                content: content.clone(),
                display: *display,
                details: details.clone(),
            },
        })
        .collect())
}
