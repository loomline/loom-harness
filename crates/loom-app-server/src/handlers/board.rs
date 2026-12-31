//! Capability-gated handlers for `board/*` and `artifact/list`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use loom_protocol::board::{
    ArtifactListParams, ArtifactListResult, BoardListParams, BoardListResult, BoardMarkReadParams,
    BoardMarkReadResult, BoardPostParams, BoardPostResult, BoardReadParams,
};
use loom_protocol::error_codes;
use loom_protocol::events::{SessionEvent, SessionEventParams};
use loom_protocol::jsonrpc::{Notification, Request, RpcError};
use loom_protocol::methods;
use serde_json::Value;
use uuid::Uuid;

use super::{parse_params, to_value};
use crate::error::map_loom_error;
use crate::server::ConnectionState;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn require_non_empty(field: &str, value: &str) -> Result<(), RpcError> {
    if value.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

pub(super) async fn board_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: BoardListParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    let Some(provider) = state.config.board_provider.as_ref() else {
        return Err(RpcError::method_not_found(methods::BOARD_LIST));
    };
    let boards = provider
        .list_boards(&params.session_id)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    to_value(BoardListResult { boards })
}

pub(super) async fn board_read(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: BoardReadParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    require_non_empty("board_id", &params.board_id)?;
    let Some(provider) = state.config.board_provider.as_ref() else {
        return Err(RpcError::method_not_found(methods::BOARD_READ));
    };
    let result = provider
        .read_board(&params)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    to_value(result)
}

pub(super) async fn board_post(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: BoardPostParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    require_non_empty("board_id", &params.board_id)?;
    let Some(provider) = state.config.board_provider.as_ref() else {
        return Err(RpcError::method_not_found(methods::BOARD_POST));
    };
    if let Some(runtime) = super::session::get_registered(state, &params.session_id).await {
        super::subsession::ensure_mutable(&runtime)?;
    } else {
        super::subsession::ensure_cold_mutable(state, &params.session_id).await?;
    }
    let post = provider
        .post_board(&params)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    // Broadcast as a transient session event stamped with the session's current
    // durable cursor while holding the runtime state lock so the event cannot
    // race ahead of durable sequence updates. `broadcast_transient` only locks
    // `subscribers`/`ui_handles`, never `ownership.owners`. Skip unregistered
    // or closed sessions instead of stamping a bogus `(log_epoch: 0, seq: 0)`.
    if let Some(runtime) = state.ownership.get(&params.session_id).await {
        let rt_state = runtime.shared.state.lock().await;
        if !runtime.shared.is_deleted() && !runtime.shared.is_unsubscribed() {
            let event_params = SessionEventParams {
                session_id: params.session_id.clone(),
                log_epoch: rt_state.log_epoch,
                seq: rt_state.seq,
                event_id: format!("board-{}", Uuid::new_v4().simple()),
                timestamp: now_ms(),
                execution: None,
                frame: None,
                event: SessionEvent::BoardPosted {
                    board_id: post.board_id.clone(),
                    post: post.clone(),
                },
            };
            if let Ok(value) = serde_json::to_value(event_params) {
                state.ownership.broadcast_transient(
                    &params.session_id,
                    Notification::new(methods::SESSION_EVENT).with_params(value),
                );
            }
        }
    }
    to_value(BoardPostResult { post })
}

pub(super) async fn board_mark_read(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: BoardMarkReadParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    require_non_empty("board_id", &params.board_id)?;
    require_non_empty("member_id", &params.member_id)?;
    let Some(provider) = state.config.board_provider.as_ref() else {
        return Err(RpcError::method_not_found(methods::BOARD_MARK_READ));
    };
    if let Some(runtime) = super::session::get_registered(state, &params.session_id).await {
        super::subsession::ensure_mutable(&runtime)?;
    } else {
        super::subsession::ensure_cold_mutable(state, &params.session_id).await?;
    }
    let last_read_seq = provider
        .mark_read(&params)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    to_value(BoardMarkReadResult { last_read_seq })
}

pub(super) async fn artifact_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ArtifactListParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    let Some(provider) = state.config.artifact_list_provider.as_ref() else {
        return Err(RpcError::method_not_found(methods::ARTIFACT_LIST));
    };
    let artifacts = provider
        .list_artifacts(&params)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    to_value(ArtifactListResult { artifacts })
}
