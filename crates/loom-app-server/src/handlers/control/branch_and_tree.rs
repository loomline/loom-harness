use std::sync::Arc;

use loom_core::{CommitSeq, ErrorKind, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    DEFAULT_SESSION_HISTORY_LIMIT, MAX_SESSION_HISTORY_LIMIT, SessionForkParams,
    SessionHistoryParams, SessionSetLabelParams, SessionSwitchLeafParams, SessionTreeParams,
};
use loom_protocol::results::{
    SessionForkResult, SessionHistoryResult, SessionSetLabelResult, SessionSwitchLeafResult,
    SessionTreeNode, SessionTreeResult,
};
use loom_session::{
    DurabilityLevel, EntryKind, SESSION_METADATA_NAMESPACE, Session, SessionStore,
    metadata::ENTRY_LABEL_KEY_PREFIX, session_tree as build_session_tree,
};
use serde_json::Value;

use super::{
    BranchOpCancelGuard, emit_control_updates, ensure_idle, map_backend_error, resolve_store_for,
};
use crate::error::{map_loom_error, map_session_error, map_store_error};
use crate::facets::unsupported_facet_error;
use crate::handlers::session::{get_registered, load_or_get};
use crate::handlers::subsession::{ensure_cold_mutable, ensure_mutable, ensure_mutable_locked};
use crate::handlers::{parse_params, to_value};
use crate::runtime::{
    SessionRuntime, apply_context_info, drain_extension_and_ui_updates, latest_session_name,
    merge_runtime_info_identity,
};
use crate::server::ConnectionState;

const MAX_LABEL_CHARS: usize = 128;
const MAX_METADATA_KEY_CHARS: usize = 128;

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
    let branch_name = latest_session_name(&session);
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        runtime_state.context_window = context_window;
        merge_runtime_info_identity(&mut runtime_state, &mut info);
        // Store metadata on the active branch is authoritative after a leaf
        // change or fork; never keep a stale name across `None`.
        info.name = branch_name;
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
            user_label: node.user_label,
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

fn normalize_entry_label(raw: Option<&str>) -> Result<Option<String>, RpcError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_LABEL_CHARS {
        return Err(RpcError::invalid_params(format!(
            "label must be at most {MAX_LABEL_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(RpcError::invalid_params(
            "label must not contain control characters",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn append_entry_label(
    store: &dyn SessionStore,
    session_id: &str,
    entry_id: &str,
    label: Option<&str>,
    expected_revision: Option<CommitSeq>,
) -> Result<u64, RpcError> {
    let session = store.load(session_id).map_err(map_store_error)?;
    if !session.entries.iter().any(|entry| entry.id == entry_id) {
        return Err(RpcError::invalid_params(format!(
            "unknown entry id: {entry_id}"
        )));
    }
    let key = format!("{ENTRY_LABEL_KEY_PREFIX}{entry_id}");
    if key.chars().count() > MAX_METADATA_KEY_CHARS || key.chars().any(char::is_control) {
        return Err(RpcError::invalid_params("invalid entry_id"));
    }
    // Store tree entry labels under the dedicated `entry_label:` prefix so
    // setting or clearing a label never overwrites or removes bookmarks.
    let value = match label {
        Some(text) => Value::String(text.to_string()),
        None => Value::Null,
    };
    let receipt = store
        .commit_batch(
            session_id,
            None,
            "",
            vec![EntryKind::SessionMetadata {
                namespace: SESSION_METADATA_NAMESPACE.to_string(),
                key,
                value,
            }],
            None,
            expected_revision,
            DurabilityLevel::Process,
        )
        .map_err(|error| map_loom_error(error, error_codes::STORAGE_ERROR))?;
    Ok(receipt.commit_seq.as_u64())
}

pub(in crate::handlers) async fn session_set_label(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetLabelParams = parse_params(request)?;
    let entry_id = params.entry_id.trim();
    if entry_id.is_empty() {
        return Err(RpcError::invalid_params("entry_id must not be empty"));
    }
    let label = normalize_entry_label(params.label.as_deref())?;
    let expected_revision = params.expected_revision.map(CommitSeq::new);
    let revision = if let Some(runtime) = get_registered(state, &params.session_id).await {
        ensure_mutable(&runtime)?;
        if runtime.shared.is_deleting() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        crate::ownership::check_expected_revision(
            runtime.shared.store.as_ref(),
            &params.session_id,
            expected_revision,
        )?;
        ensure_idle(&runtime, "cannot label entry while a turn is running").await?;
        let backend = runtime.backend.lock().await;
        ensure_mutable_locked(&runtime, backend.as_ref())?;
        if runtime.shared.is_deleting() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        ensure_idle(&runtime, "cannot label entry while a turn is running").await?;
        crate::ownership::check_expected_revision(
            runtime.shared.store.as_ref(),
            &params.session_id,
            expected_revision,
        )?;
        let revision = append_entry_label(
            runtime.shared.store.as_ref(),
            &params.session_id,
            entry_id,
            label.as_deref(),
            expected_revision,
        )?;
        drop(backend);
        revision
    } else {
        if state.ownership.is_deleting(&params.session_id).await {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        ensure_cold_mutable(state, &params.session_id).await?;
        let store = resolve_store_for(state, &params.session_id).await?;
        crate::ownership::check_expected_revision(
            store.as_ref(),
            &params.session_id,
            expected_revision,
        )?;
        append_entry_label(
            store.as_ref(),
            &params.session_id,
            entry_id,
            label.as_deref(),
            expected_revision,
        )?
    };
    to_value(SessionSetLabelResult {
        session_id: params.session_id,
        entry_id: entry_id.to_string(),
        label,
        revision,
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
    ensure_mutable(&runtime)?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if let Some(key) = params.client_request_id.as_deref() {
        let runtime_state = runtime.shared.state.lock().await;
        if let Some(cached) = runtime_state
            .idempotency
            .get(methods::SESSION_SWITCH_LEAF, key)
        {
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
        ensure_mutable_locked(&runtime, backend.as_ref())?;
        if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        crate::ownership::check_expected_revision(
            runtime.shared.store.as_ref(),
            &runtime.shared.session_id,
            params.expected_revision,
        )?;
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
            runtime.shared.state.lock().await.idempotency.insert(
                methods::SESSION_SWITCH_LEAF,
                key,
                value.clone(),
            );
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
    ensure_mutable(&runtime)?;
    if runtime.shared.is_deleting() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if let Some(key) = params.client_request_id.as_deref() {
        let runtime_state = runtime.shared.state.lock().await;
        if let Some(cached) = runtime_state.idempotency.get(methods::SESSION_FORK, key) {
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
        ensure_mutable_locked(&runtime, backend.as_ref())?;
        if runtime.shared.is_deleting() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        crate::ownership::check_expected_revision(
            runtime.shared.store.as_ref(),
            &runtime.shared.session_id,
            params.expected_revision,
        )?;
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
            runtime.shared.state.lock().await.idempotency.insert(
                methods::SESSION_FORK,
                key,
                value.clone(),
            );
        }
        Ok(value)
    }
    .await;
    guard.clear().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_artifacts::FileBlobStore;
    use loom_core::Message;
    use loom_protocol::methods;
    use loom_session::{
        CommitReceipt, EntryId, FileSessionStore, SessionBookmark, SessionEntry, SessionSummary,
        WriterLease, session_bookmarks, set_session_bookmark,
    };
    use serde_json::json;
    use std::sync::Barrier;

    fn test_state(dir: &std::path::Path, store: Arc<dyn SessionStore>) -> Arc<ConnectionState> {
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config =
            crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.join("blobs"))))
                .with_store(store);
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        Arc::new(ConnectionState::new(config, factory, outbound))
    }

    #[tokio::test]
    async fn session_set_label_sets_clears_and_validates_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let first = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("initial message"),
                },
            )
            .unwrap();
        let state = test_state(dir.path(), store.clone());

        let unknown = session_set_label(
            &state,
            &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": "missing",
                "label": "pin"
            })),
        )
        .await;
        assert!(unknown.is_err());

        let bad_ctrl = session_set_label(
            &state,
            &Request::new(2, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": "bad\nlabel"
            })),
        )
        .await;
        assert!(bad_ctrl.is_err());

        let stale = session_set_label(
            &state,
            &Request::new(3, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": "pin",
                "expected_revision": 999
            })),
        )
        .await;
        assert!(stale.is_err());

        let set_val = session_set_label(
            &state,
            &Request::new(4, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": "  checkpoint  "
            })),
        )
        .await
        .unwrap();
        let set_res: SessionSetLabelResult = serde_json::from_value(set_val).unwrap();
        assert_eq!(set_res.label.as_deref(), Some("checkpoint"));
        assert!(set_res.revision >= 1);

        let cleared_val = session_set_label(
            &state,
            &Request::new(5, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": "   "
            })),
        )
        .await
        .unwrap();
        let cleared_res: SessionSetLabelResult = serde_json::from_value(cleared_val).unwrap();
        assert_eq!(cleared_res.label, None);
        assert!(cleared_res.revision >= set_res.revision);
    }

    #[tokio::test]
    async fn session_set_label_allows_non_active_branch_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let root = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("root"),
                },
            )
            .unwrap();
        let branch_a = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("branch a"),
                },
            )
            .unwrap();
        store.set_leaf(&session_id, &root.id).unwrap();
        let _branch_b = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("branch b"),
                },
            )
            .unwrap();
        let state = test_state(dir.path(), store.clone());

        let result = session_set_label(
            &state,
            &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": branch_a.id,
                "label": "off-branch"
            })),
        )
        .await
        .unwrap();
        let parsed: SessionSetLabelResult = serde_json::from_value(result).unwrap();
        assert_eq!(parsed.label.as_deref(), Some("off-branch"));
    }

    #[tokio::test]
    async fn session_set_label_and_clear_preserve_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let first = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("initial message"),
                },
            )
            .unwrap();
        set_session_bookmark(store.as_ref(), &session_id, &first.id, Some("keep-me")).unwrap();
        let state = test_state(dir.path(), store.clone());

        let set_val = session_set_label(
            &state,
            &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": "tree-pin"
            })),
        )
        .await
        .unwrap();
        let set_res: SessionSetLabelResult = serde_json::from_value(set_val).unwrap();
        assert_eq!(set_res.label.as_deref(), Some("tree-pin"));

        let session = store.load(&session_id).unwrap();
        assert_eq!(
            session_bookmarks(&session),
            vec![SessionBookmark {
                entry_id: first.id.clone(),
                label: Some("keep-me".to_string()),
            }]
        );
        let tree = build_session_tree(&session).unwrap();
        let node = tree.nodes.iter().find(|n| n.id == first.id).unwrap();
        assert_eq!(node.label.as_deref(), Some("initial message"));
        assert_eq!(node.user_label.as_deref(), Some("tree-pin"));

        session_set_label(
            &state,
            &Request::new(2, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": Value::Null
            })),
        )
        .await
        .unwrap();
        let updated = store.load(&session_id).unwrap();
        assert_eq!(
            session_bookmarks(&updated),
            vec![SessionBookmark {
                entry_id: first.id.clone(),
                label: Some("keep-me".to_string()),
            }]
        );
        let tree_after = build_session_tree(&updated).unwrap();
        let node_after = tree_after.nodes.iter().find(|n| n.id == first.id).unwrap();
        assert_eq!(node_after.user_label, None);
    }

    #[tokio::test]
    async fn session_set_label_cold_rejected_while_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let first = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("initial"),
                },
            )
            .unwrap();
        let state = test_state(dir.path(), store.clone());
        state.ownership.mark_deleting(session_id.clone()).await;

        let err = session_set_label(
            &state,
            &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": session_id,
                "entry_id": first.id,
                "label": "should-fail"
            })),
        )
        .await
        .expect_err("deleting session must reject cold label write");
        assert_eq!(err.code, error_codes::SESSION_NOT_FOUND);

        state.ownership.clear_deleting(&session_id).await;
    }

    struct BarrierStore {
        inner: Arc<dyn SessionStore>,
        load_barrier: Arc<Barrier>,
    }

    impl SessionStore for BarrierStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<Session, LoomError> {
            let session = self.inner.load(id)?;
            self.load_barrier.wait();
            Ok(session)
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
        fn set_leaf(&self, id: &str, entry_id: &EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, entry_id)
        }
        fn fork(&self, id: &str, from_entry_id: &EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, from_entry_id)
        }
        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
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

    #[tokio::test]
    async fn session_set_label_fences_concurrent_cold_writes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let file_store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = file_store.create().unwrap().id;
        let first = file_store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("initial"),
                },
            )
            .unwrap();
        let initial_rev = file_store.load(&session_id).unwrap().commit_seq.as_u64();
        // Both concurrent calls call `load` twice before `commit_batch` (once in
        // `check_expected_revision`, once in `append_entry_label`). A 2-party
        // barrier on two dedicated blocking threads forces both to pass
        // pre-check on the same initial revision without starving async workers.
        let store: Arc<dyn SessionStore> = Arc::new(BarrierStore {
            inner: file_store,
            load_barrier: Arc::new(Barrier::new(2)),
        });
        let state = test_state(dir.path(), store);
        let handle = tokio::runtime::Handle::current();

        let s1 = state.clone();
        let s2 = state.clone();
        let sid1 = session_id.clone();
        let sid2 = session_id.clone();
        let eid1 = first.id.clone();
        let eid2 = first.id.clone();
        let h1 = handle.clone();
        let h2 = handle.clone();
        let t1 = tokio::task::spawn_blocking(move || {
            h1.block_on(session_set_label(
                &s1,
                &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
                    "session_id": sid1,
                    "entry_id": eid1,
                    "label": "first",
                    "expected_revision": initial_rev
                })),
            ))
        });
        let t2 = tokio::task::spawn_blocking(move || {
            h2.block_on(session_set_label(
                &s2,
                &Request::new(2, methods::SESSION_SET_LABEL).with_params(json!({
                    "session_id": sid2,
                    "entry_id": eid2,
                    "label": "second",
                    "expected_revision": initial_rev
                })),
            ))
        });
        let outcomes = [t1.await.unwrap(), t2.await.unwrap()];
        let ok_count = outcomes.iter().filter(|r| r.is_ok()).count();
        let conflict_count = outcomes
            .iter()
            .filter(|r| matches!(r, Err(err) if err.code == error_codes::CONFLICT))
            .count();
        assert_eq!(ok_count, 1, "expected exactly one winner: {outcomes:?}");
        assert_eq!(
            conflict_count, 1,
            "expected exactly one conflict: {outcomes:?}"
        );
    }

    struct NullSteer;
    impl crate::backend::SteerSink for NullSteer {
        fn steer(&self, _input: loom_core::AgentInput) -> bool {
            true
        }
    }

    struct SwitchLeafGuardBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        switch_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl crate::facets::ControlFacet for SwitchLeafGuardBackend {
        async fn switch_leaf(
            &mut self,
            _entry_id: &str,
            _summarize: bool,
        ) -> Result<Option<String>, LoomError> {
            self.switch_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for SwitchLeafGuardBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {
        }
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NullSteer)
        }
        fn control_facet(&self) -> Option<&dyn crate::facets::ControlFacet> {
            Some(self)
        }
        fn control_facet_mut(&mut self) -> Option<&mut dyn crate::facets::ControlFacet> {
            Some(self)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: loom_core::CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(
            &mut self,
            _cancel: loom_core::CancellationToken,
        ) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn session_switch_leaf_rejects_deleting_and_deleted_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let entry = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user("anchor"),
                },
            )
            .unwrap();
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store.clone());
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
        let switch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runtime = Arc::new(SessionRuntime {
            shared: Arc::new(crate::runtime::RuntimeShared::new(
                session_id.clone(),
                store.clone(),
                outbound,
                8,
            )),
            backend: tokio::sync::Mutex::new(Box::new(SwitchLeafGuardBackend {
                session_id: session_id.clone(),
                store,
                switch_calls: switch_calls.clone(),
            })),
            extension_ui: None,
            extensions_enabled: true,
            background_tasks: std::sync::Mutex::new(Vec::new()),
        });
        state
            .ownership
            .insert(session_id.clone(), runtime.clone())
            .await;

        // Race case: mark_deleting happens while session_switch_leaf waits on the backend lock.
        let held = runtime.backend.lock().await;
        let state_bg = state.clone();
        let sid_bg = session_id.clone();
        let eid_bg = entry.id.clone();
        let task = tokio::spawn(async move {
            session_switch_leaf(
                &state_bg,
                &Request::new(1, methods::SESSION_SWITCH_LEAF).with_params(json!({
                    "session_id": sid_bg,
                    "entry_id": eid_bg
                })),
            )
            .await
        });
        tokio::task::yield_now().await;
        runtime.shared.mark_deleting();
        drop(held);

        let err = task
            .await
            .unwrap()
            .expect_err("deleting session must reject switch_leaf");
        assert_eq!(err.code, error_codes::SESSION_NOT_FOUND);
        assert_eq!(switch_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Already deleted case also rejects without touching backend.
        runtime.shared.mark_deleted();
        let deleted_err = session_switch_leaf(
            &state,
            &Request::new(2, methods::SESSION_SWITCH_LEAF).with_params(json!({
                "session_id": session_id,
                "entry_id": entry.id
            })),
        )
        .await
        .expect_err("deleted session must reject switch_leaf");
        assert_eq!(deleted_err.code, error_codes::SESSION_NOT_FOUND);
        assert_eq!(switch_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
