//! Helpers for subsession live-state merging, `Killed` write-gating, and
//! `trigger/list` dispatch.

use std::collections::HashMap;
use std::sync::Arc;

use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::results::{SessionStatus, Snapshot};
use loom_protocol::subsession::SubsessionDescriptor;
use loom_protocol::triggers::{TriggerGroup, TriggerListParams, TriggerListResult};
use serde_json::Value;

use super::session::load_or_get;
use super::{parse_params, to_value};
use crate::error::{session_killed_error, session_non_interactive_error};
use crate::runtime::SessionRuntime;
use crate::server::ConnectionState;

/// True when `runtime` represents a non-interactive child session.
pub(super) fn is_non_interactive_child(runtime: &SessionRuntime) -> bool {
    runtime
        .shared
        .subsession_descriptor()
        .is_some_and(|desc| !desc.interactive)
}

/// Rejects mutating RPCs targeting a permanently killed or non-interactive
/// child session with `-32003 INVALID_STATE`.
/// Uses `try_lock` so it never deadlocks while a turn holds the backend lock.
pub(super) fn ensure_mutable(runtime: &Arc<SessionRuntime>) -> Result<(), RpcError> {
    if let Ok(backend) = runtime.backend.try_lock() {
        runtime.shared.sync_from_backend(backend.as_ref());
    }
    if runtime.shared.is_killed() {
        return Err(session_killed_error(&runtime.shared.session_id));
    }
    if is_non_interactive_child(runtime) {
        return Err(session_non_interactive_error(&runtime.shared.session_id));
    }
    Ok(())
}

/// Refreshes lifecycle state from an already-locked backend and rejects
/// mutations on permanently killed or non-interactive child sessions.
pub(super) fn ensure_mutable_locked(
    runtime: &Arc<SessionRuntime>,
    backend: &dyn crate::backend::SessionBackend,
) -> Result<(), RpcError> {
    runtime.shared.sync_from_backend(backend);
    if runtime.shared.is_killed() {
        return Err(session_killed_error(&runtime.shared.session_id));
    }
    if is_non_interactive_child(runtime) {
        return Err(session_non_interactive_error(&runtime.shared.session_id));
    }
    Ok(())
}

/// Checks live parent descriptors for a cold killed or non-interactive child session.
pub(super) async fn ensure_cold_mutable(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Result<(), RpcError> {
    let runtimes = state.ownership.all_runtimes().await;
    for runtime in runtimes {
        if let Ok(backend) = runtime.backend.try_lock() {
            runtime.shared.sync_from_backend(backend.as_ref());
        }
        for desc in runtime.shared.child_subsession_descriptors() {
            if desc.child_session_id != session_id {
                continue;
            }
            if desc.state.is_killed() {
                return Err(session_killed_error(session_id));
            }
            if !desc.interactive {
                return Err(session_non_interactive_error(session_id));
            }
        }
    }
    Ok(())
}

/// Collects live [`SubsessionDescriptor`]s across all registered owners and
/// their tracked child lists without blocking on busy backend locks.
pub(super) async fn collect_live_subsessions(
    state: &Arc<ConnectionState>,
) -> HashMap<String, SubsessionDescriptor> {
    let mut descriptors = HashMap::new();
    let runtimes = state.ownership.all_runtimes().await;
    for runtime in runtimes {
        if let Ok(backend) = runtime.backend.try_lock() {
            runtime.shared.sync_from_backend(backend.as_ref());
        }
        if let Some(desc) = runtime.shared.subsession_descriptor() {
            descriptors.insert(desc.child_session_id.clone(), desc);
        }
        for child in runtime.shared.child_subsession_descriptors() {
            descriptors
                .entry(child.child_session_id.clone())
                .or_insert(child);
        }
    }
    descriptors
}

/// Enriches a cold-read snapshot with live owner or parent-published
/// subsession metadata and status without creating a runtime owner or
/// acquiring any writer lease.
pub(super) async fn enrich_cold_snapshot(state: &Arc<ConnectionState>, snapshot: &mut Snapshot) {
    if let Some(runtime) = state.ownership.get(&snapshot.session_id).await {
        if let Ok(backend) = runtime.backend.try_lock() {
            runtime.shared.sync_from_backend(backend.as_ref());
        }
        let is_killed = runtime.shared.is_killed();
        let pause_reason = runtime.shared.pause_reason();
        let subsession = runtime.shared.subsession_descriptor();
        let subsessions = runtime.shared.child_subsession_descriptors();
        let active = runtime.shared.state.lock().await.active.is_some();
        snapshot.pause_reason = pause_reason;
        snapshot.subsession = subsession;
        snapshot.subsessions = subsessions;
        snapshot.status = if is_killed {
            SessionStatus::Killed
        } else if active {
            SessionStatus::Running
        } else if snapshot.pause_reason.is_some() {
            SessionStatus::Paused
        } else {
            SessionStatus::Idle
        };
        snapshot.resumable = crate::runtime::is_resumable_state(
            snapshot.status,
            snapshot.subsession.as_ref(),
            snapshot.resumable,
        );
        return;
    }
    let live = collect_live_subsessions(state).await;
    if let Some(desc) = live.get(&snapshot.session_id) {
        snapshot.pause_reason = desc.pause_reason.clone();
        snapshot.status = match desc.state {
            loom_protocol::subsession::SubsessionState::Killed => SessionStatus::Killed,
            loom_protocol::subsession::SubsessionState::Paused => SessionStatus::Paused,
            loom_protocol::subsession::SubsessionState::Running => SessionStatus::Running,
            _ => SessionStatus::Idle,
        };
        snapshot.subsession = Some(desc.clone());
        snapshot.resumable = crate::runtime::is_resumable_state(
            snapshot.status,
            snapshot.subsession.as_ref(),
            snapshot.resumable,
        );
    }
}

/// Handles `trigger/list`, combining optional server-level `TriggerProvider`
/// groups with backend-supplied groups when available.
pub(super) async fn trigger_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: TriggerListParams = parse_params(request)?;
    let mut groups: Vec<TriggerGroup> = Vec::new();
    if let Some(provider) = &state.config.trigger_provider {
        groups.extend(provider(
            &params.session_id,
            params.prefix.as_deref(),
            params.query.as_deref(),
        ));
    }
    if let Some(runtime) = state.ownership.get(&params.session_id).await {
        if let Ok(backend) = runtime.backend.try_lock() {
            groups.extend(backend.list_triggers(params.prefix.as_deref(), params.query.as_deref()));
        }
    } else if state.config.trigger_provider.is_none() {
        let runtime = load_or_get(state, &params.session_id).await?;
        let backend = runtime.backend.lock().await;
        groups.extend(backend.list_triggers(params.prefix.as_deref(), params.query.as_deref()));
    }
    if let Some(prefix) = params.prefix.as_deref() {
        groups.retain(|group| group.prefix == prefix);
    }
    to_value(TriggerListResult { groups })
}
