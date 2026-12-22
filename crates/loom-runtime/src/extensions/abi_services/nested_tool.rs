//! Nested tool ABI service (`nested_tool`) routed strictly by `scope.session_id`.

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

use async_trait::async_trait;
use loom_core::{
    Agent, ErrorKind, LoomError, NestedToolCallRecord, NestedToolLimits, NestedToolTracker,
};
use loom_ext::abi::{SERVICE_NESTED_TOOL, ServiceCall, ServiceError, ServiceHandler, TOOL_EXECUTE};
use serde_json::{Value, json};

/// Host [`ServiceHandler`] executing nested tool requests against the
/// [`Agent`] registered for `call.scope.session_id`.
///
/// Fails closed if no agent is registered for the calling session so subagent
/// scopes can never leak into the root agent. Depth is always derived
/// authoritatively from the tracker's active call state; caller-supplied JSON
/// `depth` fields are ignored.
pub struct RuntimeNestedToolService {
    agents: RwLock<HashMap<String, Agent>>,
    tracker: Mutex<NestedToolTracker>,
}

impl RuntimeNestedToolService {
    pub fn new() -> Self {
        Self::with_limits(NestedToolLimits::default())
    }

    pub fn with_limits(limits: NestedToolLimits) -> Self {
        Self {
            agents: RwLock::new(HashMap::new()),
            tracker: Mutex::new(NestedToolTracker::with_limits(limits)),
        }
    }

    pub fn register_agent(&self, session_id: impl Into<String>, agent: Agent) {
        self.agents
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.into(), agent);
    }

    pub fn unregister_agent(&self, session_id: &str) -> Option<Agent> {
        self.agents
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
    }

    /// Register an active host-trusted call id and its nesting depth (for
    /// example when starting a top-level or externally tracked tool call).
    pub fn register_active_call(&self, call_id: impl Into<String>, depth: usize) {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register_active_call(call_id, depth);
    }

    /// Unregister an active call id once it completes or aborts.
    pub fn unregister_active_call(&self, call_id: &str) {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unregister_active_call(call_id);
    }

    pub fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .records()
    }
}

impl Default for RuntimeNestedToolService {
    fn default() -> Self {
        Self::new()
    }
}

struct TrackedCallGuard<'a> {
    tracker: &'a Mutex<NestedToolTracker>,
    call_id: String,
    armed: bool,
}

impl<'a> TrackedCallGuard<'a> {
    fn new(tracker: &'a Mutex<NestedToolTracker>, call_id: String) -> Self {
        Self {
            tracker,
            call_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TrackedCallGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel(&self.call_id);
        }
    }
}

#[async_trait]
impl ServiceHandler for RuntimeNestedToolService {
    fn service_name(&self) -> &str {
        SERVICE_NESTED_TOOL
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(TOOL_EXECUTE)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "execute" | "execute_tool" => {
                if call.cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let tool_name = call
                    .params
                    .get("name")
                    .or_else(|| call.params.get("tool_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "nested_tool.execute requires non-empty `name`".to_string(),
                        )
                    })?;
                let arguments = call
                    .params
                    .get("arguments")
                    .or_else(|| call.params.get("args"))
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or_else(|| json!({}));
                let options = call.params.get("options");
                let parent_call_id = options
                    .and_then(|o| o.get("parent_call_id"))
                    .or_else(|| call.params.get("parent_call_id"))
                    .and_then(Value::as_str);

                let agent = self
                    .agents
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&call.scope.session_id)
                    .cloned()
                    .ok_or_else(|| ServiceError::ServiceUnavailable {
                        service: format!("nested_tool:{}", call.scope.session_id),
                    })?;

                let origin = agent.tool_origin(tool_name);
                let tracked = {
                    let tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
                    let max_depth = tracker.limits().max_depth;
                    let parent_depth = parent_call_id
                        .and_then(|id| tracker.active_depth(id))
                        .unwrap_or(0);
                    let next_depth = parent_depth.checked_add(1).ok_or_else(|| {
                        ServiceError::InvalidParams("nested tool depth overflow".to_string())
                    })?;
                    if next_depth >= max_depth {
                        return Err(ServiceError::InvalidParams(format!(
                            "nested tool depth limit {max_depth} exceeded at depth {next_depth}"
                        )));
                    }
                    tracker
                        .begin_for_parent(
                            parent_call_id,
                            0,
                            tool_name.to_string(),
                            arguments.clone(),
                            origin,
                        )
                        .map_err(map_loom_error)?
                };
                let mut guard = TrackedCallGuard::new(&self.tracker, tracked.call_id.clone());

                let child_cancel = call.cancel.child_token();
                let outcome = agent
                    .execute_nested_tool(
                        tool_name,
                        arguments,
                        Some(tracked.call_id.clone()),
                        tracked.depth,
                        child_cancel,
                    )
                    .await;
                guard.disarm();
                match outcome {
                    Ok(result) => {
                        self.tracker
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .finish(&tracked.call_id, &result);
                        serde_json::to_value(result)
                            .map_err(|err| ServiceError::Internal(err.to_string()))
                    }
                    Err(error) => {
                        self.tracker
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .cancel(&tracked.call_id);
                        Err(map_loom_error(error))
                    }
                }
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown nested_tool method `{other}`"
            ))),
        }
    }
}

fn map_loom_error(error: LoomError) -> ServiceError {
    match error.kind {
        ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        ErrorKind::NotFound => ServiceError::NotFound(error.message),
        ErrorKind::Cancelled => ServiceError::Cancelled,
        ErrorKind::Permission => ServiceError::ScopeDenied {
            capability: TOOL_EXECUTE.to_string(),
            reason: error.message,
        },
        _ => ServiceError::Internal(error.message),
    }
}
