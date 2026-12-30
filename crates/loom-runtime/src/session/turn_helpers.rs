//! Shared helpers for turn execution and boundary entry persistence.

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, CancellationToken, ErrorKind, LoomError, PendingBoundaryEntry,
    validate_boundary_entries,
};
use loom_session::{EntryKind, InvocationEndStatus, Session};

use crate::execution::InvocationStateStore;

use super::steer::SteerRouter;

/// Ensures active cancellation token, steering closure, and extension
/// turn/steerable flags are updated even when a turn exits early on error or
/// cancellation.
pub(super) struct ActiveTurnGuard {
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    turn_cancel: CancellationToken,
    steer_router: SteerRouter,
    request_projector: Option<Arc<crate::context::RuntimeRequestProjector>>,
    #[cfg(feature = "extensions")]
    ext: Option<(Arc<crate::extensions::RuntimeExtensionController>, String)>,
    finished: bool,
}

impl ActiveTurnGuard {
    pub(super) fn begin(
        active_cancel: Arc<Mutex<Option<CancellationToken>>>,
        steer_router: SteerRouter,
        cancel: CancellationToken,
        request_projector: Option<Arc<crate::context::RuntimeRequestProjector>>,
        #[cfg(feature = "extensions")] ext: Option<(
            Arc<crate::extensions::RuntimeExtensionController>,
            String,
        )>,
    ) -> Self {
        steer_router.begin_turn();
        *active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());
        #[cfg(feature = "extensions")]
        if let Some((controller, session_id)) = &ext {
            controller
                .admitter
                .begin_turn(session_id, Some(cancel.clone()));
            controller
                .session_control
                .set_active_cancel(session_id.clone(), cancel.clone());
        }
        Self {
            active_cancel,
            turn_cancel: cancel,
            steer_router,
            request_projector,
            #[cfg(feature = "extensions")]
            ext,
            finished: false,
        }
    }

    #[cfg(feature = "extensions")]
    pub(super) fn set_steerable(&self, steerable: bool) {
        if let Some((controller, session_id)) = &self.ext {
            controller.admitter.set_steerable(session_id, steerable);
        }
    }

    #[cfg(feature = "extensions")]
    pub(super) fn controller(&self) -> Option<&Arc<crate::extensions::RuntimeExtensionController>> {
        self.ext.as_ref().map(|(controller, _)| controller)
    }

    pub(super) fn finish(&mut self, interrupted: bool) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(projector) = &self.request_projector {
            projector.discard_staged();
        }
        self.steer_router.close_and_stash();
        {
            let mut slot = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_some_and(|current| current.same_token(&self.turn_cancel))
            {
                *slot = None;
            }
        }
        #[cfg(feature = "extensions")]
        if let Some((controller, session_id)) = &self.ext {
            controller.admitter.finish_turn(session_id, interrupted);
            controller.session_control.clear_active_cancel(session_id);
        }
        #[cfg(not(feature = "extensions"))]
        let _ = interrupted;
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        self.finish(false);
    }
}

pub(super) enum TurnMode {
    Prompt,
    Wake,
}

/// Tracks the origin phase of `Role::User` `MessageEnd` events within an active
/// run so initial prompts, mid-turn steers, and `on_turn_end`/`before_settle`
/// hook injections are persisted without colliding or duplicating.
pub(super) enum UserMessagePhase {
    InitialPrompt,
    Steer,
    HookInjected,
}

pub(super) fn error_source_name<'a>(
    error: &'a LoomError,
    origin: loom_core::FailureOrigin,
    provider_name: &'a str,
) -> Option<&'a str> {
    let detail_str = |key: &str| {
        error
            .details
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    match origin {
        loom_core::FailureOrigin::Tool => detail_str("tool_name").or_else(|| detail_str("tool")),
        loom_core::FailureOrigin::Extension => {
            detail_str("extension_id").or_else(|| detail_str("extension"))
        }
        loom_core::FailureOrigin::Delegation => {
            detail_str("delegation_id").or_else(|| detail_str("child_session_id"))
        }
        loom_core::FailureOrigin::Provider => detail_str("provider")
            .or_else(|| (!provider_name.trim().is_empty()).then_some(provider_name.trim())),
        _ => None,
    }
}

#[cfg(feature = "extensions")]
pub(super) fn lifecycle_event_for(
    event: &loom_core::AgentEvent,
    model: &str,
) -> Option<loom_ext::abi::LifecycleEvent> {
    use loom_core::{AgentEvent, Role};
    use loom_ext::abi::LifecycleEvent;
    match event {
        AgentEvent::AgentStart => Some(LifecycleEvent::AgentStart),
        AgentEvent::TurnStart { turn } => Some(LifecycleEvent::TurnStart { turn: *turn }),
        AgentEvent::TurnEnd { turn } => Some(LifecycleEvent::TurnEnd { turn: *turn }),
        AgentEvent::AgentEnd { reason } => Some(LifecycleEvent::AgentEnd {
            reason: reason.clone(),
        }),
        AgentEvent::MessageStart { message } if message.role == Role::Assistant => {
            Some(LifecycleEvent::ModelCallStart {
                model: model.to_string(),
            })
        }
        AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
            Some(LifecycleEvent::ModelCallEnd {
                message: message.clone(),
            })
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            arguments,
        } => Some(LifecycleEvent::ToolCallStart {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            arguments: arguments.clone(),
        }),
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            is_error,
            ..
        } => Some(LifecycleEvent::ToolCallEnd {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            is_error: *is_error,
        }),
        _ => None,
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::steer::SteerOrigin;
    use loom_core::AgentInput;

    #[test]
    fn active_turn_guard_cancels_and_clears_without_extensions() {
        let active_cancel = Arc::new(Mutex::new(None));
        let steer_router = SteerRouter::new(None);
        let cancel = CancellationToken::new();
        let mut guard = ActiveTurnGuard::begin(
            Arc::clone(&active_cancel),
            steer_router.clone(),
            cancel.clone(),
            None,
            #[cfg(feature = "extensions")]
            None,
        );
        assert!(steer_router.steer_with_origin(AgentInput::text("buffered"), SteerOrigin::User));

        let current = active_cancel.lock().unwrap().clone().expect("active token");
        current.cancel();
        assert!(cancel.is_cancelled());

        guard.finish(true);
        assert!(active_cancel.lock().unwrap().is_none());
        assert!(!steer_router.is_accepting());
        assert_eq!(
            steer_router
                .close_and_drain_undelivered()
                .into_iter()
                .map(|input| input.to_user_message())
                .collect::<Vec<_>>(),
            vec![loom_core::Message::user("buffered")]
        );
    }
}
