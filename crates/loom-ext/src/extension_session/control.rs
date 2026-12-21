//! Session control requests emitted by extensions and idle/abort queries.

use std::time::{Duration, Instant};

use crate::{Generation, SessionControlSink};
use loom_core::{CancellationToken, ErrorKind, LoomError};

use super::{ExtensionRuntime, lock};

/// One validated session control request waiting for the host session.
///
/// Every request carries the issuing extension id and generation so hosts can
/// revalidate it at apply time; a control queued before a reload, disable, or
/// session reset must not execute against the new state.
#[derive(Debug, Clone)]
pub enum SessionControlRequest {
    Compact {
        extension: String,
        generation: Generation,
        instructions: Option<String>,
    },
    Fork {
        extension: String,
        generation: Generation,
        entry_id: Option<String>,
    },
    SwitchSession {
        extension: String,
        generation: Generation,
        session_id: String,
    },
    NavigateTree {
        extension: String,
        generation: Generation,
        entry_id: String,
    },
    Reload {
        extension: String,
        generation: Generation,
    },
    Shutdown {
        extension: String,
        generation: Generation,
    },
}

impl SessionControlRequest {
    pub fn extension(&self) -> &str {
        match self {
            Self::Compact { extension, .. }
            | Self::Fork { extension, .. }
            | Self::SwitchSession { extension, .. }
            | Self::NavigateTree { extension, .. }
            | Self::Reload { extension, .. }
            | Self::Shutdown { extension, .. } => extension,
        }
    }

    pub fn generation(&self) -> Generation {
        match self {
            Self::Compact { generation, .. }
            | Self::Fork { generation, .. }
            | Self::SwitchSession { generation, .. }
            | Self::NavigateTree { generation, .. }
            | Self::Reload { generation, .. }
            | Self::Shutdown { generation, .. } => *generation,
        }
    }
}

impl ExtensionRuntime {
    pub fn set_active_cancel(&self, cancel: Option<CancellationToken>) {
        *lock(&self.inner.active_cancel) = cancel;
    }

    /// Cancel the turn currently active on this session, if any.
    pub fn abort_active_turn(&self) -> bool {
        let cancel = lock(&self.inner.active_cancel).clone();
        match cancel {
            Some(cancel) => {
                cancel.cancel();
                true
            }
            None => false,
        }
    }

    pub fn is_idle(&self) -> bool {
        let (turn_active, wake_empty, taken_empty) = {
            let state = lock(&self.inner.state);
            (
                state.turn_active,
                state.wake_queue.is_empty(),
                state.taken_wakes.is_empty(),
            )
        };
        let background = self.external_background_summary();
        !turn_active
            && wake_empty
            && taken_empty
            && background.active == 0
            && background.queued == 0
            && self.active_job_count() == 0
            && self.queued_wake_count() == 0
            && lock(&self.inner.pending_requests).is_empty()
    }

    pub fn wait_for_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.is_idle() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    pub fn emit_session_control(&self, request: SessionControlRequest) {
        lock(&self.inner.session_control_requests).push_back(request);
    }

    pub fn take_session_control_request(&self) -> Option<SessionControlRequest> {
        lock(&self.inner.session_control_requests).pop_front()
    }

    /// Pops the next queued control whose issuing extension is still loaded,
    /// enabled, and at the current generation, dropping stale requests. Hosts
    /// call this at apply time so a control queued before a reload, disable,
    /// or session reset never executes.
    pub fn take_applyable_session_control_request(&self) -> Option<SessionControlRequest> {
        loop {
            let request = self.take_session_control_request()?;
            match self.validate_control(request.extension(), request.generation()) {
                Ok(()) => return Some(request),
                Err(_) => {
                    tracing::debug!(
                        extension = request.extension(),
                        generation = %request.generation(),
                        "dropping stale extension session control request"
                    );
                }
            }
        }
    }

    fn validate_control(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.validate_loaded_for_job(extension, generation)
    }
}

fn reject_empty(field: &str, value: &str) -> Result<(), LoomError> {
    if value.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("{field} must not be empty"),
        ));
    }
    Ok(())
}

impl SessionControlSink for ExtensionRuntime {
    fn is_idle(&self) -> bool {
        ExtensionRuntime::is_idle(self)
    }

    fn wait_for_idle(&self, timeout: Duration) -> bool {
        ExtensionRuntime::wait_for_idle(self, timeout)
    }

    fn abort(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        self.abort_active_turn();
        Ok(())
    }

    fn compact(
        &self,
        extension: &str,
        generation: Generation,
        instructions: Option<&str>,
    ) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        if let Some(instructions) = instructions {
            reject_empty("compaction instructions", instructions)?;
        }
        self.emit_session_control(SessionControlRequest::Compact {
            extension: extension.to_string(),
            generation,
            instructions: instructions.map(str::to_string),
        });
        Ok(())
    }

    fn fork(
        &self,
        extension: &str,
        generation: Generation,
        entry_id: Option<&str>,
    ) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        if let Some(entry_id) = entry_id {
            reject_empty("fork entry_id", entry_id)?;
        }
        self.emit_session_control(SessionControlRequest::Fork {
            extension: extension.to_string(),
            generation,
            entry_id: entry_id.map(str::to_string),
        });
        Ok(())
    }

    fn switch_session(
        &self,
        extension: &str,
        generation: Generation,
        session_id: &str,
    ) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        reject_empty("session_id", session_id)?;
        self.emit_session_control(SessionControlRequest::SwitchSession {
            extension: extension.to_string(),
            generation,
            session_id: session_id.to_string(),
        });
        Ok(())
    }

    fn navigate_tree(
        &self,
        extension: &str,
        generation: Generation,
        entry_id: &str,
    ) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        reject_empty("entry_id", entry_id)?;
        self.emit_session_control(SessionControlRequest::NavigateTree {
            extension: extension.to_string(),
            generation,
            entry_id: entry_id.to_string(),
        });
        Ok(())
    }

    fn reload(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        self.emit_session_control(SessionControlRequest::Reload {
            extension: extension.to_string(),
            generation,
        });
        Ok(())
    }

    fn shutdown(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.validate_control(extension, generation)?;
        self.emit_session_control(SessionControlRequest::Shutdown {
            extension: extension.to_string(),
            generation,
        });
        Ok(())
    }
}
