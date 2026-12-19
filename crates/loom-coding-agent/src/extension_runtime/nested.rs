//! Host nested-tool executor backed by an agent slot.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{Agent, ErrorKind, LoomError, ToolResult};
use loom_ext::{Generation, NestedToolExecutor, NestedToolRequest};

use super::{ExtensionRuntime, lock};

pub(crate) type NestedAgentSlot = Arc<Mutex<Option<Agent>>>;

/// Executes `ctx.execute_tool` requests against one agent while sharing the
/// extension runtime's validation, tracker, and bounded record history.
pub(crate) struct NestedToolSink {
    runtime: ExtensionRuntime,
    agent: Arc<Mutex<Option<Agent>>>,
}

impl NestedToolSink {
    pub(crate) fn new(runtime: ExtensionRuntime, agent: NestedAgentSlot) -> Self {
        Self { runtime, agent }
    }
}

#[async_trait]
impl NestedToolExecutor for NestedToolSink {
    async fn execute_tool(
        &self,
        extension_id: &str,
        generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        self.runtime
            .validate_loaded_for_job(extension_id, generation)?;
        if request.cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let max_depth = lock(&self.runtime.inner.nested_tracker).limits().max_depth;
        if request.depth >= max_depth {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "nested tool depth limit {max_depth} exceeded at depth {}",
                    request.depth
                ),
            ));
        }
        let agent = lock(&self.agent).clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Internal,
                "nested tool execution has no active agent",
            )
        })?;
        let origin = agent.tool_origin(&request.tool_name);
        let call = {
            let tracker = lock(&self.runtime.inner.nested_tracker);
            tracker.begin(
                request.parent_call_id.as_deref(),
                request.depth,
                request.tool_name.clone(),
                request.arguments.clone(),
                origin,
            )?
        };
        let cancel = request.cancel.child_token();
        let outcome = agent
            .execute_nested_tool(
                &request.tool_name,
                request.arguments,
                Some(call.call_id.clone()),
                request.depth,
                cancel,
            )
            .await;
        match outcome {
            Ok(result) => {
                lock(&self.runtime.inner.nested_tracker).finish(&call.call_id, &result);
                Ok(result)
            }
            Err(error) => {
                lock(&self.runtime.inner.nested_tracker).cancel(&call.call_id);
                Err(error)
            }
        }
    }
}

#[async_trait]
impl NestedToolExecutor for ExtensionRuntime {
    async fn execute_tool(
        &self,
        extension_id: &str,
        generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        let sink = NestedToolSink::new(self.clone(), self.nested_agent_slot());
        sink.execute_tool(extension_id, generation, request).await
    }
}
