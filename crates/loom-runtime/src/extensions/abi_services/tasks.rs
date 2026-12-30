//! Background tasks ABI service (`tasks`) and lifecycle bridge backed by
//! [`loom_tasks::TaskRegistry`].

use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use loom_core::{ErrorKind, Hook, HookEvent, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, LifecycleEvent, SERVICE_TASKS, ServiceCall, ServiceError, ServiceHandler,
    TASKS_READ, TASKS_WRITE,
};
use loom_ext_host::CompositeExtensionHost;
use loom_tasks::TaskRegistry;
use serde_json::{Value, json};

/// Host [`ServiceHandler`] implementing `SERVICE_TASKS`.
///
/// Always scopes task access to `call.scope.session_id` so extensions cannot
/// inspect or control tasks belonging to another session.
pub struct RuntimeTasksService {
    registry: Arc<TaskRegistry>,
}

impl RuntimeTasksService {
    pub fn new(registry: Arc<TaskRegistry>) -> Self {
        Self { registry }
    }

    pub fn registry(&self) -> &Arc<TaskRegistry> {
        &self.registry
    }
}

#[async_trait]
impl ServiceHandler for RuntimeTasksService {
    fn service_name(&self) -> &str {
        SERVICE_TASKS
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "stop" | "cancel" | "send_input" => Some(TASKS_WRITE),
            _ => Some(TASKS_READ),
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let session_id = call.scope.session_id.as_str();
        match call.method.as_str() {
            "list" => {
                let tasks = self.registry.list(session_id);
                Ok(json!({ "tasks": tasks }))
            }
            "active_count" => {
                let count = self.registry.active_count(session_id);
                Ok(json!({ "count": count }))
            }
            "get" => {
                let task_id = required_string(&call.params, "task_id", "get")?;
                let record = self
                    .registry
                    .get(session_id, &task_id)
                    .map_err(map_loom_error)?;
                serde_json::to_value(record).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "read_output" => {
                let task_id = required_string(&call.params, "task_id", "read_output")?;
                let cursor = optional_u64(&call.params, "cursor")?;
                let wait_ms = optional_u64(&call.params, "wait_ms")?
                    .map(|raw| raw.min(loom_tasks::MAX_TASK_READ_WAIT_MS));
                let max_bytes = optional_u64(&call.params, "max_bytes")?
                    .map(|raw| usize::try_from(raw).unwrap_or(usize::MAX));
                let read = tokio::select! {
                    biased;
                    _ = call.cancel.cancelled() => return Err(ServiceError::Cancelled),
                    res = self
                        .registry
                        .read_output(session_id, &task_id, cursor, wait_ms, max_bytes) => {
                        res.map_err(map_loom_error)?
                    }
                };
                serde_json::to_value(read).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "stop" | "cancel" => {
                let task_id = required_string(&call.params, "task_id", &call.method)?;
                let snapshot = tokio::select! {
                    biased;
                    _ = call.cancel.cancelled() => return Err(ServiceError::Cancelled),
                    res = self.registry.stop(session_id, &task_id) => res.map_err(map_loom_error)?,
                };
                serde_json::to_value(snapshot)
                    .map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "send_input" => {
                let task_id = required_string(&call.params, "task_id", "send_input")?;
                let data = required_string_allow_empty(&call.params, "data", "send_input")?;
                self.registry
                    .send_input(session_id, &task_id, data.as_bytes())
                    .map_err(map_loom_error)?;
                Ok(json!({ "ok": true }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown tasks method `{other}`"
            ))),
        }
    }
}

/// Bridges [`HookEvent::TaskSpawned`], [`HookEvent::TaskProgress`], and
/// [`HookEvent::TaskEnded`] emitted by a [`TaskRegistry`] into
/// [`CompositeExtensionHost`] lifecycle dispatch using weak references so no
/// session/registry reference cycle is formed.
pub(crate) struct TaskLifecycleBridgeHook {
    host: Weak<CompositeExtensionHost>,
    scope_provider: Arc<dyn Fn() -> AbiExecutionScope + Send + Sync>,
}

impl TaskLifecycleBridgeHook {
    pub(crate) fn new(
        host: Weak<CompositeExtensionHost>,
        _session_id_shared: Arc<Mutex<String>>,
        scope_provider: Arc<dyn Fn() -> AbiExecutionScope + Send + Sync>,
    ) -> Self {
        Self {
            host,
            scope_provider,
        }
    }
}

#[async_trait]
impl Hook for TaskLifecycleBridgeHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        let (event_session_id, lifecycle) = match event {
            HookEvent::TaskSpawned {
                session_id,
                task_id,
            } => (
                session_id.as_deref(),
                LifecycleEvent::TaskSpawned {
                    task_id: task_id.clone(),
                },
            ),
            HookEvent::TaskProgress {
                session_id,
                task_id,
                detail,
            } => (
                session_id.as_deref(),
                LifecycleEvent::TaskProgress {
                    task_id: task_id.clone(),
                    detail: detail.clone(),
                },
            ),
            HookEvent::TaskEnded {
                session_id,
                task_id,
                status,
            } => (
                session_id.as_deref(),
                LifecycleEvent::TaskEnded {
                    task_id: task_id.clone(),
                    status: status.clone(),
                },
            ),
            _ => return Ok(()),
        };
        let Some(host) = self.host.upgrade() else {
            return Ok(());
        };
        // Snapshot scope once so the ownership check and dispatched scope share
        // the exact same session id across concurrent `switch_session`.
        let scope = (self.scope_provider)();
        if event_session_id != Some(scope.session_id.as_str()) {
            return Ok(());
        }
        let _ = host.dispatch_lifecycle(lifecycle, scope).await;
        Ok(())
    }
}

fn required_string(params: &Value, field: &str, method: &str) -> Result<String, ServiceError> {
    match params.get(field) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(ServiceError::InvalidParams(format!(
            "tasks.{method} requires non-empty string `{field}`"
        ))),
    }
}

fn required_string_allow_empty(
    params: &Value,
    field: &str,
    method: &str,
) -> Result<String, ServiceError> {
    match params.get(field) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(ServiceError::InvalidParams(format!(
            "tasks.{method} requires string `{field}`"
        ))),
    }
}

fn optional_u64(params: &Value, field: &str) -> Result<Option<u64>, ServiceError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| ServiceError::InvalidParams(format!("`{field}` must be an integer"))),
    }
}

fn map_loom_error(error: LoomError) -> ServiceError {
    match error.kind {
        ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        ErrorKind::NotFound => ServiceError::NotFound(error.message),
        ErrorKind::Permission => ServiceError::OwnershipViolation(error.message),
        ErrorKind::Cancelled => ServiceError::Cancelled,
        _ => ServiceError::Internal(error.message),
    }
}
