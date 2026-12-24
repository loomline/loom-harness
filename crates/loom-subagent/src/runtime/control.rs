use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt;

use loom_core::HookEvent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::contracts::{
    ChildNotificationSink, ChildSessionLauncher, ChildSessionSpec, ChildState, ChildStatus,
    ChildSummary, SubAgentEvent,
};
use crate::definition::SubagentDefinition;
use crate::isolation::ChildJobGuard;
use crate::runner::{ChildAgentRunner, SubagentProgress};
use crate::semaphore::acquire_cancellable;

use super::background::{BackgroundRun, emit_background, run_background_attempt};
use super::{
    BackgroundAttempt, BackgroundChild, BackgroundChildRun, BackgroundHandle, RuntimeInner,
    SendAction, SendInputOutcome, SubAgentEventSink, SubagentRuntime, shutdown_error,
    spawner_missing_error, still_stopping_error, validate_background_cap, validate_depth,
    validate_limits,
};

impl SubagentRuntime {
    /// Start a delegation that runs on the configured task spawner and
    /// returns as soon as the child session has been launched and `Started`
    /// emitted. Only background children are tracked in the registry and
    /// controllable through [`Self::send_input`], [`Self::stop_child`], and
    /// [`Self::child_status`]; foreground delegations are not registered.
    ///
    /// The child holds a concurrency permit until its terminal state. The
    /// detached task uses its own cancellation token so parent-turn
    /// cancellation does not stop background children; use
    /// [`Self::stop_child`], [`Self::cancel_all_background`], or
    /// [`Self::shutdown`].
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_background(
        &self,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        mut spec: ChildSessionSpec,
        prompt: &str,
        definition: &SubagentDefinition,
        depth: usize,
        progress: Option<SubagentProgress>,
        events: Option<SubAgentEventSink>,
        notification_sink: ChildNotificationSink,
    ) -> Result<BackgroundHandle, LoomError> {
        validate_limits(&self.inner.limits)?;
        validate_background_cap(self.max_background_children())?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        definition.validate()?;
        validate_depth(&self.inner.limits, depth)?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        self.inner.check_background_capacity()?;
        let max_turns = definition.max_turns.unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = definition.timeout_ms.filter(|&ms| ms > 0);
        let permit = acquire_cancellable(&self.inner.semaphore, &self.inner.shutdown_cancel)
            .await
            .map_err(|_| shutdown_error())?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            drop(permit);
            return Err(shutdown_error());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec.clone()))
            .catch_unwind()
            .await
        {
            Ok(result) => result?,
            Err(_) => {
                drop(permit);
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent launcher panicked",
                ));
            }
        };
        let child_session_id = handle.child_session_id.clone();
        let setup = BackgroundChildRun {
            spec,
            runner,
            _launcher: launcher.clone(),
            sink: notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        let cancel = CancellationToken::new();
        let rollback = {
            let mut children = self.inner.lock_children();
            if self.inner.shutdown.load(Ordering::SeqCst) {
                Some(shutdown_error())
            } else if children.contains_key(&child_session_id) {
                Some(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("background child session `{child_session_id}` is already tracked"),
                ))
            } else {
                let cap = self.inner.max_background_children.load(Ordering::SeqCst);
                match RuntimeInner::reserve_child_slot(&mut children, cap) {
                    Err(error) => Some(error),
                    Ok(()) => {
                        let definition_name = {
                            let name = setup.spec.definition.name.trim();
                            (!name.is_empty()).then(|| name.to_string())
                        };
                        children.insert(
                            child_session_id.clone(),
                            BackgroundChild {
                                state: ChildState::Running,
                                parent_session_id: setup.spec.parent_session_id.clone(),
                                definition_name,
                                depth: setup.spec.depth,
                                name: setup.spec.name.clone(),
                                run_id: 1,
                                run_seq: 1,
                                stop_requested: false,
                                finishing: false,
                                cancel: Some(cancel.clone()),
                                setup: setup.clone(),
                                pending_resumes: VecDeque::new(),
                                resumable: false,
                            },
                        );
                        None
                    }
                }
            }
        };
        if let Some(error) = rollback {
            drop(permit);
            if let Some(jobs) = self.inner.extension_jobs() {
                let guard = ChildJobGuard::new(child_session_id.clone(), Some(jobs));
                let _ = guard.cancel_child_jobs().await;
            }
            let _ = AssertUnwindSafe(launcher.abort_child(&child_session_id))
                .catch_unwind()
                .await;
            return Err(error);
        }
        emit_background(
            &setup.events,
            SubAgentEvent::started(child_session_id.clone(), handle.mode),
        );
        self.inner
            .emit_hook_async(HookEvent::SubagentSpawned {
                child_session_id: child_session_id.clone(),
            })
            .await;
        let run = BackgroundRun::new(
            self.inner.clone(),
            child_session_id.clone(),
            1,
            setup,
            Some(permit),
        );
        let task_prompt = prompt.to_string();
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            spawner.spawn(Box::pin(async move {
                run_background_attempt(run, task_prompt, cancel, BackgroundAttempt::Initial).await;
            }));
        }));
        if spawned.is_err() {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "subagent task spawner panicked",
            ));
        }
        Ok(BackgroundHandle {
            child_session_id,
            state: ChildState::Running,
        })
    }

    /// Register an existing finished child session so a later
    /// [`Self::send_input`] cold-resumes it without spawning a new session.
    ///
    /// The entry starts in `Stopped` with no cancellation token and zeroed run
    /// ids; the first `send_input` starts a resume run via
    /// [`ChildAgentRunner::resume_child`]. Duplicate ids are rejected.
    #[allow(clippy::too_many_arguments)]
    pub fn register_resumable_child(
        &self,
        child_session_id: &str,
        spec: ChildSessionSpec,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        progress: Option<SubagentProgress>,
        events: Option<SubAgentEventSink>,
        notification_sink: ChildNotificationSink,
    ) -> Result<(), LoomError> {
        validate_limits(&self.inner.limits)?;
        validate_background_cap(self.max_background_children())?;
        if child_session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child session id must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        spec.definition.validate()?;
        let depth = spec.depth;
        validate_depth(&self.inner.limits, depth)?;
        let max_turns = spec
            .definition
            .max_turns
            .unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = spec.definition.timeout_ms.filter(|&ms| ms > 0);
        let setup = BackgroundChildRun {
            spec,
            runner,
            _launcher: launcher,
            sink: notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        self.insert_resumable_child(child_session_id, setup)
    }

    /// Rechecks shutdown and duplicate ids under the children lock after all
    /// fallible pre-admission work so a concurrent shutdown cannot admit an
    /// entry that will never be scheduled.
    pub(super) fn insert_resumable_child(
        &self,
        child_session_id: &str,
        setup: BackgroundChildRun,
    ) -> Result<(), LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        if children.contains_key(child_session_id) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("background child session `{child_session_id}` is already tracked"),
            ));
        }
        let cap = self.inner.max_background_children.load(Ordering::SeqCst);
        RuntimeInner::reserve_child_slot(&mut children, cap)?;
        let definition_name = {
            let name = setup.spec.definition.name.trim();
            (!name.is_empty()).then(|| name.to_string())
        };
        let parent_session_id = setup.spec.parent_session_id.clone();
        let depth = setup.spec.depth;
        let name = setup.spec.name.clone();
        children.insert(
            child_session_id.to_string(),
            BackgroundChild {
                state: ChildState::Stopped,
                parent_session_id,
                definition_name,
                depth,
                name,
                run_id: 0,
                run_seq: 0,
                stop_requested: false,
                finishing: false,
                cancel: None,
                setup,
                pending_resumes: VecDeque::new(),
                resumable: true,
            },
        );
        Ok(())
    }

    /// Send input to a tracked background child, discarding whether the input
    /// was steered into a running child or started a resume run.
    pub fn send_input(&self, child_session_id: &str, text: &str) -> Result<(), LoomError> {
        self.send_input_with_outcome(child_session_id, text)
            .map(|_| ())
    }

    /// Send input to a tracked background child and report how it was
    /// consumed.
    ///
    /// A running child receives the input through [`ChildAgentRunner::steer_child`]
    /// and returns [`SendInputOutcome::Steered`]. A finished child (completed,
    /// failed, or stopped) starts a new background run for the same child
    /// session via [`ChildAgentRunner::resume_child`] without launching a new
    /// session and returns [`SendInputOutcome::Resumed`]; `Started` is emitted
    /// again for each resumed run. When `steer_child` returns `false` the state
    /// is rechecked under the children lock: a finished child resumes
    /// immediately, while a child whose active run is still unwinding queues a
    /// resume that starts after the active run publishes its terminal state,
    /// and also reports [`SendInputOutcome::Resumed`].
    pub fn send_input_with_outcome(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendInputOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if text.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let mut action = self.prepare_send_action(child_session_id)?;
        if let SendAction::Steer(runner) = &action {
            let runner = runner.clone();
            let steered = std::panic::catch_unwind(AssertUnwindSafe(|| {
                runner.steer_child(child_session_id, text)
            }));
            match steered {
                Ok(Ok(true)) => return Ok(SendInputOutcome::Steered),
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        "subagent runner panicked while steering child",
                    ));
                }
                Ok(Ok(false)) => {
                    // The run may have finished or still be unwinding; recheck
                    // under the lock before choosing resume or queueing.
                    action = self.prepare_resend_action(child_session_id, text)?;
                }
            }
        }
        let (setup, run_id, cancel) = match action {
            SendAction::Resume {
                setup,
                run_id,
                cancel,
            } => (setup, run_id, cancel),
            SendAction::QueuedPending => return Ok(SendInputOutcome::Resumed),
            SendAction::Steer(_) => unreachable!("steer action handled above"),
        };
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        emit_background(
            &setup.events,
            SubAgentEvent::started(child_session_id.to_string(), setup.spec.mode),
        );
        self.inner.emit_hook_sync(HookEvent::SubagentSpawned {
            child_session_id: child_session_id.to_string(),
        });
        let run = BackgroundRun::new(
            self.inner.clone(),
            child_session_id.to_string(),
            run_id,
            *setup,
            None,
        );
        let task_text = text.to_string();
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            spawner.spawn(Box::pin(async move {
                run_background_attempt(run, task_text, cancel, BackgroundAttempt::Resume).await;
            }));
        }));
        if spawned.is_err() {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "subagent task spawner panicked",
            ));
        }
        Ok(SendInputOutcome::Resumed)
    }

    pub(super) fn prepare_send_action(
        &self,
        child_session_id: &str,
    ) -> Result<SendAction, LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let child = children.get_mut(child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        if child.finishing {
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            return Ok(SendAction::Steer(child.setup.runner.clone()));
        }
        if child.cancel.is_some() {
            // A stopped run has not finished unwinding yet; resuming now would
            // write the same child session concurrently.
            return Err(still_stopping_error(child_session_id));
        }
        self.prepare_resume_locked(child)
    }

    fn prepare_resend_action(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendAction, LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let child = children.get_mut(child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        if child.finishing {
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            if self.inner.spawner.is_none() {
                return Err(spawner_missing_error());
            }
            child.pending_resumes.push_back(text.to_string());
            return Ok(SendAction::QueuedPending);
        }
        if child.cancel.is_some() {
            return Err(still_stopping_error(child_session_id));
        }
        self.prepare_resume_locked(child)
    }

    fn prepare_resume_locked(&self, child: &mut BackgroundChild) -> Result<SendAction, LoomError> {
        if self.inner.spawner.is_none() {
            return Err(spawner_missing_error());
        }
        child.run_seq = child.run_seq.wrapping_add(1);
        let run_id = child.run_seq;
        child.run_id = run_id;
        let cancel = CancellationToken::new();
        child.state = ChildState::Running;
        child.stop_requested = false;
        child.cancel = Some(cancel.clone());
        child.resumable = false;
        Ok(SendAction::Resume {
            setup: Box::new(child.setup.clone()),
            run_id,
            cancel,
        })
    }

    /// Stop a running background child by cancelling its token and marking the
    /// terminal result silent: state becomes `Stopped` and no parent
    /// notification is emitted. Returns immediately without waiting for the
    /// child task to unwind.
    pub fn stop_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        let token = {
            let mut children = self.inner.lock_children();
            let child = children.get_mut(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if child.state != ChildState::Running {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is not running"),
                ));
            }
            child.stop_requested = true;
            child.state = ChildState::Stopped;
            child.pending_resumes.clear();
            child.cancel.clone()
        };
        if let Some(token) = token {
            token.cancel();
        }
        if let Some(jobs) = self.inner.extension_jobs() {
            let guard = ChildJobGuard::new(child_session_id, Some(jobs));
            let _ = guard.cancel_child_jobs_sync();
        }
        Ok(())
    }

    /// Current state of a tracked background child, or `None` for an unknown id.
    pub fn child_status(&self, child_session_id: &str) -> Option<ChildStatus> {
        let children = self.inner.lock_children();
        children.get(child_session_id).map(|child| ChildStatus {
            child_session_id: child_session_id.to_string(),
            state: child.state,
        })
    }

    /// Queue input for delivery at the next safe boundary when a child is
    /// running, or resume it immediately when finished.
    pub fn queue_input_with_outcome(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendInputOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if text.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        let action = self.prepare_resend_action(child_session_id, text)?;
        let (setup, run_id, cancel) = match action {
            SendAction::QueuedPending => return Ok(SendInputOutcome::Queued),
            SendAction::Resume {
                setup,
                run_id,
                cancel,
            } => (setup, run_id, cancel),
            SendAction::Steer(_) => unreachable!("queue_input never steers"),
        };
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        emit_background(
            &setup.events,
            SubAgentEvent::started(child_session_id.to_string(), setup.spec.mode),
        );
        self.inner.emit_hook_sync(HookEvent::SubagentSpawned {
            child_session_id: child_session_id.to_string(),
        });
        let run = BackgroundRun::new(
            self.inner.clone(),
            child_session_id.to_string(),
            run_id,
            *setup,
            None,
        );
        let task_text = text.to_string();
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            spawner.spawn(Box::pin(async move {
                run_background_attempt(run, task_text, cancel, BackgroundAttempt::Resume).await;
            }));
        }));
        if spawned.is_err() {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "subagent task spawner panicked",
            ));
        }
        Ok(SendInputOutcome::Resumed)
    }

    /// Stop `child_session_id` and every running tracked descendant in its
    /// subtree. Returns the stopped child session ids in breadth-first order.
    pub fn stop_subtree(&self, child_session_id: &str) -> Result<Vec<String>, LoomError> {
        let (tokens, stopped_ids) = {
            let mut children = self.inner.lock_children();
            if !children.contains_key(child_session_id) {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                ));
            }
            let mut subtree = Vec::new();
            let mut frontier = VecDeque::new();
            let mut seen = std::collections::HashSet::new();
            seen.insert(child_session_id.to_string());
            frontier.push_back(child_session_id.to_string());
            while let Some(parent_id) = frontier.pop_front() {
                subtree.push(parent_id.clone());
                let mut descendants: Vec<String> = children
                    .iter()
                    .filter(|(_, child)| child.parent_session_id == parent_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                descendants.sort();
                for desc_id in descendants {
                    if seen.insert(desc_id.clone()) {
                        frontier.push_back(desc_id);
                    }
                }
            }
            let mut tokens = Vec::new();
            let mut stopped_ids = Vec::new();
            for id in subtree {
                if let Some(child) = children.get_mut(&id)
                    && child.state == ChildState::Running
                {
                    child.stop_requested = true;
                    child.state = ChildState::Stopped;
                    child.pending_resumes.clear();
                    if let Some(token) = child.cancel.clone() {
                        tokens.push(token);
                    }
                    stopped_ids.push(id);
                }
            }
            if stopped_ids.is_empty() {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is not running"),
                ));
            }
            (tokens, stopped_ids)
        };
        for token in tokens {
            token.cancel();
        }
        if let Some(jobs) = self.inner.extension_jobs() {
            for id in &stopped_ids {
                let guard = ChildJobGuard::new(id, Some(jobs.clone()));
                let _ = guard.cancel_child_jobs_sync();
            }
        }
        Ok(stopped_ids)
    }

    /// Returns `true` when `child_session_id` is tracked by this runtime and
    /// `ancestor_session_id` appears in its `parent_session_id` chain.
    pub fn is_descendant_of(&self, ancestor_session_id: &str, child_session_id: &str) -> bool {
        let children = self.inner.lock_children();
        let mut cursor = child_session_id;
        let mut visited = std::collections::HashSet::new();
        while visited.insert(cursor) {
            let Some(child) = children.get(cursor) else {
                return false;
            };
            if child.parent_session_id == ancestor_session_id {
                return true;
            }
            cursor = child.parent_session_id.as_str();
        }
        false
    }

    /// List tracked background children sorted by child session id. When
    /// `parent_session_id` is `Some`, filters to children belonging to that
    /// immediate parent.
    pub fn list_children(&self, parent_session_id: Option<&str>) -> Vec<ChildSummary> {
        let children = self.inner.lock_children();
        let mut summaries: Vec<ChildSummary> = children
            .iter()
            .filter(|(_, child)| {
                parent_session_id.is_none_or(|parent| child.parent_session_id == parent)
            })
            .map(|(id, child)| ChildSummary {
                child_session_id: id.clone(),
                parent_session_id: child.parent_session_id.clone(),
                state: child.state,
                depth: child.depth,
                definition: child.definition_name.clone(),
                name: child.name.clone(),
            })
            .collect();
        summaries.sort_by(|a, b| a.child_session_id.cmp(&b.child_session_id));
        summaries
    }

    /// Cancel every running background child silently and refuse future
    /// background launches and sends.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.shutdown_cancel.cancel();
        self.inner.cancel_all_background();
    }

    /// Cancel every running background child without shutting the runtime down.
    pub fn cancel_all_background(&self) {
        self.inner.cancel_all_background();
    }
}
