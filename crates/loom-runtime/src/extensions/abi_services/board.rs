//! Shared collaboration board ABI service (`board`) backed by
//! [`loom_collab::SharedBoardService`].

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use loom_collab::{BoardFilter, SharedBoardService};
use loom_core::LoomError;
use loom_ext::abi::{
    BOARD_READ, BOARD_WRITE, SERVICE_BOARD, ServiceCall, ServiceError, ServiceHandler,
};
use serde_json::{Value, json};

/// Host [`ServiceHandler`] implementing `SERVICE_BOARD`.
pub struct RuntimeBoardService {
    board: Arc<SharedBoardService>,
}

impl RuntimeBoardService {
    pub fn new(board: Arc<SharedBoardService>) -> Self {
        Self { board }
    }

    pub fn board(&self) -> &Arc<SharedBoardService> {
        &self.board
    }
}

#[async_trait]
impl ServiceHandler for RuntimeBoardService {
    fn service_name(&self) -> &str {
        SERVICE_BOARD
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "post" | "set_cursor" | "register_group" | "register_member" => Some(BOARD_WRITE),
            _ => Some(BOARD_READ),
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "post" => {
                let board_id = required_string(&call.params, "board_id", "post")?;
                let body = required_string(&call.params, "body", "post")?;
                let sender = optional_string(&call.params, "sender")
                    .or_else(|| call.scope.agent_id.clone())
                    .unwrap_or_else(|| call.scope.session_id.clone());
                let recipients = string_vec(&call.params, "recipients")?;
                let reply_to = match call.params.get("reply_to") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_u64().ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "board.post `reply_to` must be a non-negative integer".to_string(),
                        )
                    })?),
                };
                let metadata = metadata_map(&call.params, "metadata")?;
                let post = self
                    .board
                    .post(&board_id, sender, body, recipients, reply_to, metadata)
                    .await
                    .map_err(map_loom_error)?;
                serde_json::to_value(post).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "list" | "read" => {
                let board_id = required_string(&call.params, "board_id", &call.method)?;
                let filter = parse_filter(&call.params)?;
                let posts = self
                    .board
                    .list_posts(&board_id, &filter)
                    .await
                    .map_err(map_loom_error)?;
                Ok(json!({ "posts": posts }))
            }
            "posts_for_member" => {
                let board_id = required_string(&call.params, "board_id", "posts_for_member")?;
                let member_id = optional_string(&call.params, "member_id")
                    .or_else(|| call.scope.agent_id.clone())
                    .unwrap_or_else(|| call.scope.session_id.clone());
                let filter_value = call.params.get("filter").unwrap_or(&call.params);
                let filter = parse_filter(filter_value)?;
                let view = self
                    .board
                    .posts_for_member(&board_id, &member_id, &filter)
                    .await
                    .map_err(map_loom_error)?;
                serde_json::to_value(view).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "get_cursor" => {
                let board_id = required_string(&call.params, "board_id", "get_cursor")?;
                let member_id = optional_string(&call.params, "member_id")
                    .or_else(|| call.scope.agent_id.clone())
                    .unwrap_or_else(|| call.scope.session_id.clone());
                let cursor = self
                    .board
                    .get_cursor(&board_id, &member_id)
                    .await
                    .map_err(map_loom_error)?;
                Ok(json!({ "cursor": cursor }))
            }
            "set_cursor" => {
                let board_id = required_string(&call.params, "board_id", "set_cursor")?;
                let member_id = optional_string(&call.params, "member_id")
                    .or_else(|| call.scope.agent_id.clone())
                    .unwrap_or_else(|| call.scope.session_id.clone());
                let last_read_seq = call
                    .params
                    .get("last_read_seq")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "board.set_cursor requires integer `last_read_seq`".to_string(),
                        )
                    })?;
                let cursor = self
                    .board
                    .set_cursor(&board_id, member_id, last_read_seq)
                    .await
                    .map_err(map_loom_error)?;
                serde_json::to_value(cursor).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "adjacency" => {
                let board_id = required_string(&call.params, "board_id", "adjacency")?;
                let edges = self
                    .board
                    .mention_adjacency(&board_id)
                    .await
                    .map_err(map_loom_error)?;
                Ok(json!({ "edges": edges }))
            }
            "register_group" => {
                let board_id = required_string(&call.params, "board_id", "register_group")?;
                let group = required_string(&call.params, "group", "register_group")?;
                let members = string_vec(&call.params, "members")?;
                self.board
                    .register_group(board_id, group, members)
                    .map_err(map_loom_error)?;
                Ok(json!({ "ok": true }))
            }
            "register_member" => {
                let board_id = required_string(&call.params, "board_id", "register_member")?;
                let member_id = required_string(&call.params, "member_id", "register_member")?;
                self.board
                    .register_member(board_id, member_id)
                    .map_err(map_loom_error)?;
                Ok(json!({ "ok": true }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown board method `{other}`"
            ))),
        }
    }
}

fn required_string(params: &Value, field: &str, method: &str) -> Result<String, ServiceError> {
    match params.get(field) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(ServiceError::InvalidParams(format!(
            "board.{method} requires non-empty string `{field}`"
        ))),
    }
}

fn optional_string(params: &Value, field: &str) -> Option<String> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn string_vec(params: &Value, field: &str) -> Result<Vec<String>, ServiceError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                    ServiceError::InvalidParams(format!("`{field}` must contain only strings"))
                })
            })
            .collect(),
        Some(_) => Err(ServiceError::InvalidParams(format!(
            "`{field}` must be an array of strings"
        ))),
    }
}

fn metadata_map(params: &Value, field: &str) -> Result<BTreeMap<String, Value>, ServiceError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => Ok(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        Some(_) => Err(ServiceError::InvalidParams(format!(
            "`{field}` must be an object"
        ))),
    }
}

fn parse_filter(params: &Value) -> Result<BoardFilter, ServiceError> {
    let after_seq = match params.get("after_seq") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(|| {
            ServiceError::InvalidParams("filter `after_seq` must be an integer".to_string())
        })?),
    };
    let limit = match params.get("limit") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let raw = value.as_u64().ok_or_else(|| {
                ServiceError::InvalidParams("filter `limit` must be an integer".to_string())
            })?;
            Some(usize::try_from(raw).unwrap_or(usize::MAX))
        }
    };
    Ok(BoardFilter {
        sender: optional_string(params, "sender"),
        recipient: optional_string(params, "recipient"),
        mention: optional_string(params, "mention"),
        query: optional_string(params, "query"),
        after_seq,
        limit,
    })
}

fn map_loom_error(error: LoomError) -> ServiceError {
    match error.kind {
        loom_core::ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        loom_core::ErrorKind::NotFound => ServiceError::NotFound(error.message),
        loom_core::ErrorKind::Permission => ServiceError::OwnershipViolation(error.message),
        _ => ServiceError::Internal(error.message),
    }
}
