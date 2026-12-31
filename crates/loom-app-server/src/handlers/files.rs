use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    ArtifactReadParams, AttachmentAbortParams, AttachmentBeginParams, AttachmentChunkParams,
    AttachmentCommitParams, DEFAULT_FILE_SEARCH_LIMIT, FileSearchCancelParams, FileSearchParams,
    MAX_FILE_SEARCH_LIMIT, MAX_FILE_SEARCH_QUERY_BYTES,
};
use loom_protocol::results::{
    ArtifactReadResult, AttachmentAbortResult, FileSearchCancelResult, FileSearchResult,
};
use serde_json::{Value, json};

use super::{parse_params, to_value};
use crate::error::{internal_error, map_loom_error, storage_error};
use crate::search::{SearchLimits, search_workspace};
use crate::server::{ActiveSearch, ConnectionState};

async fn session_exists(state: &Arc<ConnectionState>, session_id: &str) -> bool {
    if session_id.trim().is_empty() {
        return false;
    }
    let sessions = state.ownership.lock_owners().await;
    if sessions.contains_key(session_id) {
        return true;
    }
    if sessions
        .values()
        .any(|runtime| runtime.shared.store.load(session_id).is_ok())
    {
        return true;
    }
    drop(sessions);
    state
        .config
        .store
        .as_ref()
        .is_some_and(|store| store.load(session_id).is_ok())
}

pub(super) async fn attachment_begin(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentBeginParams = parse_params(request)?;
    if !session_exists(state, &params.session_id).await {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if let Some(runtime) = super::session::get_registered(state, &params.session_id).await {
        super::subsession::ensure_mutable(&runtime)?;
    } else {
        super::subsession::ensure_cold_mutable(state, &params.session_id).await?;
    }
    let mut uploads = state.uploads.lock().await;
    let result = crate::attachments::begin(&mut uploads, &params)?;
    to_value(result)
}

pub(super) async fn attachment_chunk(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentChunkParams = parse_params(request)?;
    let mut uploads = state.uploads.lock().await;
    let result = crate::attachments::chunk(&mut uploads, &params)?;
    to_value(result)
}

pub(super) async fn attachment_commit(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentCommitParams = parse_params(request)?;
    let mut uploads = state.uploads.lock().await;
    let (result, owner_session_id) = crate::attachments::commit(
        &mut uploads,
        state.config.blob_store.as_ref(),
        state.config.attachment_processor.as_ref(),
        &params.upload_id,
    )
    .await?;
    state.ownership.record_attachment_owner(
        result.attachment_ref.artifact_ref.id.clone(),
        result.attachment_ref.sha256.clone(),
        owner_session_id,
    );
    to_value(result)
}

pub(super) async fn attachment_abort(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentAbortParams = parse_params(request)?;
    state.uploads.lock().await.remove(&params.upload_id);
    to_value(AttachmentAbortResult {})
}

pub(super) async fn artifact_read(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ArtifactReadParams = parse_params(request)?;
    // The stored blob length is authoritative; the client-supplied
    // ref.bytes is ignored so spoofed values cannot skew total_bytes or
    // pagination offsets.
    let total_bytes = state
        .config
        .blob_store
        .len(&params.artifact_ref)
        .await
        .map_err(storage_error)?;
    let total_bytes = usize::try_from(total_bytes).unwrap_or(usize::MAX);
    let limit = params.limit.min(state.config.max_artifact_read_bytes);
    let bytes = state
        .config
        .blob_store
        .read(&params.artifact_ref, params.offset, limit)
        .await
        .map_err(storage_error)?;
    let end = params.offset.saturating_add(bytes.len());
    // An empty read (limit 0 or offset at EOF) makes no progress, so it must
    // not advertise a next offset that would repeat forever.
    let next_offset = if !bytes.is_empty() && end < total_bytes {
        Some(end)
    } else {
        None
    };
    to_value(ArtifactReadResult {
        data_base64: STANDARD.encode(bytes),
        total_bytes,
        next_offset,
    })
}

fn invalid_params(message: impl Into<String>, details: Value) -> RpcError {
    map_loom_error(
        LoomError::new(ErrorKind::InvalidRequest, message).with_details(details),
        error_codes::INTERNAL_ERROR,
    )
}

fn invalid_workspace_state(message: impl Into<String>, details: Value) -> RpcError {
    RpcError::with_error_info(
        error_codes::INVALID_STATE,
        LoomError::new(ErrorKind::InvalidRequest, message).with_details(details),
    )
}

fn lock_searches(
    state: &ConnectionState,
) -> std::sync::MutexGuard<'_, HashMap<String, ActiveSearch>> {
    state
        .searches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes the search's own registration on every exit path, including
/// cancellation errors, handler aborts, and panics. The id check prevents a
/// cancelled search from removing a newer search that reused the same id.
struct SearchGuard<'a> {
    state: &'a ConnectionState,
    search_id: String,
    id: u64,
}

impl Drop for SearchGuard<'_> {
    fn drop(&mut self) {
        let mut searches = lock_searches(self.state);
        if searches
            .get(&self.search_id)
            .is_some_and(|active| active.id == self.id)
        {
            searches.remove(&self.search_id);
        }
    }
}

pub(super) async fn file_search(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: FileSearchParams = parse_params(request)?;
    if params.search_id.trim().is_empty() {
        return Err(invalid_params(
            "search_id must not be empty",
            json!({"reason": "empty_search_id"}),
        ));
    }
    if params.query.len() > MAX_FILE_SEARCH_QUERY_BYTES {
        return Err(invalid_params(
            format!("query must be at most {MAX_FILE_SEARCH_QUERY_BYTES} bytes"),
            json!({
                "reason": "query_too_long",
                "max_query_bytes": MAX_FILE_SEARCH_QUERY_BYTES,
                "query_bytes": params.query.len(),
            }),
        ));
    }
    let limit = params.limit.unwrap_or(DEFAULT_FILE_SEARCH_LIMIT);
    if limit == 0 || limit > MAX_FILE_SEARCH_LIMIT {
        return Err(invalid_params(
            format!("limit must be between 1 and {MAX_FILE_SEARCH_LIMIT}"),
            json!({
                "reason": "invalid_limit",
                "limit": limit,
                "min": 1,
                "max": MAX_FILE_SEARCH_LIMIT,
            }),
        ));
    }
    let Some(workspace) = state.config.workspace.as_ref() else {
        return Err(invalid_workspace_state(
            "workspace is not configured",
            json!({"reason": "workspace_not_configured"}),
        ));
    };
    let root = PathBuf::from(&workspace.root);
    if !root.is_dir() {
        return Err(invalid_workspace_state(
            "workspace root is not a directory",
            json!({"reason": "workspace_root_invalid", "root": workspace.root}),
        ));
    }
    let token = CancellationToken::new();
    let id = state.next_search_id.fetch_add(1, Ordering::SeqCst);
    {
        let mut searches = lock_searches(state);
        if searches.contains_key(&params.search_id) {
            // Duplicate active ids are rejected rather than cancelling the
            // prior search, so a late cancel can never target a newer search.
            return Err(invalid_workspace_state(
                format!("file search already active: {}", params.search_id),
                json!({
                    "reason": "search_already_active",
                    "search_id": params.search_id,
                }),
            ));
        }
        searches.insert(
            params.search_id.clone(),
            ActiveSearch {
                id,
                token: token.clone(),
            },
        );
    }
    let _guard = SearchGuard {
        state,
        search_id: params.search_id.clone(),
        id,
    };
    if params.query.trim().is_empty() {
        return to_value(FileSearchResult {
            search_id: params.search_id,
            query: params.query,
            matches: Vec::new(),
            truncated: false,
        });
    }
    let query = params.query.clone();
    let search_token = token.clone();
    let limits = SearchLimits {
        ignored_names: state.config.ignored_search_names.clone(),
        ..SearchLimits::default()
    };
    let outcome = tokio::task::spawn_blocking(move || {
        search_workspace(&root, &query, limit as usize, &search_token, &limits)
    })
    .await
    .map_err(|error| internal_error(format!("file search task failed: {error}")))?
    .map_err(|error| map_loom_error(error, error_codes::INTERNAL_ERROR))?;
    to_value(FileSearchResult {
        search_id: params.search_id,
        query: params.query,
        matches: outcome.matches,
        truncated: outcome.truncated,
    })
}

pub(super) async fn file_search_cancel(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: FileSearchCancelParams = parse_params(request)?;
    if params.search_id.trim().is_empty() {
        return Err(invalid_params(
            "search_id must not be empty",
            json!({"reason": "empty_search_id"}),
        ));
    }
    let active = lock_searches(state).remove(&params.search_id);
    let cancelled = match active {
        Some(active) => {
            active.token.cancel();
            true
        }
        None => false,
    };
    to_value(FileSearchCancelResult {
        search_id: params.search_id,
        cancelled,
    })
}
