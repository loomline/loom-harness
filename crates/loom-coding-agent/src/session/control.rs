//! Host-side session mutation hooks, session switching, and processing of
//! extension session-control requests.

use std::sync::{Arc, Mutex};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::SessionMutation;

use crate::extension_runtime::SessionControlRequest;
use crate::permission::PlanModeState;

use super::CodingSession;

const MAX_CONTROL_REQUESTS_PER_DRAIN: usize = 32;

impl CodingSession {
    fn check_session_mutation(&self, mutation: &SessionMutation) -> Result<(), LoomError> {
        if let Some(snapshot) = self.extension_runtime.snapshot() {
            futures::executor::block_on(loom_ext::check_session_mutation(
                snapshot.as_ref(),
                mutation,
            ))?;
        }
        Ok(())
    }

    pub(super) fn check_session_mutation_before_fork(
        &self,
        entry_id: &str,
    ) -> Result<(), LoomError> {
        self.check_session_mutation(&SessionMutation::Fork {
            from_entry_id: entry_id.to_string(),
        })
    }

    pub(super) fn check_session_mutation_before_tree(
        &self,
        entry_id: &str,
    ) -> Result<(), LoomError> {
        self.check_session_mutation(&SessionMutation::Tree {
            target_entry_id: entry_id.to_string(),
        })
    }

    /// Switch this session handle to an existing stored session. Extension
    /// `session_before_switch` hooks may veto the switch; on any error the
    /// current session identity and state remain unchanged.
    pub fn switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        if session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "session_id must not be empty",
            ));
        }
        self.store.load(session_id)?;
        self.check_session_mutation(&SessionMutation::Switch {
            target_entry_id: session_id.to_string(),
        })?;

        let old_id = self.session_id.clone();
        let old_plan = self.plan.clone();
        let old_groups = std::mem::take(&mut self.activated_groups);
        let old_pending = self.pending_steering.clone();
        let old_trigger = self.extension_runtime.last_trigger();

        let plan = PlanModeState::new(&self.workspace, session_id);
        self.session_id = session_id.to_string();
        self.plan = plan.clone();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = session_id.to_string();
        self.extension_runtime.reset_for_session();
        self.extension_runtime.set_last_trigger("resume");
        if let Err(error) = self.rebuild_state(session_id, &plan) {
            self.session_id = old_id.clone();
            self.plan = old_plan.clone();
            self.activated_groups = old_groups;
            self.pending_steering = old_pending;
            *self
                .session_id_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = old_id.clone();
            self.extension_runtime.reset_for_session();
            self.extension_runtime.set_last_trigger(old_trigger);
            let _ = self.rebuild_state(&old_id, &old_plan);
            return Err(error);
        }
        self.sync_extension_runtime_context();
        self.install_extension_event_emitter();
        self.refresh_subagent_context();
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        self.extension_runtime.mark_local_user_pending(false);
        self.reset_session_extension_state();
        Ok(())
    }

    /// Invalidate generation-bound ephemeral state and toast extensions that
    /// the active session identity changed so durable state can be rehydrated.
    pub(super) fn reset_session_extension_state(&self) {
        #[cfg(feature = "scripting")]
        if let Some(host) = self.extensions.as_ref() {
            host.clear_ephemeral();
            let _ = host.session_start(loom_script::SessionStartReason::Switch);
        }
        #[cfg(not(feature = "scripting"))]
        let _ = self;
    }

    /// Drain queued extension session-control requests and apply them in order.
    /// Session switches and tree navigation propagate errors; compaction and
    /// fork failures are logged so a single failed background action does not
    /// wedge the request queue.
    pub(crate) async fn process_extension_control_requests(&mut self) -> Result<(), LoomError> {
        for _ in 0..MAX_CONTROL_REQUESTS_PER_DRAIN {
            let Some(request) = self.extension_runtime.take_session_control_request() else {
                break;
            };
            self.apply_extension_control_request(request).await?;
        }
        Ok(())
    }

    async fn apply_extension_control_request(
        &mut self,
        request: SessionControlRequest,
    ) -> Result<(), LoomError> {
        match request {
            SessionControlRequest::Compact {
                extension,
                generation,
                instructions,
            } => {
                if let Err(error) = self
                    .compact_with_options_and_cancel(true, instructions, CancellationToken::new())
                    .await
                {
                    tracing::warn!(
                        extension = %extension,
                        generation = %generation,
                        error = %error,
                        "extension compact request failed"
                    );
                }
            }
            SessionControlRequest::Fork { entry_id } => {
                let target = match entry_id {
                    Some(entry_id) => Some(entry_id),
                    None => match self.load_session() {
                        Ok(session) => session.leaf.clone(),
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "extension fork request could not resolve the current leaf"
                            );
                            None
                        }
                    },
                };
                if let Some(target) = target
                    && let Err(error) = self
                        .fork_with_cancel(&target, CancellationToken::new())
                        .await
                {
                    tracing::warn!(
                        entry_id = %target,
                        error = %error,
                        "extension fork request failed"
                    );
                }
            }
            SessionControlRequest::SwitchSession { session_id } => {
                self.switch_session(&session_id)?;
            }
            SessionControlRequest::NavigateTree { entry_id } => {
                let _ = self.switch_leaf(&entry_id, false).await?;
            }
            SessionControlRequest::Reload => {
                self.reload_extensions();
            }
            SessionControlRequest::Shutdown => {
                self.extension_runtime.set_shutdown();
                self.extension_runtime.cancel_all_jobs();
                self.subagent.shutdown();
            }
        }
        Ok(())
    }

    /// Apply queued extension controls after an operation while preserving the
    /// operation's own error. A control error surfaces only when the operation
    /// itself succeeded.
    pub(super) async fn process_controls_keep_result<T>(
        &mut self,
        result: Result<T, LoomError>,
    ) -> Result<T, LoomError> {
        let controls = self.process_extension_control_requests().await;
        match (result, controls) {
            (Err(error), Err(control)) => {
                tracing::warn!(
                    error = %control,
                    "extension session control request failed"
                );
                Err(error)
            }
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(control)) => Err(control),
            (Ok(value), Ok(())) => Ok(value),
        }
    }
}
