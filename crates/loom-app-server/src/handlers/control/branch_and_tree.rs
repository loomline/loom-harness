use std::sync::Arc;

use loom_core::{ErrorKind, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    DEFAULT_SESSION_HISTORY_LIMIT, MAX_SESSION_HISTORY_LIMIT, SessionForkParams,
    SessionHistoryParams, SessionSwitchLeafParams, SessionTreeParams,
};
use loom_protocol::results::{
    SessionForkResult, SessionHistoryResult, SessionSwitchLeafResult, SessionTreeNode,
    SessionTreeResult,
};
use loom_session::{Session, session_tree as build_session_tree};
use serde_json::Value;

use super::{BranchOpCancelGuard, emit_control_updates, map_backend_error, resolve_store_for};
use crate::error::{map_loom_error, map_session_error, map_store_error};
use crate::facets::unsupported_facet_error;
use crate::handlers::session::load_or_get;
use crate::handlers::subsession::{ensure_not_killed, ensure_not_killed_locked};
use crate::handlers::{parse_params, to_value};
use crate::runtime::{
    SessionRuntime, apply_context_info, drain_extension_and_ui_updates, merge_runtime_info_identity,
};
use crate::server::ConnectionState;

async fn refresh_state_after_leaf_change(
    runtime: &Arc<SessionRuntime>,
    mut info: loom_protocol::SessionInfo,
    context_window: Option<u64>,
    context_usage: Option<loom_protocol::ContextUsage>,
    extension_updates: Vec<loom_protocol::ExtensionStateSnapshot>,
    content_updates: Vec<(String, loom_core::Message)>,
    ui_updates: Option<(
        Vec<loom_protocol::ui_descriptors::UiDescriptor>,
        Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
    )>,
) -> Result<Session, RpcError> {
    emit_control_updates(runtime, extension_updates, content_updates, ui_updates).await;
    apply_context_info(&mut info, context_window, context_usage);
    let session = runtime
        .shared
        .store
        .load(&runtime.shared.session_id)
        .map_err(map_store_error)?;
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        runtime_state.context_window = context_window;
        merge_runtime_info_identity(&mut runtime_state, &mut info);
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
    }
    Ok(session)
}

pub(in crate::handlers) async fn session_tree(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionTreeParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let session = runtime
        .shared
        .store
        .load(&runtime.shared.session_id)
        .map_err(map_store_error)?;
    let tree = build_session_tree(&session).map_err(map_store_error)?;
    let nodes = tree
        .nodes
        .into_iter()
        .map(|node| SessionTreeNode {
            id: node.id,
            parent_id: node.parent_id,
            kind: node.kind,
            role: node.role,
            label: node.label,
            summary: node.summary,
            on_path: node.on_path,
        })
        .collect();
    to_value(SessionTreeResult {
        session_id: runtime.shared.session_id.clone(),
        leaf: tree.leaf,
        active_path: tree.active_path,
        nodes,
    })
}

fn invalid_param(message: impl Into<String>) -> RpcError {
    map_loom_error(
        LoomError::new(ErrorKind::InvalidRequest, message),
        error_codes::INTERNAL_ERROR,
    )
}

/// Bounded page of the projected persisted transcript for the current leaf.
/// Reads the store directly so it works during an active turn and emits no
/// events; pending synthetic user messages are intentionally excluded.
pub(in crate::handlers) async fn session_history(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionHistoryParams = parse_params(request)?;
    let limit = params.limit.unwrap_or(DEFAULT_SESSION_HISTORY_LIMIT);
    if limit == 0 || limit > MAX_SESSION_HISTORY_LIMIT {
        return Err(invalid_param(format!(
            "limit must be between 1 and {MAX_SESSION_HISTORY_LIMIT}"
        )));
    }
    let store = resolve_store_for(state, &params.session_id)
        .await
        .map_err(|_| RpcError::session_not_found(&params.session_id))?;
    // The persistence + forwarding critical section and this snapshot share
    // the server-wide child-event serializer lock, so history observes each
    // child message and its forwarded-event cursor together or not at all.
    let (session, child_event_cursor) = {
        let _serialize = state
            .child_event_sync
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let session = store.load(&params.session_id).map_err(map_store_error)?;
        let cursor = state
            .child_event_seqs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&params.session_id)
            .copied();
        (session, cursor)
    };
    let mut entries = session
        .project_client_entries()
        .map_err(map_session_error)?;
    crate::translate::sanitize_projected_messages(&mut entries);
    let end = match params.before_entry_id.as_deref() {
        Some(cursor) => entries
            .iter()
            .position(|(entry_id, _)| entry_id.as_deref() == Some(cursor))
            .ok_or_else(|| invalid_param(format!("unknown history cursor: {cursor}")))?,
        None => entries.len(),
    };
    entries.truncate(end);
    let byte_budget = crate::runtime::transcript_byte_budget(state.config.max_frame_bytes);
    let (messages, next_cursor) =
        crate::runtime::preview_and_bound_messages(entries, limit as usize, byte_budget);
    to_value(SessionHistoryResult {
        session_id: params.session_id,
        leaf: session.leaf.clone(),
        messages,
        next_cursor,
        child_event_cursor,
    })
}

pub(in crate::handlers) async fn session_switch_leaf(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSwitchLeafParams = parse_params(request)?;
    if params.entry_id.trim().is_empty() {
        return Err(RpcError::invalid_params("entry_id must not be empty"));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_not_killed(&runtime)?;
    if let Some(key) = params.client_request_id.as_deref() {
        let runtime_state = runtime.shared.state.lock().await;
        if let Some(cached) = runtime_state.idempotency.get(key) {
            return Ok(cached);
        }
    }
    crate::ownership::check_expected_revision(
        runtime.shared.store.as_ref(),
        &runtime.shared.session_id,
        params.expected_revision,
    )?;
    let busy = "cannot switch leaf while a turn, compaction, or branch operation is running";
    let guard = BranchOpCancelGuard::begin(&runtime, busy).await?;
    let cancel = guard.token.clone();
    let result = async {
        let mut backend = runtime.backend.lock().await;
        ensure_not_killed_locked(&runtime, backend.as_ref())?;
        let control = backend.control_facet_mut().ok_or_else(|| {
            map_backend_error(unsupported_facet_error(
                "control",
                "backend does not support leaf switching",
            ))
        })?;
        let summary = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RpcError::invalid_state("switch leaf cancelled"));
            }
            res = control.switch_leaf(&params.entry_id, params.summarize) => {
                res.map_err(map_backend_error)?
            }
        };
        let info = backend.session_info();
        let context_window = backend.context_window();
        let context_usage = backend.context_usage();
        let (extension_updates, content_updates, ui_updates) =
            drain_extension_and_ui_updates(backend.as_mut());
        drop(backend);
        let session = refresh_state_after_leaf_change(
            &runtime,
            info,
            context_window,
            context_usage,
            extension_updates,
            content_updates,
            ui_updates,
        )
        .await?;
        let value = to_value(SessionSwitchLeafResult {
            session_id: runtime.shared.session_id.clone(),
            leaf: session.leaf,
            summary,
        })?;
        if let Some(key) = params.client_request_id {
            runtime
                .shared
                .state
                .lock()
                .await
                .idempotency
                .insert(key, value.clone());
        }
        Ok(value)
    }
    .await;
    guard.clear().await;
    result
}

pub(in crate::handlers) async fn session_fork(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionForkParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    if let Some(key) = params.client_request_id.as_deref() {
        let runtime_state = runtime.shared.state.lock().await;
        if let Some(cached) = runtime_state.idempotency.get(key) {
            return Ok(cached);
        }
    }
    crate::ownership::check_expected_revision(
        runtime.shared.store.as_ref(),
        &runtime.shared.session_id,
        params.expected_revision,
    )?;
    let busy = "cannot fork while a turn, compaction, or branch operation is running";
    let guard = BranchOpCancelGuard::begin(&runtime, busy).await?;
    let cancel = guard.token.clone();
    let result = async {
        let mut backend = runtime.backend.lock().await;
        let control = backend.control_facet_mut().ok_or_else(|| {
            map_backend_error(unsupported_facet_error(
                "control",
                "backend does not support fork",
            ))
        })?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RpcError::invalid_state("fork cancelled"));
            }
            res = control.fork_with_profile(params.from_entry_id, params.profile) => {
                res.map_err(map_backend_error)?;
            }
        }
        let info = backend.session_info();
        let context_window = backend.context_window();
        let context_usage = backend.context_usage();
        let (extension_updates, content_updates, ui_updates) =
            drain_extension_and_ui_updates(backend.as_mut());
        drop(backend);
        let session = refresh_state_after_leaf_change(
            &runtime,
            info,
            context_window,
            context_usage,
            extension_updates,
            content_updates,
            ui_updates,
        )
        .await?;
        let value = to_value(SessionForkResult {
            session_id: runtime.shared.session_id.clone(),
            leaf: session.leaf,
        })?;
        if let Some(key) = params.client_request_id {
            runtime
                .shared
                .state
                .lock()
                .await
                .idempotency
                .insert(key, value.clone());
        }
        Ok(value)
    }
    .await;
    guard.clear().await;
    result
}
