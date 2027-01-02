use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt;
use tracing::Instrument;

use loom_core::HookEvent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::observability::SPAN_SUBAGENT_INVOCATION;

use crate::budget::{bound_failure_with_diff, bound_subagent_payload};
use crate::contracts::{
    ChildPhase, ChildSessionLauncher, ChildSessionSpec, ChildState, StopMode, SubAgentEvent,
};
use crate::definition::SubagentDefinition;
use crate::gate_hooks::{SpawnGateState, run_spawn_gates};
use crate::isolation::ChildJobGuard;
use crate::messaging::ChildCapabilityProfile;
use crate::runner::{ChildAgentRunner, ChildRunSpec, SubagentProgress};
use crate::semaphore::{PermitYieldGuard, acquire_cancellable};

use super::background::{
    BackgroundRun, ForegroundFinalizer, emit_background, emit_foreground, end_kind_for_result,
    run_background_attempt,
};
use super::{
    BackgroundAttempt, ChildExecution, ChildResumeSetup, ChildTarget, ForegroundCallbacks,
    RuntimeInner, SubagentOutcome, SubagentRuntime, TrackedChild, state_for_result, validate_depth,
    validate_limits,
};

struct ForegroundRunParams<'a> {
    definition: &'a SubagentDefinition,
    depth: usize,
    max_turns: usize,
    timeout_ms: Option<u64>,
    cancel: &'a CancellationToken,
    callbacks: ForegroundCallbacks<'a>,
}

struct ForegroundPermitGuard<'a> {
    inner: &'a RuntimeInner,
    child_session_id: String,
    slot_id: u64,
    active: bool,
}

impl<'a> ForegroundPermitGuard<'a> {
    fn new(inner: &'a RuntimeInner, child_session_id: String, slot_id: u64) -> Self {
        Self {
            inner,
            child_session_id,
            slot_id,
            active: true,
        }
    }

    fn release(mut self) {
        self.active = false;
        let permit = self
            .inner
            .remove_active_permit(&self.child_session_id, self.slot_id);
        drop(permit);
    }
}

impl Drop for ForegroundPermitGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let permit = self
            .inner
            .remove_active_permit(&self.child_session_id, self.slot_id);
        drop(permit);
        let mut children = self.inner.lock_children();
        if let Some(child) = children.get_mut(&self.child_session_id)
            && child.state == ChildState::Running
        {
            child.state = ChildState::Interrupted;
            child.phase = ChildPhase::Finished;
            child.cancel = None;
            child.finishing = false;
        }
    }
}

impl SubagentRuntime {
    /// Run one single-level delegation end to end with the default definition
    /// at depth 1.
    pub async fn delegate(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        callbacks: ForegroundCallbacks<'_>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::named("subagent");
        self.delegate_with_definition(
            ChildExecution::new(launcher, runner),
            spec,
            prompt,
            ChildTarget::new(&definition, 1),
            cancel,
            callbacks,
        )
        .await
    }

    /// Run one delegation at `depth` using a generic placeholder definition.
    pub async fn delegate_with_depth(
        &self,
        execution: ChildExecution<'_>,
        spec: ChildSessionSpec,
        prompt: &str,
        depth: usize,
        cancel: CancellationToken,
        callbacks: ForegroundCallbacks<'_>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::named("subagent");
        self.delegate_with_definition(
            execution,
            spec,
            prompt,
            ChildTarget::new(&definition, depth),
            cancel,
            callbacks,
        )
        .await
    }

    /// Run one delegation using a resolved definition.
    ///
    /// When the caller (`spec.parent_session_id`) is an active child holding a
    /// concurrency permit in this runtime, that permit is yielded into the FIFO
    /// semaphore while awaiting the nested child and re-acquired before
    /// returning, preventing deadlock under bounded concurrency.
    pub async fn delegate_with_definition(
        &self,
        execution: ChildExecution<'_>,
        mut spec: ChildSessionSpec,
        prompt: &str,
        target: ChildTarget<'_>,
        cancel: CancellationToken,
        callbacks: ForegroundCallbacks<'_>,
    ) -> Result<SubagentOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        let mut effective_def = target.definition.clone();
        effective_def.validate()?;
        validate_depth(&self.inner.limits, target.depth)?;
        let mut max_turns = effective_def
            .max_turns
            .unwrap_or(self.inner.limits.max_turns);
        // `timeout_ms: Some(0)` explicitly disables per-run timeout.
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
                &cancel,
            )
            .await?;
            effective_def.validate()?;
        }

        // Yield the calling child's permit BEFORE acquiring the grandchild's
        // permit so bounded foreground nesting can never deadlock.
        let yield_guard = self
            .inner
            .take_active_permit_slot(&spec.parent_session_id)
            .map(|slot| PermitYieldGuard::new(slot, self.inner.semaphore.clone()));

        let outcome = self
            .run_foreground_inner(
                execution,
                &mut spec,
                prompt,
                ForegroundRunParams {
                    definition: &effective_def,
                    depth: target.depth,
                    max_turns,
                    timeout_ms,
                    cancel: &cancel,
                    callbacks,
                },
            )
            .await;

        if let Some(guard) = yield_guard {
            guard.restore(cancel.is_cancelled()).await;
        }
        outcome
    }

    async fn run_foreground_inner(
        &self,
        execution: ChildExecution<'_>,
        spec: &mut ChildSessionSpec,
        prompt: &str,
        params: ForegroundRunParams<'_>,
    ) -> Result<SubagentOutcome, LoomError> {
        let launcher = execution.launcher;
        let runner = execution.runner;
        let definition = params.definition;
        let depth = params.depth;
        let max_turns = params.max_turns;
        let timeout_ms = params.timeout_ms;
        let cancel = params.cancel;
        let progress: Option<SubagentProgress> = params.callbacks.progress;
        let events = params.callbacks.events;
        let resume_setup: Option<ChildResumeSetup> = params.callbacks.resume_setup;
        let permit = acquire_cancellable(&self.inner.semaphore, cancel).await?;
        if cancel.is_cancelled() {
            drop(permit);
            return Err(LoomError::cancel());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
        let context_manifest = spec.context_manifest.clone();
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
        let child_cancel = cancel.child_token();
        let def_name = {
            let name = definition.name.trim();
            (!name.is_empty()).then(|| name.to_string())
        };
        let capability = ChildCapabilityProfile::from_definition(definition);
        let setup = resume_setup.map(|mut setup| {
            setup.spec = spec.clone();
            setup.max_turns = max_turns;
            setup.timeout_ms = timeout_ms;
            setup
        });

        // Register foreground child in the unified children table and expose
        // its active permit slot for nested foreground delegations.
        {
            let mut children = self.inner.lock_children();
            children.insert(
                child_session_id.clone(),
                TrackedChild {
                    state: ChildState::Running,
                    phase: ChildPhase::Starting,
                    parent_session_id: spec.parent_session_id.clone(),
                    definition_name: def_name.clone(),
                    depth,
                    name: spec.name.clone(),
                    capability,
                    run_id: 1,
                    run_seq: 1,
                    stop_requested: false,
                    stop_mode: None,
                    finishing: false,
                    cancel: Some(child_cancel.clone()),
                    setup,
                    pending_resumes: VecDeque::new(),
                    resumable: false,
                },
            );
        }
        let permit_slot = self.inner.register_active_permit(&child_session_id, permit);
        let permit_guard =
            ForegroundPermitGuard::new(&self.inner, child_session_id.clone(), permit_slot.slot_id);

        let job_guard = self
            .inner
            .extension_jobs()
            .map(|jobs| ChildJobGuard::new(child_session_id.clone(), Some(jobs)));
        let mut finalizer =
            ForegroundFinalizer::new(runner, child_session_id.clone(), definition, depth);
        emit_foreground(
            events,
            SubAgentEvent::started(child_session_id.clone(), handle.mode),
        );
        self.inner.notify_spawned(&child_session_id);
        self.inner
            .emit_hook_async(HookEvent::SubagentSpawned {
                child_session_id: child_session_id.clone(),
            })
            .await;

        {
            let mut children = self.inner.lock_children();
            if let Some(child) = children.get_mut(&child_session_id)
                && child.state == ChildState::Running
            {
                child.phase = ChildPhase::Running;
            }
        }

        let wrapped_progress = self.inner.wrap_progress(child_session_id.clone(), progress);
        let run_spec = ChildRunSpec {
            child_session_id: child_session_id.clone(),
            definition: definition.clone(),
            depth,
            prompt: prompt.to_string(),
            max_turns,
            timeout_ms,
            context_manifest: context_manifest.clone(),
            extra_content: Vec::new(),
        };
        let subagent_span = tracing::info_span!(
            SPAN_SUBAGENT_INVOCATION,
            child_session_id = %child_session_id,
            parent_session_id = %spec.parent_session_id,
            definition = %definition.name,
            depth,
            mode = "foreground",
        );
        let run_result = {
            let run = AssertUnwindSafe(
                runner
                    .run_child(run_spec, child_cancel.clone(), wrapped_progress)
                    .instrument(subagent_span),
            )
            .catch_unwind();
            futures::pin_mut!(run);
            match timeout_ms {
                Some(timeout_ms) => {
                    let delay = futures_timer::Delay::new(Duration::from_millis(timeout_ms));
                    futures::pin_mut!(delay);
                    match futures::future::select(run, delay).await {
                        futures::future::Either::Left((result, _)) => result,
                        futures::future::Either::Right(_) => {
                            child_cancel.cancel();
                            Ok(Err(LoomError::new(
                                ErrorKind::ToolTimeout,
                                format!("subagent timed out after {timeout_ms}ms"),
                            )))
                        }
                    }
                }
                None => run.await,
            }
        };
        let result = match run_result {
            Ok(result) => result,
            Err(_) => Err(LoomError::new(
                ErrorKind::Internal,
                "subagent runner panicked",
            )),
        };

        // Transition phase to Returning while finalizing and bounding payload.
        let stop_mode = {
            let mut children = self.inner.lock_children();
            if let Some(child) = children.get_mut(&child_session_id) {
                child.phase = ChildPhase::Returning;
                child.stop_mode
            } else {
                None
            }
        };
        let kind = end_kind_for_result(&result, stop_mode.is_some());
        let finalizer_diff = finalizer.finalize(kind, result.as_ref().ok());
        if let Some(guard) = &job_guard {
            let _ = guard.cancel_child_jobs().await;
        }
        if stop_mode.is_none()
            && matches!(
                state_for_result(&result, stop_mode),
                ChildState::Failed
                    | ChildState::TimedOut
                    | ChildState::Interrupted
                    | ChildState::Killed
            )
        {
            self.inner.run_approval_cleanup(&child_session_id);
        }

        let manifest_cap = context_manifest.as_ref().and_then(|m| m.return_budget);
        let return_budget = self
            .inner
            .return_budget_for_parent(&spec.parent_session_id)
            .narrowed_by(definition.return_budget)
            .narrowed_by(manifest_cap);
        let final_state = state_for_result(&result, stop_mode);
        let hook_status = match final_state {
            ChildState::Idle => "idle",
            ChildState::Paused { .. } => "paused",
            ChildState::Failed => "failed",
            ChildState::TimedOut => "timed_out",
            ChildState::Interrupted => "interrupted",
            ChildState::Killed => "killed",
            ChildState::Running => "running",
        };
        let outcome = match result {
            Ok(mut result) => {
                if result.diff_summary.is_none() {
                    result.diff_summary = finalizer_diff;
                }
                let mut envelope = result.resolved_envelope(&child_session_id, def_name.as_deref());
                if return_budget.max_chars > 0 {
                    let diff = result.diff_summary.as_deref().filter(|d| !d.is_empty());
                    let combined_chars = result.final_text.chars().count()
                        + diff.map_or(0, |d| {
                            "\n\n--- subagent diff ---\n".len() + d.chars().count()
                        });
                    if combined_chars > return_budget.max_chars {
                        let combined = match diff {
                            Some(diff) => {
                                format!("{}\n\n--- subagent diff ---\n{diff}", result.final_text)
                            }
                            None => result.final_text.clone(),
                        };
                        let bounded = bound_subagent_payload(
                            &combined,
                            &child_session_id,
                            "delegate",
                            false,
                            return_budget.max_chars,
                            return_budget.blob_store.as_deref(),
                        )
                        .await;
                        result.final_text = bounded.text.clone();
                        envelope.summary = bounded.text;
                        result.diff_summary = None;
                        result.spilled_artifact = bounded.artifact;
                        result.spilled_original_chars = Some(bounded.original_chars);
                    }
                }
                result.envelope = Some(envelope);
                emit_foreground(
                    events,
                    SubAgentEvent::completed(
                        child_session_id.clone(),
                        Some(result.final_text.clone()),
                    ),
                );
                self.inner.notify_completed(&child_session_id, hook_status);
                self.inner
                    .emit_hook_async(HookEvent::SubagentEnded {
                        child_session_id: child_session_id.clone(),
                        status: hook_status.to_string(),
                    })
                    .await;
                Ok(SubagentOutcome {
                    child_session_id: child_session_id.clone(),
                    result,
                })
            }
            Err(mut error) => {
                let bounded = bound_failure_with_diff(
                    &error.to_string(),
                    finalizer_diff.as_deref(),
                    &child_session_id,
                    "delegate",
                    return_budget.max_chars,
                    return_budget.blob_store.as_deref(),
                )
                .await;
                let event_error = if bounded.truncated {
                    bounded.text.clone()
                } else {
                    error.to_string()
                };
                emit_foreground(
                    events,
                    SubAgentEvent::failed(child_session_id.clone(), event_error),
                );
                self.inner.notify_completed(&child_session_id, hook_status);
                self.inner
                    .emit_hook_async(HookEvent::SubagentEnded {
                        child_session_id: child_session_id.clone(),
                        status: hook_status.to_string(),
                    })
                    .await;
                if bounded.truncated {
                    error.message = bounded.text;
                }
                Err(error)
            }
        };

        let pending_next = {
            let mut children = self.inner.lock_children();
            if let Some(child) = children.get_mut(&child_session_id) {
                let effective_stop_mode = child
                    .stop_mode
                    .or_else(|| child.stop_requested.then_some(StopMode::Interrupt));
                child.state = if child.state == ChildState::Killed {
                    ChildState::Killed
                } else if let Some(mode) = effective_stop_mode {
                    match mode {
                        StopMode::Kill => ChildState::Killed,
                        StopMode::Interrupt => ChildState::Interrupted,
                    }
                } else {
                    final_state
                };
                child.phase = ChildPhase::Finished;
                child.cancel = None;
                child.finishing = false;
                if !self
                    .inner
                    .shutdown
                    .load(std::sync::atomic::Ordering::SeqCst)
                    && !child.stop_requested
                    && child.state != ChildState::Killed
                    && self.inner.spawner.is_some()
                    && let Some(setup) = child.setup.clone()
                    && let Some(next_input) = child.pending_resumes.pop_front()
                {
                    child.run_seq = child.run_seq.wrapping_add(1);
                    let run_id = child.run_seq;
                    let next_cancel = CancellationToken::new();
                    child.run_id = run_id;
                    child.state = ChildState::Running;
                    child.phase = ChildPhase::Starting;
                    child.stop_requested = false;
                    child.stop_mode = None;
                    child.cancel = Some(next_cancel.clone());
                    Some((setup, run_id, next_cancel, next_input))
                } else {
                    child.pending_resumes.clear();
                    None
                }
            } else {
                None
            }
        };
        permit_guard.release();
        if let Some((setup, run_id, next_cancel, next_input)) = pending_next
            && let Some(spawner) = self.inner.spawner.clone()
        {
            emit_background(
                &setup.events,
                SubAgentEvent::started(child_session_id.clone(), setup.spec.mode),
            );
            self.inner.notify_spawned(&child_session_id);
            // Construct the RAII rollback guard before awaiting the async hook
            // so dropping this future mid-await never wedges the child in Running.
            let run = BackgroundRun::new(
                self.inner.clone(),
                child_session_id.clone(),
                run_id,
                setup,
                None,
            );
            self.inner
                .emit_hook_async(HookEvent::SubagentSpawned {
                    child_session_id: child_session_id.clone(),
                })
                .await;
            let _ = std::panic::catch_unwind(AssertUnwindSafe(move || {
                spawner.spawn(Box::pin(async move {
                    run_background_attempt(run, next_input, next_cancel, BackgroundAttempt::Resume)
                        .await;
                }));
            }));
        }
        outcome
    }
}
