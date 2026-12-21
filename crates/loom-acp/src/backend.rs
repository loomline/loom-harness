//! Backend abstraction between the ACP server and an agent implementation.

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::AcpError;
use crate::protocol::{AcpEvent, AcpPromptBlock, AcpStopReason, RequestPermissionOutcome};

/// Synchronous callback used by a backend to stream updates and permission
/// requests while a prompt runs. The server binds the callback to the session.
pub type AcpEventSink = Arc<dyn Fn(AcpEvent) + Send + Sync>;

/// Agent implementation served over ACP.
///
/// The adapter core only depends on this trait. `AppClientBackend` bridges to
/// an app-server through `loom-app-client`; tests and other hosts can provide
/// their own backend without the internal protocol.
#[async_trait]
pub trait AcpBackend: Send + Sync {
    /// Create an agent session rooted at `cwd` and return its ACP session id.
    async fn create_session(&self, cwd: &str) -> Result<String, AcpError>;

    /// Whether [`AcpBackend::load_session`] is implemented.
    fn supports_load_session(&self) -> bool {
        false
    }

    /// Reattach to an existing session.
    async fn load_session(&self, session_id: &str, cwd: Option<&str>) -> Result<(), AcpError> {
        let _ = (session_id, cwd);
        Err(AcpError::unsupported("session/load"))
    }

    /// Run one prompt turn and return its terminal stop reason. Updates and
    /// permission requests are delivered through `events`.
    async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<AcpPromptBlock>,
        events: AcpEventSink,
    ) -> Result<AcpStopReason, AcpError>;

    /// Cancel the active turn for `session_id`, if any.
    async fn cancel(&self, session_id: &str) -> Result<(), AcpError>;

    /// Whether outbound permission requests can be resolved through
    /// [`AcpBackend::resolve_permission`].
    fn supports_permissions(&self) -> bool {
        false
    }

    /// Whether permission requests may offer the `allow_always` option. Only
    /// enable this when the backend can record a remembered approval rule;
    /// otherwise the client can select an option the backend rejects.
    fn supports_always_allow(&self) -> bool {
        false
    }

    /// Apply the client's answer to a permission request emitted by
    /// [`AcpEvent::PermissionRequest`].
    async fn resolve_permission(
        &self,
        interaction_id: &str,
        outcome: RequestPermissionOutcome,
    ) -> Result<(), AcpError> {
        let _ = (interaction_id, outcome);
        Err(AcpError::unsupported("session/request_permission"))
    }

    /// Cancel all active work and release backend resources. Called when the
    /// ACP connection ends.
    async fn shutdown(&self) -> Result<(), AcpError> {
        Ok(())
    }
}
