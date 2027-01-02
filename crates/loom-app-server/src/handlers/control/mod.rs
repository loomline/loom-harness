mod branch_and_tree;
mod model_and_mode;

use std::sync::Arc;

use loom_core::CommitSeq;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    MAX_SESSION_LIST_QUERY_BYTES, ModelListParams, SessionDeleteParams, SessionListParams,
    SessionSetNameParams,
};
use loom_protocol::results::{
    ModelListResult, ModelSummary, SessionDeleteResult, SessionListEntry, SessionListResult,
    SessionSetNameResult,
};
use loom_session::{DurabilityLevel, EntryKind, SESSION_METADATA_NAMESPACE, SessionStore};
use serde_json::Value;

use super::session::{get_registered, load_or_get};
use super::subsession::{
    collect_live_subsessions, ensure_cold_mutable, ensure_mutable, ensure_mutable_locked,
};
use super::{parse_params, parse_params_or_default, to_value};
use crate::error::{is_session_not_found, map_loom_error, map_store_error};
use crate::runtime::{
    SessionRuntime, emit_extension_content_updates_locked, emit_extension_state_updates_locked,
    emit_ui_descriptor_updates_locked, has_abandoned_invocation, is_resumable_state,
    latest_session_model, latest_session_name, latest_user_message_preview,
};
use crate::server::ConnectionState;

pub(in crate::handlers) use branch_and_tree::{
    session_fork, session_history, session_set_label, session_switch_leaf, session_tree,
};
pub(in crate::handlers) use model_and_mode::{
    session_set_model, session_set_permission_mode, session_set_thinking,
};

/// Metadata key for the session display name within `SESSION_METADATA_NAMESPACE`.
const SESSION_NAME_KEY: &str = "name";
/// Maximum session display name length matching `loom_session::metadata`.
const MAX_SESSION_NAME_CHARS: usize = 256;
/// Hard cap on total message text bytes scanned across one `session/list` call.
const MAX_SESSION_LIST_SCAN_BYTES: usize = 2 * 1024 * 1024;

fn normalize_session_name(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_SESSION_NAME_CHARS {
        return Err(RpcError::invalid_params(format!(
            "invalid session name: must be 1..={MAX_SESSION_NAME_CHARS} non-blank characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn commit_session_name(
    store: &dyn SessionStore,
    session_id: &str,
    name: &str,
    expected_revision: Option<CommitSeq>,
) -> Result<(), RpcError> {
    store.load(session_id).map_err(map_store_error)?;
    store
        .commit_batch(
            session_id,
            None,
            "",
            vec![EntryKind::SessionMetadata {
                namespace: SESSION_METADATA_NAMESPACE.to_string(),
                key: SESSION_NAME_KEY.to_string(),
                value: Value::String(name.to_string()),
            }],
            None,
            expected_revision,
            DurabilityLevel::Process,
        )
        .map_err(|error| map_loom_error(error, error_codes::STORAGE_ERROR))?;
    Ok(())
}

pub(super) fn map_backend_error(error: loom_core::LoomError) -> RpcError {
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

/// Refuses control mutations while a turn is running or manual compaction is
/// in progress so backend state never changes mid-turn or mid-compaction.
pub(in crate::handlers) async fn ensure_idle(
    runtime: &Arc<SessionRuntime>,
    message: &str,
) -> Result<(), RpcError> {
    let state = runtime.shared.state.lock().await;
    if state.active.is_some()
        || state.compacting
        || state.command_cancel.is_some()
        || state.branch_op_cancel.is_some()
    {
        return Err(RpcError::invalid_state(message));
    }
    Ok(())
}

pub(super) struct BranchOpCancelGuard {
    shared: Arc<crate::runtime::RuntimeShared>,
    pub(super) token: loom_core::CancellationToken,
    cleared: bool,
}

impl BranchOpCancelGuard {
    pub(super) async fn begin(
        runtime: &Arc<SessionRuntime>,
        busy_message: &str,
    ) -> Result<Self, RpcError> {
        let token = loom_core::CancellationToken::new();
        let mut state = runtime.shared.state.lock().await;
        if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
            return Err(RpcError::session_not_found(&runtime.shared.session_id));
        }
        if state.active.is_some()
            || state.compacting
            || state.command_cancel.is_some()
            || state.branch_op_cancel.is_some()
        {
            return Err(RpcError::invalid_state(busy_message));
        }
        state.branch_op_cancel = Some(token.clone());
        Ok(Self {
            shared: Arc::clone(&runtime.shared),
            token,
            cleared: false,
        })
    }

    pub(super) async fn clear(mut self) {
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

pub(super) async fn emit_control_updates(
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
pub(in crate::handlers) async fn resolve_store(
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
pub(in crate::handlers) async fn resolve_store_for(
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
        let models = backend
            .control_facet()
            .map_or_else(Vec::new, |facet| facet.models());
        drop(backend);
        runtime.shared.state.lock().await.models = Some(models.clone());
        return models;
    }
    let cached = runtime.shared.state.lock().await.models.clone();
    match cached {
        Some(models) => models,
        None => {
            let backend = runtime.backend.lock().await;
            let models = backend
                .control_facet()
                .map_or_else(Vec::new, |facet| facet.models());
            drop(backend);
            runtime.shared.state.lock().await.models = Some(models.clone());
            models
        }
    }
}

pub(in crate::handlers) async fn model_list(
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

fn session_entries_match_query(
    session: &loom_session::Session,
    needle: &str,
    remaining_budget: &mut usize,
) -> bool {
    if *remaining_budget == 0 {
        return false;
    }
    let Ok(path) = session.current_path() else {
        return false;
    };
    for entry in path {
        let EntryKind::Message { message } = &entry.kind else {
            continue;
        };
        for block in &message.content {
            let loom_core::ContentBlock::Text { text } = block else {
                continue;
            };
            if *remaining_budget == 0 {
                return false;
            }
            let mut end = (*remaining_budget).min(text.len());
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            let slice = &text[..end];
            *remaining_budget = remaining_budget.saturating_sub(slice.len());
            if slice.to_lowercase().contains(needle) {
                return true;
            }
        }
    }
    false
}

fn entry_matches_query(entry: &SessionListEntry, needle: &str) -> bool {
    entry.session_id.to_lowercase().contains(needle)
        || entry
            .name
            .as_deref()
            .is_some_and(|name| name.to_lowercase().contains(needle))
        || entry
            .last_user_message
            .as_deref()
            .is_some_and(|msg| msg.to_lowercase().contains(needle))
        || entry
            .model
            .as_deref()
            .is_some_and(|model| model.to_lowercase().contains(needle))
}

pub(in crate::handlers) async fn session_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionListParams = parse_params_or_default(request)?;
    if params
        .scope
        .as_deref()
        .is_some_and(|scope| !scope.trim().is_empty())
    {
        return Err(RpcError::invalid_params(
            "session/list scope filtering is not supported by this server",
        ));
    }
    let sort_by_name = match params.sort.as_deref() {
        None => false,
        Some(sort) => {
            let normalized = sort.trim();
            if normalized.eq_ignore_ascii_case("recent") {
                false
            } else if normalized.eq_ignore_ascii_case("name") {
                true
            } else {
                return Err(RpcError::invalid_params(format!(
                    "invalid session/list sort `{sort}`: expected `recent` or `name`"
                )));
            }
        }
    };
    if let Some(query) = params.query.as_deref()
        && query.len() > MAX_SESSION_LIST_QUERY_BYTES
    {
        return Err(RpcError::invalid_params(format!(
            "session/list query exceeds {MAX_SESSION_LIST_QUERY_BYTES} bytes"
        )));
    }
    let query_needle = params
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);
    let store = resolve_store(state).await?;
    let decorator = state.config.session_list_decorator.clone();
    let live_decorator = state.config.live_session_decorator.clone();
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
    let parent_session_id = params.parent_session_id;
    let include_children = params.include_children;
    let named_only = params.named_only;
    let mut sessions =
        tokio::task::spawn_blocking(move || -> Result<Vec<SessionListEntry>, RpcError> {
            let summaries = store.list().map_err(map_store_error)?;
            let mut entries = Vec::with_capacity(summaries.len());
            let mut remaining_scan_budget = MAX_SESSION_LIST_SCAN_BYTES;
            for summary in summaries {
                // Skip entries that are corrupt, truncated, or deleted between
                // listing and loading so one bad file never aborts the whole list.
                let Ok(session) = store.load(&summary.id) else {
                    continue;
                };
                let abandoned = has_abandoned_invocation(&session);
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
                    resumable: abandoned,
                    relationship: None,
                    subsession: None,
                };
                if let Some(decorator) = &decorator {
                    decorator(&session, &mut entry);
                }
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
                    entry.resumable =
                        is_resumable_state(status, entry.subsession.as_ref(), abandoned);
                } else if let Some(desc) = entry.subsession.as_ref() {
                    entry.status = serde_json::to_value(desc.state)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string));
                    let mapped_status =
                        super::subsession::session_status_for_subsession(desc.state);
                    entry.resumable = is_resumable_state(mapped_status, Some(desc), abandoned);
                }
                if let Some(live_decorator) = &live_decorator {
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
                if let Some(target_parent) = parent_session_id.as_deref() {
                    if parent_id != Some(target_parent) {
                        continue;
                    }
                } else if include_children == Some(false) && parent_id.is_some() {
                    continue;
                }
                if named_only
                    && entry
                        .name
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    continue;
                }
                if let Some(needle) = query_needle.as_deref()
                    && !entry_matches_query(&entry, needle)
                    && !session_entries_match_query(&session, needle, &mut remaining_scan_budget)
                {
                    continue;
                }
                entries.push(entry);
            }
            Ok(entries)
        })
        .await
        .map_err(|error| {
            RpcError::internal_error(format!("session list task failed: {error}"))
        })??;
    let compare_recent =
        |a: &SessionListEntry, b: &SessionListEntry| match (a.updated_at, b.updated_at) {
            (Some(left), Some(right)) => right
                .cmp(&left)
                .then_with(|| a.session_id.cmp(&b.session_id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.session_id.cmp(&b.session_id),
        };
    if sort_by_name {
        sessions.sort_by(|a, b| {
            let a_name = a
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_lowercase);
            let b_name = b
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_lowercase);
            match (a_name, b_name) {
                (Some(left), Some(right)) => left.cmp(&right).then_with(|| compare_recent(a, b)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => compare_recent(a, b),
            }
        });
    } else {
        sessions.sort_by(compare_recent);
    }
    to_value(SessionListResult { sessions })
}

pub(in crate::handlers) async fn session_set_name(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetNameParams = parse_params(request)?;
    let name = normalize_session_name(&params.name)?;
    if let Some(key) = params.client_request_id.as_deref()
        && let Some(cached) =
            state
                .ownership
                .get_idempotent(methods::SESSION_SET_NAME, &params.session_id, key)
    {
        return Ok(cached);
    }
    if let Some(runtime) = get_registered(state, &params.session_id).await {
        ensure_mutable(&runtime)?;
        if runtime.shared.is_deleting() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        if let Some(key) = params.client_request_id.as_deref() {
            let runtime_state = runtime.shared.state.lock().await;
            if let Some(cached) = runtime_state
                .idempotency
                .get(methods::SESSION_SET_NAME, key)
            {
                return Ok(cached);
            }
        }
        crate::ownership::check_expected_revision(
            runtime.shared.store.as_ref(),
            &params.session_id,
            params.expected_revision,
        )?;
        ensure_idle(&runtime, "cannot rename session while a turn is running").await?;
        let backend = runtime.backend.lock().await;
        ensure_mutable_locked(&runtime, backend.as_ref())?;
        if runtime.shared.is_deleting() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        if let Some(key) = params.client_request_id.as_deref() {
            if let Some(cached) =
                state
                    .ownership
                    .get_idempotent(methods::SESSION_SET_NAME, &params.session_id, key)
            {
                return Ok(cached);
            }
            let runtime_state = runtime.shared.state.lock().await;
            if let Some(cached) = runtime_state
                .idempotency
                .get(methods::SESSION_SET_NAME, key)
            {
                return Ok(cached);
            }
        }
        ensure_idle(&runtime, "cannot rename session while a turn is running").await?;
        commit_session_name(
            runtime.shared.store.as_ref(),
            &params.session_id,
            &name,
            params.expected_revision,
        )?;
        drop(backend);
        let value = to_value(SessionSetNameResult {
            session_id: params.session_id.clone(),
            name: name.clone(),
        })?;
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.name = Some(name);
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
        if let Some(key) = params.client_request_id {
            runtime_state
                .idempotency
                .insert(methods::SESSION_SET_NAME, key.clone(), value.clone());
            state.ownership.insert_idempotent(
                methods::SESSION_SET_NAME,
                &params.session_id,
                key,
                value.clone(),
            );
        }
        return Ok(value);
    }
    if state.ownership.is_deleting(&params.session_id).await {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    ensure_cold_mutable(state, &params.session_id).await?;
    let store = resolve_store_for(state, &params.session_id).await?;
    crate::ownership::check_expected_revision(
        store.as_ref(),
        &params.session_id,
        params.expected_revision,
    )?;
    commit_session_name(
        store.as_ref(),
        &params.session_id,
        &name,
        params.expected_revision,
    )?;
    let value = to_value(SessionSetNameResult {
        session_id: params.session_id.clone(),
        name,
    })?;
    if let Some(key) = params.client_request_id {
        state.ownership.insert_idempotent(
            methods::SESSION_SET_NAME,
            &params.session_id,
            key,
            value.clone(),
        );
    }
    Ok(value)
}

pub(in crate::handlers) async fn session_delete(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionDeleteParams = parse_params(request)?;
    loop {
        let mut idem_guard = None;
        let (store, runtime, task, delete_guard) = {
            let mut sessions = state.ownership.lock_owners().await;
            if let Some(key) = params.client_request_id.clone() {
                match state.ownership.claim_idempotent(
                    methods::SESSION_DELETE,
                    &params.session_id,
                    key,
                ) {
                    crate::ownership::ServerIdempotencyClaim::Cached(cached) => return Ok(cached),
                    crate::ownership::ServerIdempotencyClaim::Wait(rx) => {
                        drop(sessions);
                        match crate::ownership::wait_server_idempotent(rx).await {
                            Some(result) => return result,
                            None => continue,
                        }
                    }
                    crate::ownership::ServerIdempotencyClaim::Leader(guard) => {
                        idem_guard = Some(guard);
                    }
                }
            }
            let store = if let Some(runtime) = sessions.get(&params.session_id) {
                runtime.shared.store.clone()
            } else if let Some(store) = &state.config.store {
                store.clone()
            } else if let Some(runtime) = sessions.values().next() {
                runtime.shared.store.clone()
            } else {
                let err = RpcError::invalid_state("no session store configured");
                if let Some(guard) = idem_guard {
                    guard.complete_err(err.clone());
                }
                return Err(err);
            };
            let Some(delete_guard) = state
                .ownership
                .try_claim_deleting(params.session_id.clone())
                .await
            else {
                let err = RpcError::session_not_found(&params.session_id);
                if let Some(guard) = idem_guard {
                    guard.complete_err(err.clone());
                }
                return Err(err);
            };
            if let Err(err) = crate::ownership::check_expected_revision(
                store.as_ref(),
                &params.session_id,
                params.expected_revision,
            ) {
                delete_guard.clear().await;
                if let Some(guard) = idem_guard {
                    guard.complete_err(err.clone());
                }
                return Err(err);
            }
            let runtime = sessions.remove(&params.session_id);
            let task = match &runtime {
                Some(runtime) => {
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
            (store, runtime, task, delete_guard)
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
            let _ = crate::broker::resolve_all_pending(&runtime.shared, "cancelled").await;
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
        delete_guard.clear().await;
        match delete_result {
            Ok(()) => {}
            Err(error) if is_session_not_found(&error) => {
                let err = RpcError::session_not_found(&params.session_id);
                if let Some(guard) = idem_guard {
                    guard.complete_err(err.clone());
                }
                return Err(err);
            }
            Err(error) => {
                let err = map_store_error(error);
                if let Some(guard) = idem_guard {
                    guard.complete_err(err.clone());
                }
                return Err(err);
            }
        }
        let value = match to_value(SessionDeleteResult {
            session_id: params.session_id.clone(),
            deleted: true,
        }) {
            Ok(value) => value,
            Err(err) => {
                if let Some(guard) = idem_guard {
                    guard.complete_err(err.clone());
                }
                return Err(err);
            }
        };
        if let Some(guard) = idem_guard {
            guard.complete_ok(value.clone());
        }
        return Ok(value);
    }
}

#[cfg(test)]
mod control_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use loom_artifacts::FileBlobStore;
    use loom_core::{ErrorKind, LoomError, Message};
    use loom_session::FileSessionStore;
    use serde_json::json;

    #[tokio::test]
    async fn session_list_applies_named_only_query_and_sort() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));

        let s_zeta = store.create().unwrap().id;
        loom_session::set_session_name(store.as_ref(), &s_zeta, "Zeta").unwrap();
        store
            .append(
                &s_zeta,
                EntryKind::Message {
                    message: Message::user("deep unique token xyzzy"),
                },
            )
            .unwrap();

        let s_alpha = store.create().unwrap().id;
        loom_session::set_session_name(store.as_ref(), &s_alpha, "Alpha").unwrap();

        let s_unnamed = store.create().unwrap().id;
        store
            .append(
                &s_unnamed,
                EntryKind::Message {
                    message: Message::user("just chatting"),
                },
            )
            .unwrap();

        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store);
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound));

        // named_only + sort by name
        let named_val = session_list(
            &state,
            &Request::new(1, methods::SESSION_LIST).with_params(json!({
                "named_only": true,
                "sort": "name"
            })),
        )
        .await
        .unwrap();
        let named: SessionListResult = serde_json::from_value(named_val).unwrap();
        let ids: Vec<&str> = named
            .sessions
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect();
        assert_eq!(ids, vec![s_alpha.as_str(), s_zeta.as_str()]);

        // query matches entry message text case-insensitively
        let queried_val = session_list(
            &state,
            &Request::new(2, methods::SESSION_LIST).with_params(json!({
                "query": "XYZZY"
            })),
        )
        .await
        .unwrap();
        let queried: SessionListResult = serde_json::from_value(queried_val).unwrap();
        assert_eq!(queried.sessions.len(), 1);
        assert_eq!(queried.sessions[0].session_id, s_zeta);
    }

    #[tokio::test]
    async fn session_list_rejects_unsupported_scope_invalid_sort_and_oversized_query() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store);
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound));

        let scope_err = session_list(
            &state,
            &Request::new(1, methods::SESSION_LIST).with_params(json!({ "scope": "workspace" })),
        )
        .await
        .expect_err("unsupported scope must fail closed");
        assert_eq!(scope_err.code, error_codes::INVALID_PARAMS);

        let sort_err = session_list(
            &state,
            &Request::new(2, methods::SESSION_LIST).with_params(json!({ "sort": "size" })),
        )
        .await
        .expect_err("invalid sort must fail closed");
        assert_eq!(sort_err.code, error_codes::INVALID_PARAMS);

        let oversized = "x".repeat(MAX_SESSION_LIST_QUERY_BYTES + 1);
        let query_err = session_list(
            &state,
            &Request::new(3, methods::SESSION_LIST).with_params(json!({ "query": oversized })),
        )
        .await
        .expect_err("oversized query must fail closed");
        assert_eq!(query_err.code, error_codes::INVALID_PARAMS);

        // Explicit `recent` sort succeeds.
        session_list(
            &state,
            &Request::new(4, methods::SESSION_LIST).with_params(json!({ "sort": " Recent " })),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn session_list_query_excludes_thinking_custom_metadata_and_off_branch_text() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let sid = store.create().unwrap().id;
        let root = store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::user("visible anchor"),
                },
            )
            .unwrap();
        let _off_branch = store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::user("secret_off_branch_token"),
                },
            )
            .unwrap();
        store.set_leaf(&sid, &root.id).unwrap();
        store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::assistant(vec![loom_core::ContentBlock::thinking(
                        "secret_thinking_token",
                    )]),
                },
            )
            .unwrap();
        store
            .append(
                &sid,
                EntryKind::Custom {
                    data: json!({ "payload": "secret_custom_token" }),
                    namespace: Some("plugin".to_string()),
                },
            )
            .unwrap();
        store
            .append(
                &sid,
                EntryKind::SessionMetadata {
                    namespace: "ext".to_string(),
                    key: "k".to_string(),
                    value: json!({ "note": "secret_metadata_token" }),
                },
            )
            .unwrap();

        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store);
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound));

        for forbidden in [
            "secret_off_branch_token",
            "secret_thinking_token",
            "secret_custom_token",
            "secret_metadata_token",
        ] {
            let val = session_list(
                &state,
                &Request::new(1, methods::SESSION_LIST).with_params(json!({ "query": forbidden })),
            )
            .await
            .unwrap();
            let parsed: SessionListResult = serde_json::from_value(val).unwrap();
            assert!(
                parsed.sessions.is_empty(),
                "session/list query must not match {forbidden}"
            );
        }

        let visible_val = session_list(
            &state,
            &Request::new(2, methods::SESSION_LIST)
                .with_params(json!({ "query": "visible anchor" })),
        )
        .await
        .unwrap();
        let visible: SessionListResult = serde_json::from_value(visible_val).unwrap();
        assert_eq!(visible.sessions.len(), 1);
        assert_eq!(visible.sessions[0].session_id, sid);
    }
}
