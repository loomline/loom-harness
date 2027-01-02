//! Settled dispatch, extension control requests, and session switching for
//! [`RuntimeSession`].

#[cfg(feature = "extensions")]
use std::sync::Arc;

use loom_core::{AgentEndReason, ErrorKind, LoomError};
use loom_ext::abi::SessionControlRequest;
#[cfg(feature = "extensions")]
use loom_ext::abi::{LifecycleEvent, SessionMutation, SessionStartReason};

use super::super::RuntimeSession;
use super::super::activation;
use super::super::recovery;
use super::super::transition::SessionTransition;

impl RuntimeSession {
    /// Dispatch `agent_settled` handlers when idle and return how many new wake
    /// inputs were queued.
    pub async fn dispatch_settled(
        &mut self,
        trigger: &str,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) -> Result<usize, LoomError> {
        let max_wakes = self.services.max_settled_wake_continuations();
        if self.settled_wake_continuations >= max_wakes {
            tracing::debug!(
                session_id = %self.session_id,
                used = self.settled_wake_continuations,
                max = max_wakes,
                "skipping agent_settled dispatch: cross-wake settle budget exhausted"
            );
            return Ok(0);
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let before_queued = self.extension_controller.as_ref().map_or(0, |controller| {
                controller.admitter.queued_wake_count(&self.session_id)
            });
            let mut scope = self.main_scope();
            scope.trigger = Some(trigger.to_string());
            let branch = self.load_session()?.leaf.clone();
            host.dispatch_lifecycle(
                LifecycleEvent::AgentSettled {
                    branch,
                    reason,
                    error,
                },
                scope,
            )
            .await?;
            let after_queued = self.extension_controller.as_ref().map_or(0, |controller| {
                controller.admitter.queued_wake_count(&self.session_id)
            });
            let newly_queued = after_queued.saturating_sub(before_queued);
            if newly_queued > 0 {
                self.settled_wake_continuations = self.settled_wake_continuations.saturating_add(1);
            }
            return Ok(newly_queued);
        }
        #[cfg(not(feature = "extensions"))]
        let _ = (trigger, reason, error);
        Ok(0)
    }

    /// Apply queued extension session controls in order. Stale controls or
    /// controls targeting another session are dropped at apply time.
    pub async fn process_extension_control_requests(&mut self) -> Result<(), LoomError> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = self.extension_controller.clone() {
            let requests = controller
                .session_control
                .take_control_requests_for_session(&self.session_id);
            for item in requests {
                let current_generation = controller.host.current_generation();
                if item.generation != current_generation || item.session_id != self.session_id {
                    tracing::debug!(
                        extension = %item.extension_id,
                        generation = item.generation,
                        current_generation,
                        session_id = %item.session_id,
                        "dropping stale extension session control request"
                    );
                    continue;
                }
                self.apply_extension_control_request(item.extension_id, item.request)
                    .await?;
            }
            let model_requests = controller
                .model_control
                .take_requests_for_session(&self.session_id);
            for item in model_requests {
                let current_generation = controller.host.current_generation();
                if item.generation != current_generation || item.session_id != self.session_id {
                    tracing::debug!(
                        extension = %item.extension_id,
                        generation = item.generation,
                        current_generation,
                        session_id = %item.session_id,
                        "dropping stale extension model control request"
                    );
                    continue;
                }
                match item.request {
                    crate::extensions::ModelControlRequest::SetModel { model } => {
                        self.switch_model(&model)?;
                    }
                    crate::extensions::ModelControlRequest::SetThinkingLevel { thinking_level } => {
                        self.set_thinking_level(&thinking_level)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Apply one validated extension session control request.
    pub async fn apply_extension_control_request(
        &mut self,
        extension_id: String,
        request: SessionControlRequest,
    ) -> Result<(), LoomError> {
        match request {
            SessionControlRequest::Compact { instructions } => {
                if let Err(error) = self
                    .compact_with_options_and_cancel(
                        true,
                        instructions,
                        loom_core::CancellationToken::new(),
                    )
                    .await
                {
                    tracing::warn!(
                        extension = %extension_id,
                        error = %error,
                        "extension compact request failed"
                    );
                }
            }
            SessionControlRequest::Fork { entry_id } => {
                let target = match entry_id {
                    Some(entry_id) => Some(entry_id),
                    None => match self.load_session() {
                        Ok(session) => session.leaf,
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
                        .fork_with_cancel(&target, loom_core::CancellationToken::new())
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
                self.switch_session(&session_id).await?;
            }
            SessionControlRequest::NavigateTree { entry_id } => {
                let _ = self.switch_leaf(&entry_id, false).await?;
            }
            SessionControlRequest::Rename { title } => {
                let _ = self.set_session_name(&title)?;
            }
            SessionControlRequest::Reload => {
                self.reload_extensions();
            }
            SessionControlRequest::Shutdown => {
                #[cfg(feature = "extensions")]
                if let Some(controller) = &self.extension_controller {
                    controller.clear_session(&self.session_id).await;
                    controller.admitter.set_shutdown(&self.session_id, true);
                }
            }
        }
        Ok(())
    }

    /// Apply queued extension controls after an operation while preserving the
    /// operation's own error. A control error surfaces only when the operation
    /// itself succeeded.
    pub async fn process_controls_keep_result<T>(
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

    /// Run the settled sequence used by backend hosts: apply queued controls,
    /// emit `agent_settled` when idle, then apply any controls emitted during
    /// settlement.
    pub async fn notify_settled(
        &mut self,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) {
        if let Err(control) = self.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed before settled dispatch"
            );
        }
        if !self.is_session_idle() {
            return;
        }
        let trigger = self.last_trigger();
        if let Err(settled) = self.dispatch_settled(&trigger, reason, error).await {
            tracing::warn!(
                error = %settled,
                "extension settled dispatch failed"
            );
        }
        if let Err(control) = self.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed after settled dispatch"
            );
        }
    }

    /// Switch the session log targeted by this runtime to another persisted
    /// session id after running extension switch mutation checks.
    pub async fn switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        self.validate_switch_session(session_id)?;
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            host.check_session_mutation(
                &SessionMutation::Switch {
                    target_entry_id: session_id.to_string(),
                },
                &scope,
            )
            .await?;
        }
        let old_id = self.session_id.clone();
        self.apply_switch_session(session_id)?;
        if session_id != old_id {
            self.notify_branch_changed(&old_id, None).await;
        }
        Ok(())
    }

    /// Synchronous variant of [`Self::switch_session`] for hosts whose
    /// extension lifecycle callbacks are synchronous.
    pub fn switch_session_sync(&mut self, session_id: &str) -> Result<(), LoomError> {
        self.validate_switch_session(session_id)?;
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            let target = session_id.to_string();
            crate::extensions::spec::block_on_runtime(async move {
                host.check_session_mutation(
                    &SessionMutation::Switch {
                        target_entry_id: target,
                    },
                    &scope,
                )
                .await
            })?;
        }
        let old_id = self.session_id.clone();
        self.apply_switch_session(session_id)?;
        if session_id != old_id {
            self.notify_branch_changed_sync(&old_id, None);
        }
        Ok(())
    }

    fn validate_switch_session(&self, session_id: &str) -> Result<(), LoomError> {
        if session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "session id must not be empty",
            ));
        }
        self.store.load(session_id)?;
        Ok(())
    }

    fn apply_switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        let prev_mode = self.live_permission_mode();
        self.permission_mode = prev_mode.clone();
        let old_id = self.session_id.clone();
        let target_session = self.store.load(session_id)?;
        let new_branch_id = if target_session.branch_id.is_empty() {
            loom_session::DEFAULT_BRANCH_ID.to_string()
        } else {
            target_session.branch_id.clone()
        };
        let old_branch_id = self.branch_id.clone();
        let old_lease = self.writer_lease.get();
        let new_lease = if session_id == old_id {
            old_lease.clone()
        } else {
            recovery::acquire_session_lease(
                self.raw_store.as_ref(),
                session_id,
                self.services.acquire_writer_lease(),
                false,
            )?
        };
        let old_trigger = self.last_trigger();
        let old_groups = self.activated_groups.clone();
        let old_tools = self.activated_tools.clone();
        let old_toolkit = self.toolkit.clone();
        let old_settled_wake_continuations = self.settled_wake_continuations;
        if let Some(hook) = &self.hook_config.lifecycle.session_switch_hook {
            hook.before_switch(&old_id, session_id);
        }
        self.session_id = session_id.to_string();
        self.branch_id = new_branch_id;
        self.writer_lease.set(new_lease.clone());
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = self.session_id.clone();
        self.set_last_trigger("resume");
        if session_id != old_id {
            self.restore_permission_mode_from_session(&target_session);
            let (target_groups, target_tools) =
                activation::read_persisted_activation(&target_session);
            self.activated_groups = target_groups;
            self.activated_tools = target_tools;
            self.toolkit = loom_core::Toolkit::new(Vec::new(), Vec::new());
            self.settled_wake_continuations = 0;
        }
        if let Err(error) = self.rebuild_agent() {
            self.permission_mode = prev_mode.clone();
            self.live_permissions.set_mode(prev_mode);
            self.session_id = old_id.clone();
            self.branch_id = old_branch_id;
            self.writer_lease.set(old_lease);
            if session_id != old_id
                && let Some(lease) = new_lease
            {
                let _ = self.raw_store.release_writer(&lease);
            }
            *self
                .session_id_shared
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = old_id.clone();
            self.activated_groups = old_groups;
            self.activated_tools = old_tools;
            self.toolkit = old_toolkit;
            self.settled_wake_continuations = old_settled_wake_continuations;
            self.set_last_trigger(old_trigger);
            if let Some(hook) = &self.hook_config.lifecycle.session_switch_hook {
                hook.on_rollback(&old_id);
            }
            let _ = self.rebuild_agent();
            return Err(error);
        }
        if session_id != old_id
            && let Some(lease) = old_lease
        {
            let _ = self.raw_store.release_writer(&lease);
        }
        #[cfg(feature = "mcp")]
        if let Some(mcp) = &mut self.mcp
            && mcp.shutdown_extension_servers()
        {
            let _ = self.rebuild_agent();
        }
        if session_id != old_id {
            self.apply_transition(SessionTransition::SwitchSession);
        } else {
            self.skill_load_cache.clear();
            self.steer_router.reset();
            let _ = self.model_switch_slot.take();
        }
        #[cfg(feature = "extensions")]
        {
            if let Some(controller) = &self.extension_controller {
                if session_id != old_id {
                    let controller_owned = Arc::clone(controller);
                    let old_id_owned = old_id.clone();
                    crate::extensions::spec::block_on_runtime(async move {
                        controller_owned.clear_session(&old_id_owned).await;
                    });
                    controller
                        .ui
                        .reset_descriptors_for_session(&self.session_id);
                }
                controller.admitter.set_local_user_pending(false);
            }
            if let Some(host) = &self.composite_host {
                let host = Arc::clone(host);
                let scope = self.main_scope();
                let target_id = self.session_id.clone();
                let _ = crate::extensions::spec::block_on_runtime(async move {
                    host.dispatch_lifecycle(
                        LifecycleEvent::SessionStart {
                            reason: SessionStartReason::Switch,
                            session_id: Some(target_id),
                        },
                        scope,
                    )
                    .await
                });
            }
        }
        self.sync_extension_runtime_context();
        Ok(())
    }
}
