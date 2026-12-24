//! Named milestone / progress artifact ABI service (`artifacts`) backed by
//! [`loom_collab::MilestoneArtifactStore`].

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use loom_collab::MilestoneArtifactStore;
use loom_core::LoomError;
use loom_ext::abi::{
    ARTIFACTS_READ, ARTIFACTS_WRITE, SERVICE_ARTIFACTS, ServiceCall, ServiceError, ServiceHandler,
};
use serde_json::{Value, json};

/// Host [`ServiceHandler`] implementing `SERVICE_ARTIFACTS`.
pub struct RuntimeMilestoneArtifactsService {
    store: Arc<MilestoneArtifactStore>,
}

impl RuntimeMilestoneArtifactsService {
    pub fn new(store: Arc<MilestoneArtifactStore>) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &Arc<MilestoneArtifactStore> {
        &self.store
    }
}

#[async_trait]
impl ServiceHandler for RuntimeMilestoneArtifactsService {
    fn service_name(&self) -> &str {
        SERVICE_ARTIFACTS
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "put" => Some(ARTIFACTS_WRITE),
            _ => Some(ARTIFACTS_READ),
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let scope_id = optional_string(&call.params, "scope_id")
            .unwrap_or_else(|| call.scope.session_id.clone());
        match call.method.as_str() {
            "put" => {
                let name = required_string(&call.params, "name", "put")?;
                let kind = required_string(&call.params, "kind", "put")?;
                let content = call
                    .params
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "artifacts.put requires string `content`".to_string(),
                        )
                    })?;
                let author =
                    optional_string(&call.params, "author").or_else(|| call.scope.agent_id.clone());
                let metadata = metadata_map(&call.params, "metadata")?;
                let record = self
                    .store
                    .put_text(&scope_id, name, kind, content, author, metadata)
                    .await
                    .map_err(map_loom_error)?;
                serde_json::to_value(record).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "get" => {
                let name = required_string(&call.params, "name", "get")?;
                let version = optional_u64(&call.params, "version", "get")?;
                let record = match version {
                    Some(v) => self.store.get_version(&scope_id, &name, v),
                    None => self.store.get_latest(&scope_id, &name),
                }
                .map_err(map_loom_error)?;
                Ok(json!({ "artifact": record }))
            }
            "list" => {
                let records = match optional_string(&call.params, "name") {
                    Some(name) => self.store.list_history(&scope_id, &name),
                    None => self.store.list_latest(&scope_id),
                }
                .map_err(map_loom_error)?;
                Ok(json!({ "artifacts": records }))
            }
            "history" => {
                let name = required_string(&call.params, "name", "history")?;
                let records = self
                    .store
                    .list_history(&scope_id, &name)
                    .map_err(map_loom_error)?;
                Ok(json!({ "artifacts": records }))
            }
            "read" => {
                let name = required_string(&call.params, "name", "read")?;
                let version = optional_u64(&call.params, "version", "read")?;
                let record = match version {
                    Some(v) => self.store.get_version(&scope_id, &name, v),
                    None => self.store.get_latest(&scope_id, &name),
                }
                .map_err(map_loom_error)?
                .ok_or_else(|| {
                    ServiceError::NotFound(format!("milestone artifact `{name}` not found"))
                })?;
                let bytes = self
                    .store
                    .read_content(&record)
                    .await
                    .map_err(map_loom_error)?;
                let byte_len = bytes.len();
                match String::from_utf8(bytes) {
                    Ok(text) => Ok(json!({
                        "artifact": record,
                        "content": text,
                        "encoding": "utf8",
                        "bytes": byte_len,
                    })),
                    Err(err) => {
                        let encoded =
                            base64::engine::general_purpose::STANDARD.encode(err.into_bytes());
                        Ok(json!({
                            "artifact": record,
                            "content": encoded,
                            "encoding": "base64",
                            "bytes": byte_len,
                        }))
                    }
                }
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown artifacts method `{other}`"
            ))),
        }
    }
}

fn required_string(params: &Value, field: &str, method: &str) -> Result<String, ServiceError> {
    match params.get(field) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(ServiceError::InvalidParams(format!(
            "artifacts.{method} requires non-empty string `{field}`"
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

fn optional_u64(params: &Value, field: &str, method: &str) -> Result<Option<u64>, ServiceError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            ServiceError::InvalidParams(format!(
                "artifacts.{method} `{field}` must be a non-negative integer"
            ))
        }),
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

fn map_loom_error(error: LoomError) -> ServiceError {
    match error.kind {
        loom_core::ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        loom_core::ErrorKind::NotFound => ServiceError::NotFound(error.message),
        loom_core::ErrorKind::Permission => ServiceError::OwnershipViolation(error.message),
        _ => ServiceError::Internal(error.message),
    }
}
