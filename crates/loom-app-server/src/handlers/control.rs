use std::sync::Arc;

use loom_core::{ErrorKind, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    DEFAULT_SESSION_HISTORY_LIMIT, MAX_SESSION_HISTORY_LIMIT, ModelListParams, SessionDeleteParams,
    SessionForkParams, SessionHistoryParams, SessionListParams, SessionSetModelParams,
    SessionSetNameParams, SessionSetPermissionModeParams, SessionSetThinkingParams,
    SessionSwitchLeafParams, SessionTreeParams,
};
use loom_protocol::results::{
    ModelListResult, ModelSummary, SessionDeleteResult, SessionForkResult, SessionHistoryResult,
    SessionListEntry, SessionListResult, SessionSetModelResult, SessionSetNameResult,
    SessionSetPermissionModeResult, SessionSetThinkingResult, SessionSwitchLeafResult,
    SessionTreeNode, SessionTreeResult,
};
use loom_session::{EntryKind, Session, SessionStore, session_tree as build_session_tree};
use serde_json::{Value, json};

use super::session::{get_registered, load_or_get};
use super::subsession::{collect_live_subsessions, ensure_not_killed, ensure_not_killed_locked};
use super::{parse_params, parse_params_or_default, to_value};
use crate::error::{is_session_not_found, map_loom_error, map_session_error, map_store_error};
use crate::runtime::{
    SessionRuntime, apply_context_info, emit_extension_content_updates_locked,
    emit_extension_state_updates_locked, emit_ui_descriptor_updates_locked,
    has_abandoned_invocation, is_resumable_state, latest_session_model, latest_session_name,
    latest_user_message_preview, merge_runtime_info_identity,
};
use crate::server::ConnectionState;

/// Namespace for session metadata entries such as the display name.
const NAME_NAMESPACE: &str = "session";

fn map_backend_error(error: loom_core::LoomError) -> RpcError {
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

/// Refuses control mutations while a turn is running or manual compaction is
/// in progress so backend state never changes mid-turn or mid-compaction.
pub(super) async fn ensure_idle(
    runtime: &Arc<SessionRuntime>,
    message: &str,
) -> Result<(), RpcError> {
    let state = runtime.shared.state.lock().await;
    if state.active.is_some() || state.compacting || state.branch_op_cancel.is_some() {
        return Err(RpcError::invalid_state(message));
    }
    Ok(())
}

struct BranchOpCancelGuard {
    shared: Arc<crate::runtime::RuntimeShared>,
    token: loom_core::CancellationToken,
    cleared: bool,
}

impl BranchOpCancelGuard {
    async fn begin(runtime: &Arc<SessionRuntime>, busy_message: &str) -> Result<Self, RpcError> {
        let token = loom_core::CancellationToken::new();
        let mut state = runtime.shared.state.lock().await;
        if state.active.is_some() || state.compacting || state.branch_op_cancel.is_some() {
            return Err(RpcError::invalid_state(busy_message));
        }
        state.branch_op_cancel = Some(token.clone());
        Ok(Self {
            shared: Arc::clone(&runtime.shared),
            token,
            cleared: false,
        })
    }

    async fn clear(mut self) {
        self.cleared = true;
        let mut state = self.shared.state.lock().await;
        if state
            .branch_op_cancel
            .as_ref()
            .is_some_and(|existing| existing.same_token(&self.token))
        {
            state.branch_op_cancel = None;
        }
    }
}

impl Drop for BranchOpCancelGuard {
    fn drop(&mut self) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        if let Ok(mut state) = self.shared.state.try_lock() {
            if state
                .branch_op_cancel
                .as_ref()
                .is_some_and(|existing| existing.same_token(&self.token))
            {
                state.branch_op_cancel = None;
            }
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let shared = Arc::clone(&self.shared);
            let token = self.token.clone();
            handle.spawn(async move {
                let mut state = shared.state.lock().await;
                if state
                    .branch_op_cancel
                    .as_ref()
                    .is_some_and(|existing| existing.same_token(&token))
                {
                    state.branch_op_cancel = None;
                }
            });
        }
    }
}

async fn emit_control_updates(
    runtime: &Arc<SessionRuntime>,
    extension_updates: Vec<loom_protocol::ExtensionStateSnapshot>,
    content_updates: Vec<(String, loom_core::Message)>,
    ui_updates: Option<(
        Vec<loom_protocol::ui_descriptors::UiDescriptor>,
        Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
    )>,
) {
    if extension_updates.is_empty() && content_updates.is_empty() && ui_updates.is_none() {
        return;
    }
    let mut state = runtime.shared.state.lock().await;
    emit_extension_state_updates_locked(&runtime.shared, &mut state, extension_updates).await;
    emit_extension_content_updates_locked(&runtime.shared, &mut state, content_updates).await;
    emit_ui_descriptor_updates_locked(
        &runtime.shared,
        &mut state,
        runtime.extension_ui.as_ref(),
        ui_updates,
    )
    .await;
}

/// Store resolution for catalog-wide operations: the configured store wins,
/// then any registered runtime's store (sessions share one archive per host).
pub(super) async fn resolve_store(
    state: &Arc<ConnectionState>,
) -> Result<Arc<dyn SessionStore>, RpcError> {
    if let Some(store) = &state.config.store {
        return Ok(store.clone());
    }
    let sessions = state.ownership.lock_owners().await;
    if let Some(runtime) = sessions.values().next() {
        return Ok(runtime.shared.store.clone());
    }
    Err(RpcError::invalid_state("no session store configured"))
}

/// Store resolution for single-session operations: prefer the store owned by
/// that session's registered runtime before falling back to the configured
/// store or another registered runtime's store.
pub(super) async fn resolve_store_for(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Result<Arc<dyn SessionStore>, RpcError> {
    if let Some(runtime) = get_registered(state, session_id).await {
        return Ok(runtime.shared.store.clone());
    }
    resolve_store(state).await
}

async fn cached_models(runtime: &Arc<SessionRuntime>) -> Vec<ModelSummary> {
    if let Ok(backend) = runtime.backend.try_lock() {
        let models = backend.models();
        drop(backend);
        runtime.shared.state.lock().await.models = Some(models.clone());
        return models;
    }
    let cached = runtime.shared.state.lock().await.models.clone();
    match cached {
        Some(models) => models,
        None => {
            let backend = runtime.backend.lock().await;
            let models = backend.models();
            drop(backend);
            runtime.shared.state.lock().await.models = Some(models.clone());
            models
        }
    }
}

pub(super) async fn model_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ModelListParams = parse_params_or_default(request)?;
    let models = if let Some(session_id) = &params.session_id {
        let runtime = load_or_get(state, session_id).await?;
        cached_models(&runtime).await
    } else if let Some(source) = &state.config.models {
        source()
    } else {
        let runtime = {
            let sessions = state.ownership.lock_owners().await;
            sessions.values().next().cloned()
        };
        match runtime {
            Some(runtime) => cached_models(&runtime).await,
            None => Vec::new(),
        }
    };
    to_value(ModelListResult { models })
}

pub(super) async fn session_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionListParams = parse_params_or_default(request)?;
    let store = resolve_store(state).await?;
    let decorator = state.config.session_list_decorator.clone();
    let raw_entries =
        tokio::task::spawn_blocking(move || -> Result<Vec<SessionListEntry>, RpcError> {
            let summaries = store.list().map_err(map_store_error)?;
            let mut entries = Vec::with_capacity(summaries.len());
            for summary in summaries {
                // Skip entries that are corrupt, truncated, or deleted between
                // listing and loading so one bad file never aborts the whole list.
                let Ok(session) = store.load(&summary.id) else {
                    continue;
                };
                let mut entry = SessionListEntry {
                    session_id: summary.id,
                    name: latest_session_name(&session),
                    leaf: summary.leaf,
                    entry_count: summary.entry_count,
                    message_count: summary.message_count,
                    updated_at: summary.updated_at,
                    model: latest_session_model(&session),
                    last_user_message: latest_user_message_preview(&session, 120),
                    status: Some("idle".to_string()),
                    resumable: has_abandoned_invocation(&session),
                    relationship: None,
                    subsession: None,
                };
                if let Some(decorator) = &decorator {
                    decorator(&session, &mut entry);
                }
                entries.push(entry);
            }
            Ok(entries)
        })
        .await
        .map_err(|error| {
            RpcError::internal_error(format!("session list task failed: {error}"))
        })??;
    let live_subsessions = collect_live_subsessions(state).await;
    // Clone live runtime handles and release the owners lock before locking
    // individual runtime states to preserve lock order.
    let live_runtimes: Vec<(String, Arc<SessionRuntime>)> = {
        let owners = state.ownership.lock_owners().await;
        owners
            .iter()
            .map(|(id, runtime)| (id.clone(), runtime.clone()))
            .collect()
    };
    let mut live_statuses = std::collections::HashMap::with_capacity(live_runtimes.len());
    for (session_id, runtime) in live_runtimes {
        let status = if runtime.shared.is_killed() {
            loom_protocol::SessionStatus::Killed
        } else {
            let is_running = runtime.shared.state.lock().await.active.is_some();
            if is_running {
                loom_protocol::SessionStatus::Running
            } else if runtime.shared.pause_reason().is_some() {
                loom_protocol::SessionStatus::Paused
            } else {
                loom_protocol::SessionStatus::Idle
            }
        };
        live_statuses.insert(session_id, status);
    }
    let mut sessions = Vec::with_capacity(raw_entries.len());
    for mut entry in raw_entries {
        let abandoned = entry.resumable;
        if let Some(desc) = live_subsessions.get(&entry.session_id) {
            entry.subsession = Some(desc.clone());
            if entry.relationship.is_none() && !desc.parent_session_id.is_empty() {
                entry.relationship = Some(loom_protocol::results::SessionRelationship {
                    parent_session_id: Some(desc.parent_session_id.clone()),
                    kind: Some("subsession".to_string()),
                });
            }
            if desc.model.is_some() {
                entry.model = desc.model.clone();
            }
        }
        if let Some(&status) = live_statuses.get(&entry.session_id) {
            entry.status = serde_json::to_value(status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string));
            entry.resumable = is_resumable_state(status, entry.subsession.as_ref(), abandoned);
        } else if let Some(desc) = entry.subsession.as_ref() {
            entry.status = serde_json::to_value(desc.state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string));
            entry.resumable =
                is_resumable_state(loom_protocol::SessionStatus::Idle, Some(desc), abandoned);
        }
        if let Some(live_decorator) = &state.config.live_session_decorator {
            live_decorator(&mut entry);
        }
        let parent_id = entry
            .relationship
            .as_ref()
            .and_then(|rel| rel.parent_session_id.as_deref())
            .or_else(|| {
                entry
                    .subsession
                    .as_ref()
                    .map(|sub| sub.parent_session_id.as_str())
            });
        if let Some(target_parent) = params.parent_session_id.as_deref() {
            if parent_id != Some(target_parent) {
                continue;
            }
        } else if params.include_children == Some(false) && parent_id.is_some() {
            continue;
        }
        sessions.push(entry);
    }
    sessions.sort_by(|a, b| match (a.updated_at, b.updated_at) {
        (Some(left), Some(right)) => right
            .cmp(&left)
            .then_with(|| a.session_id.cmp(&b.session_id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.session_id.cmp(&b.session_id),
    });
    to_value(SessionListResult { sessions })
}

pub(super) async fn session_set_model(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetModelParams = parse_params(request)?;
    if params.model.trim().is_empty() {
        return Err(RpcError::invalid_params("model must not be empty"));
    }
    let explicit_provider = match params.provider.as_deref() {
        Some(provider) => {
            let trimmed = provider.trim();
            if trimmed.is_empty() {
                return Err(RpcError::invalid_params("provider must not be empty"));
            }
            Some(trimmed)
        }
        None => None,
    };
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_not_killed(&runtime)?;
    let (is_running, is_paused) = {
        let state = runtime.shared.state.lock().await;
        (
            state.active.is_some(),
            runtime.shared.pause_reason().is_some(),
        )
    };
    if is_running || is_paused {
        if let Some(handle) = runtime.shared.model_switch_handle() {
            let outcome = handle
                .request_model_switch_with_provider(&params.model, explicit_provider)
                .map_err(map_backend_error)?;
            let (effective_model, effective_provider) = match outcome {
                crate::backend::ModelSwitchOutcome::Applied {
                    model,
                    provider,
                    woke_paused,
                } => {
                    if woke_paused {
                        runtime.shared.set_pause_reason(None);
                    }
                    (model, provider)
                }
                crate::backend::ModelSwitchOutcome::Queued { model, provider } => (model, provider),
            };
            {
                let mut runtime_state = runtime.shared.state.lock().await;
                runtime_state.model = Some(effective_model.clone());
                runtime_state.provider = effective_provider.clone();
                let mut info = runtime_state.info.clone();
                info.model = Some(effective_model.clone());
                info.provider = effective_provider.clone();
                runtime
                    .shared
                    .update_info_locked(&mut runtime_state, info)
                    .await;
            }
            return to_value(SessionSetModelResult {
                session_id: runtime.shared.session_id.clone(),
                model: effective_model,
                provider: effective_provider,
            });
        }
        if is_running {
            return Err(RpcError::invalid_state(
                "cannot change model while a turn is running",
            ));
        }
    }
    ensure_idle(&runtime, "cannot change model while a turn is running").await?;
    let mut backend = runtime.backend.lock().await;
    ensure_not_killed_locked(&runtime, backend.as_ref())?;
    ensure_idle(&runtime, "cannot change model while a turn is running").await?;
    backend
        .set_model_with_provider(&params.model, explicit_provider)
        .await
        .map_err(map_backend_error)?;
    runtime.shared.sync_from_backend(backend.as_ref());
    let backend_info = backend.session_info();
    let backend_model = backend.model();
    let backend_provider = backend.provider();
    let context_window = backend.context_window();
    let context_usage = backend.context_usage();
    let extension_updates = backend.take_extension_state_updates();
    let content_updates = backend.take_extension_content_updates();
    let ui_updates = backend.take_ui_descriptor_updates();
    drop(backend);
    emit_control_updates(&runtime, extension_updates, content_updates, ui_updates).await;
    let effective_model = backend_info
        .model
        .clone()
        .or(backend_model)
        .unwrap_or_else(|| params.model.clone());
    let effective_provider = backend_info.provider.clone().or(backend_provider);
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        runtime_state.model = Some(effective_model.clone());
        runtime_state.provider = effective_provider.clone();
        runtime_state.context_window = context_window;
        let mut info = runtime_state.info.clone();
        info.model = Some(effective_model.clone());
        info.provider = effective_provider.clone();
        apply_context_info(&mut info, context_window, context_usage);
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
    }
    to_value(SessionSetModelResult {
        session_id: runtime.shared.session_id.clone(),
        model: effective_model,
        provider: effective_provider,
    })
}

pub(super) async fn session_set_permission_mode(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetPermissionModeParams = parse_params(request)?;
    let target_mode = if let Some(desc) = state
        .config
        .capabilities
        .resolve_permission_mode(&params.mode)
    {
        if !state.config.capabilities.permission_modes.is_empty()
            && !state.config.capabilities.allows_permission_mode(&desc.id)
        {
            return Err(RpcError::invalid_params(format!(
                "unknown permission mode: {}",
                params.mode
            )));
        }
        if let Some(disabled) = &desc.disabled_reason {
            return Err(RpcError::invalid_params(format!(
                "permission mode `{}` is disabled: {disabled}",
                desc.id
            )));
        }
        desc.id.clone()
    } else if state
        .config
        .capabilities
        .allows_permission_mode(&params.mode)
    {
        params.mode.trim().to_string()
    } else {
        return Err(RpcError::invalid_params(format!(
            "unknown permission mode: {}",
            params.mode
        )));
    };
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_not_killed(&runtime)?;
    // Prefer the lock-free mid-turn handle so mode switches succeed while a
    // turn or approval holds the backend lock.
    let effective_mode = if let Some(handle) = runtime.shared.permission_mode_switch_handle() {
        let _mode_guard = runtime.shared.permission_mode_switch_lock.lock().await;
        let effective = handle
            .set_permission_mode(&target_mode)
            .map_err(map_backend_error)?;
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.permission_mode = Some(effective.clone());
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
        effective
    } else {
        let mut backend = runtime.backend.lock().await;
        ensure_not_killed_locked(&runtime, backend.as_ref())?;
        backend
            .set_permission_mode(&target_mode)
            .await
            .map_err(map_backend_error)?;
        let effective = backend
            .session_info()
            .permission_mode
            .unwrap_or_else(|| target_mode.clone());
        let extension_updates = backend.take_extension_state_updates();
        let content_updates = backend.take_extension_content_updates();
        let ui_updates = backend.take_ui_descriptor_updates();
        drop(backend);
        emit_control_updates(&runtime, extension_updates, content_updates, ui_updates).await;
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.permission_mode = Some(effective.clone());
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
        effective
    };
    to_value(SessionSetPermissionModeResult {
        session_id: runtime.shared.session_id.clone(),
        mode: effective_mode,
    })
}

pub(super) async fn session_set_thinking(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetThinkingParams = parse_params(request)?;
    let level = params.level.trim().to_string();
    if level.is_empty() {
        return Err(RpcError::invalid_params("thinking level must not be empty"));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_not_killed(&runtime)?;
    ensure_idle(
        &runtime,
        "cannot change thinking level while a turn is running",
    )
    .await?;
    let mut backend = runtime.backend.lock().await;
    ensure_not_killed_locked(&runtime, backend.as_ref())?;
    ensure_idle(
        &runtime,
        "cannot change thinking level while a turn is running",
    )
    .await?;
    backend
        .set_thinking_level(&level)
        .await
        .map_err(map_backend_error)?;
    let effective = backend
        .session_info()
        .thinking_level
        .unwrap_or_else(|| level.clone());
    let extension_updates = backend.take_extension_state_updates();
    let content_updates = backend.take_extension_content_updates();
    let ui_updates = backend.take_ui_descriptor_updates();
    drop(backend);
    emit_control_updates(&runtime, extension_updates, content_updates, ui_updates).await;
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.thinking_level = Some(effective.clone());
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
    }
    to_value(SessionSetThinkingResult {
        session_id: runtime.shared.session_id.clone(),
        thinking_level: effective,
    })
}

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

pub(super) async fn session_tree(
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
pub(super) async fn session_history(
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

pub(super) async fn session_switch_leaf(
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
        let summary = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RpcError::invalid_state("switch leaf cancelled"));
            }
            res = backend.switch_leaf(&params.entry_id, params.summarize) => {
                res.map_err(map_backend_error)?
            }
        };
        let info = backend.session_info();
        let context_window = backend.context_window();
        let context_usage = backend.context_usage();
        let extension_updates = backend.take_extension_state_updates();
        let content_updates = backend.take_extension_content_updates();
        let ui_updates = backend.take_ui_descriptor_updates();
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

pub(super) async fn session_fork(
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
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(RpcError::invalid_state("fork cancelled"));
            }
            res = backend.fork_with_profile(params.from_entry_id, params.profile) => {
                res.map_err(map_backend_error)?;
            }
        }
        let info = backend.session_info();
        let context_window = backend.context_window();
        let context_usage = backend.context_usage();
        let extension_updates = backend.take_extension_state_updates();
        let content_updates = backend.take_extension_content_updates();
        let ui_updates = backend.take_ui_descriptor_updates();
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

pub(super) async fn session_set_name(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetNameParams = parse_params(request)?;
    if params.name.trim().is_empty() {
        return Err(RpcError::invalid_params("name must not be empty"));
    }
    let append_name = |store: Arc<dyn SessionStore>| -> Result<(), RpcError> {
        store.load(&params.session_id).map_err(map_store_error)?;
        store
            .append(
                &params.session_id,
                EntryKind::Custom {
                    data: json!({"name": params.name}),
                    namespace: Some(NAME_NAMESPACE.to_string()),
                },
            )
            .map_err(map_store_error)?;
        Ok(())
    };
    if let Some(runtime) = get_registered(state, &params.session_id).await {
        if let Some(key) = params.client_request_id.as_deref() {
            let runtime_state = runtime.shared.state.lock().await;
            if let Some(cached) = runtime_state.idempotency.get(key) {
                return Ok(cached);
            }
        }
        crate::ownership::check_expected_revision(
            runtime.shared.store.as_ref(),
            &params.session_id,
            params.expected_revision,
        )?;
        ensure_idle(&runtime, "cannot rename session while a turn is running").await?;
        let _backend = runtime.backend.lock().await;
        ensure_idle(&runtime, "cannot rename session while a turn is running").await?;
        append_name(runtime.shared.store.clone())?;
        drop(_backend);
        let value = to_value(SessionSetNameResult {
            session_id: params.session_id,
            name: params.name.clone(),
        })?;
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.name = Some(params.name);
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
        if let Some(key) = params.client_request_id {
            runtime_state.idempotency.insert(key, value.clone());
        }
        return Ok(value);
    } else {
        let store = resolve_store_for(state, &params.session_id).await?;
        crate::ownership::check_expected_revision(
            store.as_ref(),
            &params.session_id,
            params.expected_revision,
        )?;
        append_name(store)?;
    }
    to_value(SessionSetNameResult {
        session_id: params.session_id,
        name: params.name,
    })
}

pub(super) async fn session_delete(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionDeleteParams = parse_params(request)?;
    let (store, runtime, task) = {
        let mut sessions = state.ownership.lock_owners().await;
        let store = if let Some(runtime) = sessions.get(&params.session_id) {
            runtime.shared.store.clone()
        } else if let Some(store) = &state.config.store {
            store.clone()
        } else if let Some(runtime) = sessions.values().next() {
            runtime.shared.store.clone()
        } else {
            return Err(RpcError::invalid_state("no session store configured"));
        };
        crate::ownership::check_expected_revision(
            store.as_ref(),
            &params.session_id,
            params.expected_revision,
        )?;
        let runtime = sessions.remove(&params.session_id);
        let task = match &runtime {
            Some(runtime) => {
                // Mark deletion under the runtime state lock so a prompt that
                // checked the flag while holding that lock either finishes
                // activating its turn or rejects; the flag cannot flip between
                // the check and activation.
                let mut runtime_state = runtime.shared.state.lock().await;
                runtime.shared.mark_deleting();
                runtime_state.follow_ups.clear();
                if let Some(compact_cancel) = runtime_state.compact_cancel.as_ref() {
                    compact_cancel.cancel();
                }
                if let Some(command_cancel) = runtime_state.command_cancel.as_ref() {
                    command_cancel.cancel();
                }
                if let Some(branch_op_cancel) = runtime_state.branch_op_cancel.as_ref() {
                    branch_op_cancel.cancel();
                }
                let task = match runtime_state.active.take() {
                    Some(active) => {
                        active.cancel.cancel();
                        active.task
                    }
                    None => None,
                };
                runtime.shared.sync_user_input_pending(&runtime_state);
                task
            }
            None => None,
        };
        // Tombstone the id while deletion is in flight so `load_or_get` cannot
        // recreate a runtime between removing it and deleting its storage.
        state
            .ownership
            .mark_deleting(params.session_id.clone())
            .await;
        (store, runtime, task)
    };
    if let Some(ui) = runtime
        .as_ref()
        .and_then(|runtime| runtime.extension_ui.as_ref())
    {
        ui.close_session(&params.session_id, "session_deleted")
            .await;
    }
    {
        let mut uploads = state.uploads.lock().await;
        crate::attachments::remove_session_uploads(&mut uploads, &params.session_id);
    }
    state
        .ownership
        .remove_session_attachments(&params.session_id);
    if let Some(runtime) = runtime {
        // Resolve pending interactions while suppression is still off and
        // subscribers are still attached so `interaction_resolved` reaches
        // clients and the turn unblocks cleanly.
        let _ = crate::broker::resolve_all_pending(&runtime.shared, "cancelled").await;
        // Wait for the turn task (bounded) so no in-flight store append can
        // recreate the session file after deletion; abort if it does not stop.
        if let Some(mut task) = task {
            let timeout = std::time::Duration::from_secs(1);
            if tokio::time::timeout(timeout, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        runtime.shared.mark_deleted();
        runtime.shared.close_journal();
        let mut backend = runtime.backend.lock().await;
        backend.shutdown().await;
    }
    state.ownership.clear_subscribers(&params.session_id);
    state.subscriptions.lock().await.remove(&params.session_id);
    let delete_result = store.delete(&params.session_id);
    if delete_result.is_ok()
        && let Some(dir) = &state.config.journal_dir
    {
        crate::journal::remove_files(dir, &params.session_id);
    }
    state.ownership.clear_deleting(&params.session_id).await;
    match delete_result {
        Ok(()) => {}
        Err(error) if is_session_not_found(&error) => {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        Err(error) => return Err(map_store_error(error)),
    }
    to_value(SessionDeleteResult {
        session_id: params.session_id,
        deleted: true,
    })
}
