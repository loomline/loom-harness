use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::{AgentInput, HookEvent};

use crate::contracts::{
    ChildPhase, ChildSessionLauncher, ChildSessionSpec, ChildState, ChildStatus, ChildSummary,
    StopMode, SubAgentEvent,
};
use crate::gate_hooks::{SpawnGateState, run_resume_gates_sync, run_spawn_gates};
use crate::isolation::ChildJobGuard;
use crate::messaging::ChildCapabilityProfile;
use crate::runner::{ChildAgentRunner, is_agent_input_empty, split_agent_input};
use crate::semaphore::acquire_cancellable;

use super::background::{BackgroundRun, emit_background, run_background_attempt};
use super::{
    BackgroundAttempt, BackgroundCallbacks, BackgroundHandle, ChildResumeSetup, ChildTarget,
    RuntimeInner, SendAction, SendInputOutcome, SubagentRuntime, TrackedChild, TrackedChildMeta,
    session_killed_error, shutdown_error, spawner_missing_error, still_stopping_error,
    validate_background_cap, validate_depth, validate_limits,
};

impl SubagentRuntime {
    /// Start a delegation that runs on the configured task spawner and
    /// returns as soon as the child session has been launched and `Started`
    /// emitted. Both foreground and background children share the unified
    /// runtime registry.
    pub async fn delegate_background(
        &self,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        mut spec: ChildSessionSpec,
        prompt: &str,
        target: ChildTarget<'_>,
        callbacks: BackgroundCallbacks,
    ) -> Result<BackgroundHandle, LoomError> {
        let definition = target.definition;
        let depth = target.depth;
        let progress = callbacks.progress;
        let events = callbacks.events;
        let notification_sink = callbacks.notification_sink;
        validate_limits(&self.inner.limits)?;
        validate_background_cap(self.max_background_children())?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        let mut effective_def = definition.clone();
        effective_def.validate()?;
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
        let mut max_turns = effective_def
            .max_turns
            .unwrap_or(self.inner.limits.max_turns);
        let mut timeout_ms = effective_def.timeout_ms.filter(|&ms| ms > 0);

        let (gate_hooks, gate_gen) = self.inner.gate_hooks_snapshot();
        if !gate_hooks.is_empty() {
            run_spawn_gates(
                &gate_hooks,
                gate_gen,
                &spec,
                SpawnGateState {
                    definition: &mut effective_def,
                    max_turns: &mut max_turns,
                    timeout_ms: &mut timeout_ms,
                },
                prompt,
                &self.inner.shutdown_cancel,
            )
            .await?;
            effective_def.validate()?;
        }

        let permit = acquire_cancellable(&self.inner.semaphore, &self.inner.shutdown_cancel)
            .await
            .map_err(|_| shutdown_error())?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            drop(permit);
            return Err(shutdown_error());
        }
        spec.definition = effective_def.clone();
        spec.depth = depth;
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec.clone()))
            .catch_unwind()
            .await
        {
            Ok(result) => match result {
                Ok(handle) => handle,
                Err(error) => {
                    drop(permit);
                    return Err(error);
                }
            },
            Err(_) => {
                drop(permit);
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent launcher panicked",
                ));
            }
        };
        let child_session_id = handle.child_session_id.clone();
        let setup = ChildResumeSetup {
            spec,
            runner,
            launcher: launcher.clone(),
            notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        let cancel = CancellationToken::new();
        let capability = ChildCapabilityProfile::from_definition(&effective_def);
        let rollback = {
            let mut children = self.inner.lock_children();
            if self.inner.shutdown.load(Ordering::SeqCst) {
                Some(shutdown_error())
            } else if children.contains_key(&child_session_id) {
                Some(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is already tracked"),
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
                            TrackedChild {
                                state: ChildState::Running,
                                phase: ChildPhase::Starting,
                                parent_session_id: setup.spec.parent_session_id.clone(),
                                definition_name,
                                depth: setup.spec.depth,
                                name: setup.spec.name.clone(),
                                capability,
                                run_id: 1,
                                run_seq: 1,
                                stop_requested: false,
                                stop_mode: None,
                                finishing: false,
                                cancel: Some(cancel.clone()),
                                setup: Some(setup.clone()),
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
        self.inner.notify_spawned(&child_session_id);
        // Construct the RAII rollback guard before awaiting the async hook so
        // dropping this future mid-await never wedges the child in Running.
        let run = BackgroundRun::new(
            self.inner.clone(),
            child_session_id.clone(),
            1,
            setup,
            Some(permit),
        );
        self.inner
            .emit_hook_async(HookEvent::SubagentSpawned {
                child_session_id: child_session_id.clone(),
            })
            .await;
        let task_prompt = prompt.to_string();
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            spawner.spawn(Box::pin(async move {
                run_background_attempt(
                    run,
                    AgentInput::text(task_prompt),
                    cancel,
                    BackgroundAttempt::Initial,
                )
                .await;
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
            phase: ChildPhase::Starting,
        })
    }

    /// Register an existing non-running child session so a later
    /// [`Self::send_input`] cold-resumes it without spawning a new session.
    ///
    /// The entry starts in `Interrupted` (resumable) with `ChildPhase::Finished`
    /// and zeroed run ids. Duplicate ids are rejected.
    pub fn register_resumable_child(
        &self,
        child_session_id: &str,
        spec: ChildSessionSpec,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        callbacks: BackgroundCallbacks,
    ) -> Result<(), LoomError> {
        let progress = callbacks.progress;
        let events = callbacks.events;
        let notification_sink = callbacks.notification_sink;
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
        let setup = ChildResumeSetup {
            spec,
            runner,
            launcher,
            notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        self.insert_resumable_child(child_session_id, setup)
    }

    pub(super) fn insert_resumable_child(
        &self,
        child_session_id: &str,
        setup: ChildResumeSetup,
    ) -> Result<(), LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        if children.contains_key(child_session_id) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("child session `{child_session_id}` is already tracked"),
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
        let capability = ChildCapabilityProfile::from_definition(&setup.spec.definition);
        children.insert(
            child_session_id.to_string(),
            TrackedChild {
                state: ChildState::Interrupted,
                phase: ChildPhase::Finished,
                parent_session_id,
                definition_name,
                depth,
                name,
                capability,
                run_id: 0,
                run_seq: 0,
                stop_requested: false,
                stop_mode: None,
                finishing: false,
                cancel: None,
                setup: Some(setup),
                pending_resumes: VecDeque::new(),
                resumable: true,
            },
        );
        Ok(())
    }

    /// Send input to a tracked child, discarding the delivery outcome.
    pub fn send_input(&self, child_session_id: &str, text: &str) -> Result<(), LoomError> {
        self.send_input_with_outcome(child_session_id, text)
            .map(|_| ())
    }

    /// Send input to a tracked child and report how it was consumed.
    pub fn send_input_with_outcome(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendInputOutcome, LoomError> {
        self.send_agent_input_with_outcome(child_session_id, AgentInput::text(text))
    }

    /// Send a full [`AgentInput`] (text and media blocks) to a tracked child
    /// and report how it was consumed.
    pub fn send_agent_input_with_outcome(
        &self,
        child_session_id: &str,
        input: AgentInput,
    ) -> Result<SendInputOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if is_agent_input_empty(&input) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let (text, _extra) = split_agent_input(&input);
        let mut action = self.prepare_send_action(child_session_id, &text)?;
        if let SendAction::Steer(runner) = &action {
            let runner = runner.clone();
            let input_for_steer = input.clone();
            let steered = std::panic::catch_unwind(AssertUnwindSafe(|| {
                runner.steer_child_input(child_session_id, &input_for_steer)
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
                    action = self.prepare_resend_action(child_session_id, &input, false)?;
                }
            }
        }
        self.dispatch_send_action(child_session_id, input, action)
    }

    fn dispatch_send_action(
        &self,
        child_session_id: &str,
        input: AgentInput,
        action: SendAction,
    ) -> Result<SendInputOutcome, LoomError> {
        match action {
            SendAction::QueuedPending => Ok(SendInputOutcome::Resumed),
            SendAction::Resume {
                setup,
                run_id,
                cancel,
            } => {
                let spawner = self
                    .inner
                    .spawner
                    .clone()
                    .ok_or_else(spawner_missing_error)?;
                emit_background(
                    &setup.events,
                    SubAgentEvent::started(child_session_id.to_string(), setup.spec.mode),
                );
                self.inner.notify_spawned(child_session_id);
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
                let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
                    spawner.spawn(Box::pin(async move {
                        run_background_attempt(run, input, cancel, BackgroundAttempt::Resume).await;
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
            SendAction::Steer(_) => unreachable!("steer action handled above"),
        }
    }

    pub(super) fn prepare_send_action(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendAction, LoomError> {
        let resume_spec = {
            let children = self.inner.lock_children();
            if self.inner.shutdown.load(Ordering::SeqCst) {
                return Err(shutdown_error());
            }
            let child = children.get(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if child.state == ChildState::Killed {
                return Err(session_killed_error(child_session_id));
            }
            if child.finishing {
                return Err(still_stopping_error(child_session_id));
            }
            if child.state == ChildState::Running {
                if let Some(setup) = &child.setup {
                    return Ok(SendAction::Steer(setup.runner.clone()));
                }
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("foreground child `{child_session_id}` cannot be steered directly"),
                ));
            }
            if child.cancel.is_some() {
                return Err(still_stopping_error(child_session_id));
            }
            child.setup.as_ref().map(|s| s.spec.clone())
        };
        if let Some(spec) = &resume_spec {
            let (gate_hooks, gate_gen) = self.inner.gate_hooks_snapshot();
            run_resume_gates_sync(
                &gate_hooks,
                gate_gen,
                child_session_id,
                spec,
                text,
                &self.inner.shutdown_cancel,
            )?;
        }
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
        if child.state == ChildState::Killed {
            return Err(session_killed_error(child_session_id));
        }
        if child.finishing || child.cancel.is_some() {
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            if let Some(setup) = &child.setup {
                return Ok(SendAction::Steer(setup.runner.clone()));
            }
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("foreground child `{child_session_id}` cannot be steered directly"),
            ));
        }
        self.prepare_resume_locked(child_session_id, child)
    }

    fn prepare_resend_action(
        &self,
        child_session_id: &str,
        input: &AgentInput,
        allow_queue_while_finishing: bool,
    ) -> Result<SendAction, LoomError> {
        let resume_spec = {
            let children = self.inner.lock_children();
            if self.inner.shutdown.load(Ordering::SeqCst) {
                return Err(shutdown_error());
            }
            let child = children.get(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if child.state == ChildState::Killed {
                return Err(session_killed_error(child_session_id));
            }
            if child.finishing {
                if allow_queue_while_finishing && !child.stop_requested && child.setup.is_some() {
                    if self.inner.spawner.is_none() {
                        return Err(spawner_missing_error());
                    }
                    child.setup.as_ref().map(|s| s.spec.clone())
                } else {
                    return Err(still_stopping_error(child_session_id));
                }
            } else if child.state == ChildState::Running {
                None
            } else {
                child.setup.as_ref().map(|s| s.spec.clone())
            }
        };
        if let Some(spec) = &resume_spec {
            let (text, _extra) = split_agent_input(input);
            let (gate_hooks, gate_gen) = self.inner.gate_hooks_snapshot();
            run_resume_gates_sync(
                &gate_hooks,
                gate_gen,
                child_session_id,
                spec,
                &text,
                &self.inner.shutdown_cancel,
            )?;
        }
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
        if child.state == ChildState::Killed {
            return Err(session_killed_error(child_session_id));
        }
        if child.finishing {
            // Queue wakes arriving during terminal publication so
            // FinishCleanup::drop starts the resume instead of losing the wake.
            if allow_queue_while_finishing && !child.stop_requested && child.setup.is_some() {
                if self.inner.spawner.is_none() {
                    return Err(spawner_missing_error());
                }
                child.pending_resumes.push_back(input.clone());
                return Ok(SendAction::QueuedPending);
            }
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            if self.inner.spawner.is_none() {
                return Err(spawner_missing_error());
            }
            child.pending_resumes.push_back(input.clone());
            return Ok(SendAction::QueuedPending);
        }
        if child.cancel.is_some() {
            return Err(still_stopping_error(child_session_id));
        }
        self.prepare_resume_locked(child_session_id, child)
    }

    fn prepare_resume_locked(
        &self,
        child_session_id: &str,
        child: &mut TrackedChild,
    ) -> Result<SendAction, LoomError> {
        if let Some(setup) = child.setup.clone() {
            if self.inner.spawner.is_none() {
                return Err(spawner_missing_error());
            }
            child.run_seq = child.run_seq.wrapping_add(1);
            let run_id = child.run_seq;
            child.run_id = run_id;
            let cancel = CancellationToken::new();
            child.state = ChildState::Running;
            child.phase = ChildPhase::Starting;
            child.stop_requested = false;
            child.stop_mode = None;
            child.cancel = Some(cancel.clone());
            child.resumable = false;
            return Ok(SendAction::Resume {
                setup: Box::new(setup),
                run_id,
                cancel,
            });
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("child session `{child_session_id}` cannot be resumed without a resume setup"),
        ))
    }

    /// Attach or replace the unified [`ChildResumeSetup`] for an existing
    /// non-killed tracked child so subsequent wakes flow through
    /// [`SubagentRuntime`]'s managed lifecycle state machine.
    pub fn register_child_resume_setup(
        &self,
        child_session_id: &str,
        setup: ChildResumeSetup,
    ) -> bool {
        let mut children = self.inner.lock_children();
        let Some(child) = children.get_mut(child_session_id) else {
            return false;
        };
        if child.state == ChildState::Killed {
            return false;
        }
        child.setup = Some(setup);
        true
    }

    /// Returns `true` when `child_session_id` is tracked and has a unified
    /// [`ChildResumeSetup`] attached.
    pub fn has_resume_setup(&self, child_session_id: &str) -> bool {
        let children = self.inner.lock_children();
        children
            .get(child_session_id)
            .is_some_and(|child| child.setup.is_some())
    }

    /// Return the immediate parent session id for a tracked child, if known.
    pub fn child_parent_id(&self, child_session_id: &str) -> Option<String> {
        let children = self.inner.lock_children();
        children
            .get(child_session_id)
            .map(|child| child.parent_session_id.clone())
    }

    /// Return a clone of the tracked child's [`ChildSessionSpec`] when a
    /// [`ChildResumeSetup`] is attached.
    pub fn child_spec(&self, child_session_id: &str) -> Option<ChildSessionSpec> {
        let children = self.inner.lock_children();
        children
            .get(child_session_id)
            .and_then(|child| child.setup.as_ref().map(|setup| setup.spec.clone()))
    }

    /// Interrupt a running child silently (transitions to resumable
    /// `ChildState::Interrupted`). Returns immediately without waiting for the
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
            if child.state == ChildState::Killed {
                return Err(session_killed_error(child_session_id));
            }
            if child.state != ChildState::Running {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is not running"),
                ));
            }
            child.stop_requested = true;
            child.stop_mode = Some(StopMode::Interrupt);
            child.state = ChildState::Interrupted;
            child.phase = ChildPhase::Finished;
            child.pending_resumes.clear();
            child.cancel.clone()
        };
        if let Some(token) = token {
            token.cancel();
        }
        self.inner.run_approval_cleanup(child_session_id);
        if let Some(jobs) = self.inner.extension_jobs() {
            let guard = ChildJobGuard::new(child_session_id, Some(jobs));
            let _ = guard.cancel_child_jobs_sync();
        }
        Ok(())
    }

    /// Current status snapshot of a tracked child (foreground or background),
    /// or `None` for an unknown id.
    pub fn child_status(&self, child_session_id: &str) -> Option<ChildStatus> {
        let children = self.inner.lock_children();
        children.get(child_session_id).map(|child| ChildStatus {
            child_session_id: child_session_id.to_string(),
            state: child.state,
            phase: child.phase,
        })
    }

    /// Update a tracked child's lifecycle state and phase from an external
    /// single-owner session driver (refusing to transition out of `Killed`).
    /// Returns `false` if the child is unknown or permanently killed.
    pub fn update_child_state(
        &self,
        child_session_id: &str,
        state: ChildState,
        phase: ChildPhase,
    ) -> bool {
        let mut children = self.inner.lock_children();
        let Some(child) = children.get_mut(child_session_id) else {
            return false;
        };
        if child.state == ChildState::Killed {
            return false;
        }
        child.state = state;
        child.phase = phase;
        if phase == ChildPhase::Finished {
            child.cancel = None;
            child.finishing = false;
        }
        true
    }

    /// Track an existing child session (or refresh its metadata) when an
    /// external single-owner session driver starts a turn on a cold child.
    /// Returns `false` if the child is already permanently `Killed`.
    pub fn ensure_tracked_child(
        &self,
        child_session_id: &str,
        meta: TrackedChildMeta<'_>,
        state: ChildState,
        phase: ChildPhase,
    ) -> bool {
        let parent_session_id = meta.parent_session_id;
        let definition = meta.definition;
        let depth = meta.depth;
        let name = meta.name;
        let mut children = self.inner.lock_children();
        if let Some(child) = children.get_mut(child_session_id) {
            if child.state == ChildState::Killed {
                return false;
            }
            child.state = state;
            child.phase = phase;
            if phase == ChildPhase::Finished {
                child.cancel = None;
                child.finishing = false;
            }
            return true;
        }
        let capability = definition
            .map(ChildCapabilityProfile::from_definition)
            .unwrap_or_default();
        let definition_name = definition
            .map(|d| d.name.trim())
            .filter(|n| !n.is_empty())
            .map(str::to_string);
        children.insert(
            child_session_id.to_string(),
            TrackedChild {
                state,
                phase,
                parent_session_id: parent_session_id.to_string(),
                definition_name,
                depth,
                name,
                capability,
                run_id: 1,
                run_seq: 1,
                stop_requested: false,
                stop_mode: None,
                finishing: false,
                cancel: None,
                setup: None,
                pending_resumes: VecDeque::new(),
                resumable: true,
            },
        );
        true
    }

    /// Attach a live cancellation token to a running tracked child driven by
    /// an external single-owner session driver so `stop_child` cancels the
    /// active turn instead of only flipping its tracked state.
    pub fn attach_child_cancel(&self, child_session_id: &str, cancel: CancellationToken) -> bool {
        let mut children = self.inner.lock_children();
        let Some(child) = children.get_mut(child_session_id) else {
            return false;
        };
        if child.state != ChildState::Running {
            return false;
        }
        child.cancel = Some(cancel);
        true
    }

    /// Queue input for delivery at the next safe boundary when a child is
    /// running, or resume/wake it immediately when `Idle`, `Paused`, or
    /// error-terminal.
    pub fn queue_input_with_outcome(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendInputOutcome, LoomError> {
        self.queue_agent_input_with_outcome(child_session_id, AgentInput::text(text))
    }

    /// Queue a full [`AgentInput`] (text and media blocks) for delivery at the
    /// next safe boundary when a child is running, or resume/wake it
    /// immediately when `Idle`, `Paused`, or error-terminal.
    pub fn queue_agent_input_with_outcome(
        &self,
        child_session_id: &str,
        input: AgentInput,
    ) -> Result<SendInputOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if is_agent_input_empty(&input) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        let action = self.prepare_resend_action(child_session_id, &input, true)?;
        if matches!(action, SendAction::QueuedPending) {
            return Ok(SendInputOutcome::Queued);
        }
        self.dispatch_send_action(child_session_id, input, action)
    }

    /// Stop `child_session_id` and its descendants using [`StopMode::Kill`].
    pub fn stop_subtree(&self, child_session_id: &str) -> Result<Vec<String>, LoomError> {
        self.stop_subtree_with_mode(child_session_id, StopMode::Kill)
    }

    /// Stop `child_session_id` and its descendant subtree with `mode`.
    ///
    /// - [`StopMode::Kill`]: cancels running tasks, invokes approval and kill
    ///   cleanup hooks, clears queues, and transitions permanently to
    ///   [`ChildState::Killed`] (also allowed on non-running wakeable children).
    /// - [`StopMode::Interrupt`]: cancels in-flight turns, invokes approval
    ///   cleanup hooks, clears queues, and transitions to resumable
    ///   [`ChildState::Interrupted`] while keeping context/worktree intact.
    pub fn stop_subtree_with_mode(
        &self,
        child_session_id: &str,
        mode: StopMode,
    ) -> Result<Vec<String>, LoomError> {
        let (tokens, stopped_ids) = {
            let mut children = self.inner.lock_children();
            let root_child = children.get(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if root_child.state == ChildState::Killed {
                return Err(session_killed_error(child_session_id));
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
                if let Some(child) = children.get_mut(&id) {
                    let should_transition = match mode {
                        StopMode::Kill => child.state != ChildState::Killed,
                        StopMode::Interrupt => child.state == ChildState::Running,
                    };
                    if should_transition {
                        child.stop_requested = true;
                        child.stop_mode = Some(mode);
                        child.state = match mode {
                            StopMode::Kill => ChildState::Killed,
                            StopMode::Interrupt => ChildState::Interrupted,
                        };
                        child.phase = ChildPhase::Finished;
                        child.pending_resumes.clear();
                        child.resumable = false;
                        if let Some(token) = child.cancel.clone() {
                            tokens.push(token);
                        }
                        stopped_ids.push(id);
                    }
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
        for id in &stopped_ids {
            self.inner.run_approval_cleanup(id);
            if mode == StopMode::Kill {
                self.inner.run_kill_cleanup(id);
            }
        }
        if let Some(jobs) = self.inner.extension_jobs() {
            for id in &stopped_ids {
                let guard = ChildJobGuard::new(id, Some(jobs.clone()));
                let _ = guard.cancel_child_jobs_sync();
            }
        }
        Ok(stopped_ids)
    }

    /// List tracked children (foreground and background) sorted by child
    /// session id. When `parent_session_id` is `Some`, filters to children
    /// belonging to that immediate parent.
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
                phase: child.phase,
                depth: child.depth,
                definition: child.definition_name.clone(),
                name: child.name.clone(),
            })
            .collect();
        summaries.sort_by(|a, b| a.child_session_id.cmp(&b.child_session_id));
        summaries
    }

    /// Cancel every running child silently (as `Interrupted`) and refuse
    /// future launches and sends.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.shutdown_cancel.cancel();
        self.inner.cancel_all_background();
    }

    /// Cancel every running child without shutting the runtime down.
    pub fn cancel_all_background(&self) {
        self.inner.cancel_all_background();
    }
}
