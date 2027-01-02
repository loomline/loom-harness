//! Session-control ABI service (`session_control`) backed by
//! [`DefaultInputAdmissionService`] and a drainable control request queue.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, SERVICE_SESSION_CONTROL, SESSION_CONTROL, SESSION_HANDOFF, ServiceCall,
    ServiceError, ServiceHandler,
};
use loom_ext_host::{DefaultInputAdmissionService, SessionControlRequest};
use serde_json::{Value, json};

/// Injectable callback handling `session_control.handoff`.
pub type SessionHandoffCallback = Arc<
    dyn Fn(AbiExecutionScope, Value) -> BoxFuture<'static, Result<Value, ServiceError>>
        + Send
        + Sync,
>;

const DEFAULT_WAIT_FOR_IDLE_MS: u64 = 5_000;

tokio::task_local! {
    static ACTIVE_TURN_CALLBACK_SESSION: String;
}

/// Runs `fut` marked as executing inside an active turn callback for
/// `session_id` so reentrant `session_control.wait_for_idle` fails closed
/// instead of deadlocking.
pub async fn scope_turn_callback<F, T>(session_id: String, fut: F) -> T
where
    F: Future<Output = T>,
{
    ACTIVE_TURN_CALLBACK_SESSION.scope(session_id, fut).await
}

fn is_reentrant_wait(session_id: &str) -> bool {
    ACTIVE_TURN_CALLBACK_SESSION
        .try_with(|current| current == session_id)
        .unwrap_or(false)
}

/// Queued control request stamped with the issuing extension identity,
/// generation, and target session id for apply-time revalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedControlRequest {
    pub extension_id: String,
    pub generation: u64,
    pub session_id: String,
    pub request: SessionControlRequest,
}

/// Host [`ServiceHandler`] implementing `SERVICE_SESSION_CONTROL`.
pub struct RuntimeSessionControlService {
    admission: Arc<DefaultInputAdmissionService>,
    active_cancels: RwLock<HashMap<String, CancellationToken>>,
    queue: Mutex<VecDeque<QueuedControlRequest>>,
    handoff_callback: RwLock<Option<SessionHandoffCallback>>,
}

impl RuntimeSessionControlService {
    pub fn new(admission: Arc<DefaultInputAdmissionService>) -> Self {
        Self {
            admission,
            active_cancels: RwLock::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            handoff_callback: RwLock::new(None),
        }
    }

    /// Installs or clears the callback invoked by `session_control.handoff`.
    pub fn set_handoff_callback(&self, callback: Option<SessionHandoffCallback>) {
        *self
            .handoff_callback
            .write()
            .unwrap_or_else(|e| e.into_inner()) = callback;
    }

    pub fn with_handoff_callback(self, callback: SessionHandoffCallback) -> Self {
        self.set_handoff_callback(Some(callback));
        self
    }

    pub fn set_active_cancel(&self, session_id: impl Into<String>, cancel: CancellationToken) {
        self.active_cancels
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.into(), cancel);
    }

    pub fn clear_active_cancel(&self, session_id: &str) {
        self.active_cancels
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Cancels the active turn token registered for `session_id`, if any.
    pub fn abort_session(&self, session_id: &str) -> bool {
        let cancel = self
            .active_cancels
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned();
        if let Some(cancel) = cancel {
            cancel.cancel();
            true
        } else {
            false
        }
    }

    pub fn take_control_request(&self) -> Option<QueuedControlRequest> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    pub fn take_control_requests(&self) -> Vec<QueuedControlRequest> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    /// Drains queued control requests for `session_id`, retaining other
    /// sessions' entries in FIFO order.
    pub fn take_control_requests_for_session(&self, session_id: &str) -> Vec<QueuedControlRequest> {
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

    pub fn clear_control_requests(&self) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn clear_control_requests_for_session(&self, session_id: &str) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|item| item.session_id != session_id);
    }

    fn enqueue(&self, call: &ServiceCall, request: SessionControlRequest) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(QueuedControlRequest {
                extension_id: call.extension_id.clone(),
                generation: call.generation,
                session_id: call.scope.session_id.clone(),
                request,
            });
    }
}

#[async_trait]
impl ServiceHandler for RuntimeSessionControlService {
    fn service_name(&self) -> &str {
        SERVICE_SESSION_CONTROL
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "handoff" => Some(SESSION_HANDOFF),
            _ => Some(SESSION_CONTROL),
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let session_id = &call.scope.session_id;
        match call.method.as_str() {
            "is_idle" => {
                let idle = self.admission.is_idle(session_id);
                Ok(json!({ "is_idle": idle }))
            }
            "wait_for_idle" => {
                let timeout_ms = match call.params.get("timeout_ms") {
                    None | Some(Value::Null) => DEFAULT_WAIT_FOR_IDLE_MS,
                    Some(Value::Number(num)) => num
                        .as_u64()
                        .or_else(|| {
                            num.as_f64()
                                .filter(|v| v.is_finite() && *v >= 0.0)
                                .map(|v| v as u64)
                        })
                        .ok_or_else(|| {
                            ServiceError::InvalidParams(
                                "session_control.wait_for_idle `timeout_ms` must be non-negative"
                                    .to_string(),
                            )
                        })?,
                    Some(_) => {
                        return Err(ServiceError::InvalidParams(
                            "session_control.wait_for_idle `timeout_ms` must be a number"
                                .to_string(),
                        ));
                    }
                };
                if self.admission.activity(session_id).active_turn && is_reentrant_wait(session_id)
                {
                    return Err(ServiceError::InvalidParams(
                        "reentrant wait_for_idle inside an active turn would deadlock".to_string(),
                    ));
                }
                let idle = self
                    .admission
                    .wait_for_idle(session_id, Duration::from_millis(timeout_ms))
                    .await;
                Ok(Value::Bool(idle))
            }
            "abort" => {
                let aborted = self.abort_session(session_id);
                Ok(json!({ "ok": true, "aborted": aborted }))
            }
            "compact" => {
                let instructions = optional_non_empty(&call.params, "instructions", "compact")?;
                self.enqueue(&call, SessionControlRequest::Compact { instructions });
                Ok(json!({ "ok": true }))
            }
            "fork" => {
                let entry_id = optional_non_empty(&call.params, "entry_id", "fork")?;
                self.enqueue(&call, SessionControlRequest::Fork { entry_id });
                Ok(json!({ "ok": true }))
            }
            "switch_session" => {
                let target = required_non_empty(&call.params, "session_id", "switch_session")?;
                self.enqueue(
                    &call,
                    SessionControlRequest::SwitchSession { session_id: target },
                );
                Ok(json!({ "ok": true }))
            }
            "navigate_tree" => {
                let entry_id = required_non_empty(&call.params, "entry_id", "navigate_tree")?;
                self.enqueue(&call, SessionControlRequest::NavigateTree { entry_id });
                Ok(json!({ "ok": true }))
            }
            "rename" => {
                let title = required_non_empty(&call.params, "title", "rename")?;
                self.enqueue(&call, SessionControlRequest::Rename { title });
                Ok(json!({ "ok": true }))
            }
            "reload" => {
                self.enqueue(&call, SessionControlRequest::Reload);
                Ok(json!({ "ok": true }))
            }
            "shutdown" => {
                self.enqueue(&call, SessionControlRequest::Shutdown);
                Ok(json!({ "ok": true }))
            }
            "handoff" => {
                let callback = self
                    .handoff_callback
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .ok_or_else(|| ServiceError::ServiceUnavailable {
                        service: format!("{SERVICE_SESSION_CONTROL}.handoff"),
                    })?;
                callback(call.scope, call.params).await
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown session_control method `{other}`"
            ))),
        }
    }
}

fn required_non_empty(params: &Value, field: &str, method: &str) -> Result<String, ServiceError> {
    match params.get(field) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(ServiceError::InvalidParams(format!(
            "session_control.{method} requires non-empty string `{field}`"
        ))),
    }
}

fn optional_non_empty(
    params: &Value,
    field: &str,
    method: &str,
) -> Result<Option<String>, ServiceError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        _ => Err(ServiceError::InvalidParams(format!(
            "session_control.{method} `{field}` must be a non-empty string"
        ))),
    }
}
