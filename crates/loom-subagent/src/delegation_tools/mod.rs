//! Reusable, host-neutral delegation tools backed by [`SubagentToolHost`].
//!
//! Secondary hosts can register, rename, wrap, or omit these tools without
//! depending on `loom-coding-agent`.

use async_trait::async_trait;
use loom_artifacts::ContextHandleRef;
use loom_core::{CancellationToken, ErrorKind, LoomError};

use crate::contracts::{ChildSessionSpec, ChildSummary, StopMode};
use crate::definition::SubagentDefinition;
use crate::runner::SubagentProgress;
use crate::runtime::{BackgroundHandle, SendInputOutcome, SubagentOutcome};

mod runtime_host;
mod tools;

pub use runtime_host::{
    ChildMessageDeliveryOptions, RuntimeSubagentToolHost, prepare_child_to_parent_message,
};
pub use tools::{DelegateTool, ListSubagentsTool, SendMessageTool, StopSubagentTool};

pub const SEND_MESSAGE_TOOL_NAME: &str = "send_message";
pub const STOP_SUBAGENT_TOOL_NAME: &str = "stop_subagent";
pub const LIST_SUBAGENTS_TOOL_NAME: &str = "list_subagents";

/// Object-safe seam backing the reusable delegation tools in `loom-subagent`.
#[async_trait]
pub trait SubagentToolHost: Send + Sync {
    fn definitions(&self) -> Vec<SubagentDefinition>;

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError>;

    fn parent_session_id(&self) -> String;

    fn default_background(&self) -> bool {
        false
    }

    /// Verify that `caller_session_id` is authorized to grant every handle in
    /// `context_refs` to a delegated child. Hosts with restricted child handle
    /// scopes override this to enforce fail-closed attenuation.
    fn authorize_context_refs(
        &self,
        _caller_session_id: &str,
        _context_refs: &[ContextHandleRef],
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError>;

    async fn delegate_background(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError>;

    /// Send input to an authorized target session. Queue by default
    /// (`steer == false`); interrupt in-flight work only when `steer == true`.
    async fn send_message(
        &self,
        caller_session_id: &str,
        target_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError>;

    /// Stop `child_session_id` and its descendant subtree using `Kill` mode.
    async fn stop_subtree(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError>;

    /// Stop `child_session_id` and its descendant subtree with an explicit
    /// [`StopMode`] (`Kill` or `Interrupt`).
    async fn stop_subtree_with_mode(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        mode: StopMode,
    ) -> Result<Vec<String>, LoomError> {
        match mode {
            StopMode::Kill => self.stop_subtree(caller_session_id, child_session_id).await,
            StopMode::Interrupt => Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "host does not support interrupt stop mode",
            )),
        }
    }

    /// List tracked children visible to `caller_session_id`.
    fn list_subagents(&self, caller_session_id: &str) -> Vec<ChildSummary>;

    /// Register an immutable, session-temporary subagent definition.
    /// Hosts that omit this capability keep the default unsupported error.
    async fn define_subagent(
        &self,
        _caller_session_id: &str,
        _definition: SubagentDefinition,
    ) -> Result<SubagentDefinition, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "host does not support define_subagent",
        ))
    }
}

#[cfg(test)]
mod tests;
