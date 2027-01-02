//! Model-control ABI service (`model_control`) exposing live read-only model
//! inspection and generation-tagged queued model/thinking mutations.
//!
//! Mutating calls (`set_model`, `set_thinking_level`) never re-enter
//! [`crate::RuntimeSession`] inside a tool or extension callback; they enqueue
//! a generation-tagged request drained by
//! `RuntimeSession::process_extension_control_requests`, which drops stale
//! generations and persists `EntryKind::ModelChange` via `switch_model`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use loom_core::ThinkingConfig;
use loom_ext::abi::{
    MODEL_CONTROL, MODEL_READ, SERVICE_MODEL_CONTROL, ServiceCall, ServiceError, ServiceHandler,
};
use loom_providers::ModelCatalog;
use loom_session::{SessionStore, latest_usage};
use serde_json::{Value, json};

/// Point-in-time session model state published by `RuntimeSession` to
/// [`RuntimeModelControlService`].
#[derive(Debug, Clone, Default)]
pub struct ModelControlSnapshot {
    pub model: String,
    pub provider: String,
    pub thinking_level: Option<String>,
    pub context_window: u64,
    pub catalog: ModelCatalog,
}

/// Deferred mutation requested through `model_control`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelControlRequest {
    SetModel { model: String },
    SetThinkingLevel { thinking_level: String },
}

/// Queued model control request stamped with issuing extension identity,
/// generation, and target session id for apply-time revalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedModelControlRequest {
    pub extension_id: String,
    pub generation: u64,
    pub session_id: String,
    pub request: ModelControlRequest,
}

/// Maximum queued `model_control` mutations retained per `(session_id, extension_id)`.
pub const MAX_QUEUED_MODEL_CONTROL_REQUESTS_PER_OWNER: usize = 16;

/// Host [`ServiceHandler`] implementing `SERVICE_MODEL_CONTROL`.
pub struct RuntimeModelControlService {
    store: RwLock<Option<Arc<dyn SessionStore>>>,
    snapshots: RwLock<HashMap<String, ModelControlSnapshot>>,
    queue: Mutex<VecDeque<QueuedModelControlRequest>>,
}

impl RuntimeModelControlService {
    pub fn new() -> Self {
        Self {
            store: RwLock::new(None),
            snapshots: RwLock::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub fn with_store(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store: RwLock::new(Some(store)),
            snapshots: RwLock::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub fn set_store(&self, store: Option<Arc<dyn SessionStore>>) {
        *self.store.write().unwrap_or_else(|e| e.into_inner()) = store;
    }

    pub fn update_snapshot(&self, session_id: impl Into<String>, snapshot: ModelControlSnapshot) {
        self.snapshots
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.into(), snapshot);
    }

    pub fn snapshot_for(&self, session_id: &str) -> Option<ModelControlSnapshot> {
        self.snapshots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn take_requests(&self) -> Vec<QueuedModelControlRequest> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    /// Drains queued model control requests for `session_id`, retaining other
    /// sessions' entries in FIFO order.
    pub fn take_requests_for_session(&self, session_id: &str) -> Vec<QueuedModelControlRequest> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut taken = Vec::new();
        let mut remaining = VecDeque::with_capacity(queue.len());
        for item in queue.drain(..) {
            if item.session_id == session_id {
                taken.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        *queue = remaining;
        taken
    }

    pub fn clear_requests(&self) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn clear_session(&self, session_id: &str) {
        self.snapshots
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|item| item.session_id != session_id);
    }

    fn require_snapshot(&self, session_id: &str) -> Result<ModelControlSnapshot, ServiceError> {
        self.snapshot_for(session_id)
            .ok_or_else(|| ServiceError::ServiceUnavailable {
                service: format!("{SERVICE_MODEL_CONTROL}:{session_id}"),
            })
    }

    fn enqueue(&self, call: &ServiceCall, request: ModelControlRequest) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let same_kind = |existing: &ModelControlRequest, incoming: &ModelControlRequest| {
            std::mem::discriminant(existing) == std::mem::discriminant(incoming)
        };
        queue.retain(|item| {
            !(item.session_id == call.scope.session_id
                && item.extension_id == call.extension_id
                && same_kind(&item.request, &request))
        });
        let owner_count = queue
            .iter()
            .filter(|item| {
                item.session_id == call.scope.session_id && item.extension_id == call.extension_id
            })
            .count();
        if owner_count >= MAX_QUEUED_MODEL_CONTROL_REQUESTS_PER_OWNER
            && let Some(pos) = queue.iter().position(|item| {
                item.session_id == call.scope.session_id && item.extension_id == call.extension_id
            })
        {
            queue.remove(pos);
        }
        queue.push_back(QueuedModelControlRequest {
            extension_id: call.extension_id.clone(),
            generation: call.generation,
            session_id: call.scope.session_id.clone(),
            request,
        });
    }

    fn context_usage_json(
        &self,
        session_id: &str,
        context_window: u64,
    ) -> Result<Value, ServiceError> {
        let store = self.store.read().unwrap_or_else(|e| e.into_inner()).clone();
        let input_tokens = match store {
            Some(store) => {
                let session = store
                    .load(session_id)
                    .map_err(|err| ServiceError::Internal(err.message))?;
                latest_usage(&session)
                    .map_err(|err| ServiceError::Internal(err.message))?
                    .map(|usage| usage.prompt_tokens())
            }
            None => None,
        };
        let percent = match (input_tokens, context_window) {
            (Some(tokens), window) if window > 0 => Some((tokens as f64 / window as f64) * 100.0),
            _ => None,
        };
        Ok(json!({
            "input_tokens": input_tokens,
            "context_window": context_window,
            "percent": percent,
        }))
    }
}

impl Default for RuntimeModelControlService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ServiceHandler for RuntimeModelControlService {
    fn service_name(&self) -> &str {
        SERVICE_MODEL_CONTROL
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "set_model" | "set_thinking_level" => Some(MODEL_CONTROL),
            _ => Some(MODEL_READ),
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let session_id = call.scope.session_id.as_str();
        match call.method.as_str() {
            "get_model" => {
                let snap = self.require_snapshot(session_id)?;
                Ok(json!({
                    "model": snap.model,
                    "provider": snap.provider,
                    "thinking_level": snap.thinking_level,
                    "context_window": snap.context_window,
                }))
            }
            "set_model" => {
                let model = call
                    .params
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "model_control.set_model requires non-empty string `model`".to_string(),
                        )
                    })?
                    .to_string();
                self.enqueue(
                    &call,
                    ModelControlRequest::SetModel {
                        model: model.clone(),
                    },
                );
                Ok(json!({
                    "ok": true,
                    "queued": true,
                    "model": model,
                }))
            }
            "get_thinking_level" => {
                let snap = self.require_snapshot(session_id)?;
                Ok(json!({
                    "thinking_level": snap.thinking_level,
                }))
            }
            "set_thinking_level" => {
                let level = call
                    .params
                    .get("thinking_level")
                    .or_else(|| call.params.get("level"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "model_control.set_thinking_level requires non-empty string `thinking_level`"
                                .to_string(),
                        )
                    })?
                    .to_string();
                ThinkingConfig::from_level(&level)
                    .map_err(|err| ServiceError::InvalidParams(err.message))?;
                self.enqueue(
                    &call,
                    ModelControlRequest::SetThinkingLevel {
                        thinking_level: level.clone(),
                    },
                );
                Ok(json!({
                    "ok": true,
                    "queued": true,
                    "thinking_level": level,
                }))
            }
            "get_context_usage" => {
                let snap = self.require_snapshot(session_id)?;
                self.context_usage_json(session_id, snap.context_window)
            }
            "list_models" => {
                let snap = self.require_snapshot(session_id)?;
                let models = snap.catalog.list();
                Ok(json!({ "models": models }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown model_control method `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::CancellationToken;
    use loom_ext::abi::AbiExecutionScope;

    #[tokio::test]
    async fn model_control_queue_coalesces_duplicates_per_owner() {
        let service = RuntimeModelControlService::new();
        let scope = AbiExecutionScope::root("sess-1");
        for i in 0..50 {
            let call = ServiceCall::new(
                "ext-a",
                1,
                scope.clone(),
                CancellationToken::new(),
                SERVICE_MODEL_CONTROL,
                "set_model",
                json!({ "model": format!("model-{i}") }),
            );
            service.invoke(call).await.expect("set_model");
            let think_call = ServiceCall::new(
                "ext-a",
                1,
                scope.clone(),
                CancellationToken::new(),
                SERVICE_MODEL_CONTROL,
                "set_thinking_level",
                json!({ "thinking_level": if i % 2 == 0 { "low" } else { "high" } }),
            );
            service
                .invoke(think_call)
                .await
                .expect("set_thinking_level");
        }
        let queued = service.take_requests();
        assert_eq!(queued.len(), 2);
        assert_eq!(
            queued[0].request,
            ModelControlRequest::SetModel {
                model: "model-49".to_string()
            }
        );
        assert_eq!(
            queued[1].request,
            ModelControlRequest::SetThinkingLevel {
                thinking_level: "high".to_string()
            }
        );
    }
}
