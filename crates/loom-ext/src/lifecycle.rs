//! Session mutation hooks and guarded host session control operations.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};

use crate::capability::SESSION_CONTROL;
use crate::context::ExtensionContext;
use crate::event::Generation;
use crate::registry::ExtensionSnapshot;

/// Session-level mutation that can be vetoed by registered extension handlers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionMutation {
    Switch { target_entry_id: String },
    Fork { from_entry_id: String },
    Tree { target_entry_id: String },
}

/// Decision returned by a [`SessionMutationHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMutationDecision {
    Continue,
    Veto(String),
}

/// Extension hook consulted before a host mutates the active session.
#[async_trait]
pub trait SessionMutationHandler: Send + Sync {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        ctx: &ExtensionContext,
    ) -> Result<SessionMutationDecision, LoomError>;
}

#[derive(Clone)]
pub(crate) struct RegisteredSessionMutationEntry {
    pub(crate) handler: Arc<dyn SessionMutationHandler>,
    pub(crate) context: ExtensionContext,
}

/// Runs registered session mutation handlers in registration order. A veto or
/// handler error fails closed with an invalid-request error. The first veto
/// stops evaluation so later handlers do not observe a rejected mutation.
pub async fn check_session_mutation(
    snapshot: &ExtensionSnapshot,
    mutation: &SessionMutation,
) -> Result<(), LoomError> {
    for entry in snapshot.session_mutations.iter() {
        let reason = match entry
            .handler
            .before_mutation(mutation, &entry.context)
            .await
        {
            Ok(SessionMutationDecision::Continue) => continue,
            Ok(SessionMutationDecision::Veto(reason)) => reason,
            Err(error) => error.message,
        };
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "session mutation vetoed by extension `{}`: {reason}",
                entry.context.extension_id()
            ),
        ));
    }
    Ok(())
}

/// Host-owned session operations exposed to capability-gated extensions. The
/// host application implements the operations; defaults fail closed so mocks
/// need only override the operations they exercise.
pub trait SessionControlSink: Send + Sync {
    fn is_idle(&self) -> bool {
        false
    }

    fn wait_for_idle(&self, timeout: Duration) -> bool {
        let _ = timeout;
        false
    }

    fn abort(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Err(unsupported_session_operation("abort"))
    }

    fn compact(
        &self,
        _extension: &str,
        _generation: Generation,
        _instructions: Option<&str>,
    ) -> Result<(), LoomError> {
        Err(unsupported_session_operation("compact"))
    }

    fn fork(
        &self,
        _extension: &str,
        _generation: Generation,
        _entry_id: Option<&str>,
    ) -> Result<(), LoomError> {
        Err(unsupported_session_operation("fork"))
    }

    fn switch_session(
        &self,
        _extension: &str,
        _generation: Generation,
        _session_id: &str,
    ) -> Result<(), LoomError> {
        Err(unsupported_session_operation("switch_session"))
    }

    fn navigate_tree(
        &self,
        _extension: &str,
        _generation: Generation,
        _entry_id: &str,
    ) -> Result<(), LoomError> {
        Err(unsupported_session_operation("navigate_tree"))
    }

    fn reload(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Err(unsupported_session_operation("reload"))
    }

    fn shutdown(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Err(unsupported_session_operation("shutdown"))
    }
}

fn unsupported_session_operation(operation: &str) -> LoomError {
    LoomError::new(
        ErrorKind::Config,
        format!("session operation `{operation}` is not supported by this session control sink"),
    )
}

fn empty_argument(field: &str) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("{field} must not be empty"),
    )
}

fn require_non_empty<'a>(field: &str, value: &'a str) -> Result<&'a str, LoomError> {
    if value.is_empty() {
        Err(empty_argument(field))
    } else {
        Ok(value)
    }
}

impl ExtensionContext {
    fn authorize_session_control(&self) -> Result<(), LoomError> {
        self.capabilities().require(SESSION_CONTROL)?;
        self.ensure_current()
    }

    fn require_session_control_sink(&self) -> Result<Arc<dyn SessionControlSink>, LoomError> {
        self.session_control_sink().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no session control sink",
                    self.extension_id()
                ),
            )
        })
    }

    pub fn is_idle(&self) -> Result<bool, LoomError> {
        self.authorize_session_control()?;
        let sink = self.require_session_control_sink()?;
        Ok(sink.is_idle())
    }

    /// Waits for the active session to become idle. An omitted timeout defaults
    /// to 5000 milliseconds.
    pub fn wait_for_idle(&self, timeout_ms: Option<u64>) -> Result<bool, LoomError> {
        self.authorize_session_control()?;
        let sink = self.require_session_control_sink()?;
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(5000));
        Ok(sink.wait_for_idle(timeout))
    }

    pub fn abort(&self) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        let sink = self.require_session_control_sink()?;
        sink.abort(self.extension_id().as_str(), self.generation())
    }

    pub fn compact(&self, instructions: Option<&str>) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        if let Some(instructions) = instructions {
            require_non_empty("compaction instructions", instructions)?;
        }
        let sink = self.require_session_control_sink()?;
        sink.compact(
            self.extension_id().as_str(),
            self.generation(),
            instructions,
        )
    }

    pub fn fork(&self, entry_id: Option<&str>) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        if let Some(entry_id) = entry_id {
            require_non_empty("fork entry_id", entry_id)?;
        }
        let sink = self.require_session_control_sink()?;
        sink.fork(self.extension_id().as_str(), self.generation(), entry_id)
    }

    pub fn switch_session(&self, session_id: &str) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        require_non_empty("session_id", session_id)?;
        let sink = self.require_session_control_sink()?;
        sink.switch_session(self.extension_id().as_str(), self.generation(), session_id)
    }

    pub fn navigate_tree(&self, entry_id: &str) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        require_non_empty("entry_id", entry_id)?;
        let sink = self.require_session_control_sink()?;
        sink.navigate_tree(self.extension_id().as_str(), self.generation(), entry_id)
    }

    pub fn reload(&self) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        let sink = self.require_session_control_sink()?;
        sink.reload(self.extension_id().as_str(), self.generation())
    }

    pub fn shutdown(&self) -> Result<(), LoomError> {
        self.authorize_session_control()?;
        let sink = self.require_session_control_sink()?;
        sink.shutdown(self.extension_id().as_str(), self.generation())
    }
}
