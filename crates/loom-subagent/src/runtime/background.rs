use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use tracing::Instrument;

use loom_core::HookEvent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::observability::SPAN_SUBAGENT_INVOCATION;

use crate::budget::bound_child_notification;
use crate::contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, ChildPhase, ChildState,
    StopMode, SubAgentEvent,
};
use crate::definition::SubagentDefinition;
use crate::isolation::ChildJobGuard;
use crate::runner::{
    ChildAgentRunner, ChildRunEndKind, ChildRunResult, ChildRunSpec, invoke_finalize_child,
    split_agent_input,
};
use crate::semaphore::{ActivePermitSlot, Permit, acquire_cancellable};
use loom_core::AgentInput;

use super::{
    BackgroundAttempt, ChildResumeSetup, RuntimeInner, SubAgentEventSink, state_for_result,
};

pub(super) fn end_kind_for_result(
    result: &Result<ChildRunResult, LoomError>,
    stopped: bool,
) -> ChildRunEndKind {
    if stopped {
        return ChildRunEndKind::Cancelled;
    }
    match result {
        Ok(_) => ChildRunEndKind::Completed,
        Err(error) if error.kind == ErrorKind::Cancelled => ChildRunEndKind::Cancelled,
        Err(error) if error.kind == ErrorKind::ToolTimeout => ChildRunEndKind::TimedOut,
        Err(_) => ChildRunEndKind::Failed,
    }
}

pub(super) fn emit_foreground(
    events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    event: SubAgentEvent,
) {
    if let Some(emit) = events {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(move || emit(event)));
    }
}

pub(super) fn emit_background(events: &Option<SubAgentEventSink>, event: SubAgentEvent) {
    if let Some(emit) = events {
        let emit = emit.clone();
        let _ = std::panic::catch_unwind(AssertUnwindSafe(move || emit(event)));
    }
}

fn notify_guarded(sink: &ChildNotificationSink, notification: ChildNotification) {
    let sink = sink.clone();
    let _ = std::panic::catch_unwind(AssertUnwindSafe(move || sink(notification)));
}

pub(super) struct ForegroundFinalizer<'a> {
    runner: &'a dyn ChildAgentRunner,
    child_session_id: String,
    definition: &'a SubagentDefinition,
    depth: usize,
    finalized: bool,
}

impl<'a> ForegroundFinalizer<'a> {
    pub(super) fn new(
        runner: &'a dyn ChildAgentRunner,
        child_session_id: String,
        definition: &'a SubagentDefinition,
        depth: usize,
    ) -> Self {
        Self {
            runner,
            child_session_id,
            definition,
            depth,
            finalized: false,
        }
    }

    pub(super) fn finalize(
        &mut self,
        kind: ChildRunEndKind,
        result: Option<&ChildRunResult>,
    ) -> Option<String> {
        if self.finalized {
            return None;
        }
        self.finalized = true;
        invoke_finalize_child(
            self.runner,
            &self.child_session_id,
            self.definition,
            self.depth,
            kind,
            result,
        )
    }
}

impl Drop for ForegroundFinalizer<'_> {
    fn drop(&mut self) {
        if !self.finalized {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                self.finalize(ChildRunEndKind::Abandoned, None);
            }));
        }
    }
}

/// Clears the finishing flag and cancellation token for a background run on
/// every exit from terminal publication, including an unexpected unwind. If a
/// resume was queued while the run was unwinding, atomically starts it after
/// the terminal publication so a second run never races the first.
struct FinishCleanup {
    inner: Arc<RuntimeInner>,
    child_session_id: String,
    run_id: u64,
}

impl Drop for FinishCleanup {
    fn drop(&mut self) {
        let next = {
            let mut children = self.inner.lock_children();
            let Some(child) = children.get_mut(&self.child_session_id) else {
                return;
            };
            if child.run_id != self.run_id || !child.finishing {
                return;
            }
            child.finishing = false;
            child.cancel = None;
            child.phase = ChildPhase::Finished;
            if self.inner.shutdown.load(Ordering::SeqCst)
                || child.stop_requested
                || child.state == ChildState::Killed
            {
                child.pending_resumes.clear();
                return;
            }
            if self.inner.spawner.is_none() {
                return;
            }
            let Some(setup) = child.setup.clone() else {
                child.pending_resumes.clear();
                return;
            };
            let Some(next_input) = child.pending_resumes.pop_front() else {
                return;
            };
            child.run_seq = child.run_seq.wrapping_add(1);
            let run_id = child.run_seq;
            let cancel = CancellationToken::new();
            child.run_id = run_id;
            child.state = ChildState::Running;
            child.phase = ChildPhase::Starting;
            child.stop_requested = false;
            child.stop_mode = None;
            child.cancel = Some(cancel.clone());
            Some((setup, run_id, cancel, next_input))
        };
        let Some((setup, run_id, cancel, next_input)) = next else {
            return;
        };
        let spawner = self.inner.spawner.clone();
        emit_background(
            &setup.events,
            SubAgentEvent::started(self.child_session_id.clone(), setup.spec.mode),
        );
        self.inner.notify_spawned(&self.child_session_id);
        self.inner.emit_hook_sync(HookEvent::SubagentSpawned {
            child_session_id: self.child_session_id.clone(),
        });
        let run = BackgroundRun::new(
            self.inner.clone(),
            self.child_session_id.clone(),
            run_id,
            setup,
            None,
        );
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            if let Some(spawner) = spawner {
                spawner.spawn(Box::pin(async move {
                    run_background_attempt(run, next_input, cancel, BackgroundAttempt::Resume)
                        .await;
                }));
            }
        }));
        let _ = spawned;
    }
}

/// Owns one background run attempt and guarantees the host finalizer and
/// terminal publication run on every path, including when the spawned future
/// is dropped before being polled or while awaiting the child.
pub(super) struct BackgroundRun {
    inner: Arc<RuntimeInner>,
    child_session_id: String,
    run_id: u64,
    setup: ChildResumeSetup,
    permit: Option<Permit>,
    permit_slot: Option<ActivePermitSlot>,
    job_guard: Option<ChildJobGuard>,
    finalized: bool,
    finished: bool,
}

impl BackgroundRun {
    pub(super) fn new(
        inner: Arc<RuntimeInner>,
        child_session_id: String,
        run_id: u64,
        setup: ChildResumeSetup,
        permit: Option<Permit>,
    ) -> Self {
        let job_guard = inner
            .extension_jobs()
            .map(|jobs| ChildJobGuard::new(child_session_id.clone(), Some(jobs)));
        Self {
            inner,
            child_session_id,
            run_id,
            setup,
            permit,
            permit_slot: None,
            job_guard,
            finalized: false,
            finished: false,
        }
    }

    fn release_permit(&mut self) {
        if let Some(slot) = self.permit_slot.take() {
            let permit = self
                .inner
                .remove_active_permit(&self.child_session_id, slot.slot_id);
            drop(permit);
        }
        drop(self.permit.take());
    }

    fn finalize(
        &mut self,
        kind: ChildRunEndKind,
        result: Option<&ChildRunResult>,
    ) -> Option<String> {
        if self.finalized {
            return None;
        }
        self.finalized = true;
        invoke_finalize_child(
            self.setup.runner.as_ref(),
            &self.child_session_id,
            &self.setup.spec.definition,
            self.setup.spec.depth,
            kind,
            result,
        )
    }

    fn finish(mut self, result: Result<ChildRunResult, LoomError>) {
        self.finish_inner(result, None);
    }

    fn finish_inner(
        &mut self,
        mut result: Result<ChildRunResult, LoomError>,
        abandoned: Option<ChildRunEndKind>,
    ) {
        if self.finished {
            return;
        }
        self.finished = true;
        let inner = self.inner.clone();
        let child_session_id = self.child_session_id.clone();
        let run_id = self.run_id;
        let mut stopped = false;
        let mut stop_mode: Option<StopMode> = None;
        let mut stale_kind = None;
        let mut final_state = ChildState::Failed;
        {
            let mut children = inner.lock_children();
            match children.get_mut(&child_session_id) {
                Some(child) if child.run_id == run_id => {
                    stopped = child.stop_requested || inner.shutdown.load(Ordering::SeqCst);
                    stop_mode = child.stop_mode.or_else(|| {
                        if inner.shutdown.load(Ordering::SeqCst) {
                            Some(StopMode::Interrupt)
                        } else {
                            None
                        }
                    });
                    if stopped && result.is_ok() {
                        result = Err(LoomError::cancel());
                    }
                    final_state = if child.state == ChildState::Killed {
                        ChildState::Killed
                    } else {
                        state_for_result(&result, stop_mode)
                    };
                    child.state = final_state;
                    child.phase = ChildPhase::Returning;
                    child.finishing = true;
                }
                // A stale completion must stay silent for events and
                // notifications; only host finalization still runs once.
                _ => {
                    stale_kind =
                        Some(abandoned.unwrap_or_else(|| end_kind_for_result(&result, false)));
                }
            }
        }
        if let Some(kind) = stale_kind {
            if let Some(guard) = &self.job_guard {
                guard.disarm();
            }
            let _ = self.finalize(kind, result.as_ref().ok());
            self.release_permit();
            return;
        }
        let _cleanup = FinishCleanup {
            inner: inner.clone(),
            child_session_id: child_session_id.clone(),
            run_id,
        };
        let kind = if stopped {
            ChildRunEndKind::Cancelled
        } else if let Some(kind) = abandoned {
            kind
        } else {
            end_kind_for_result(&result, false)
        };
        let finalizer_diff = self.finalize(kind, result.as_ref().ok());
        if let Some(guard) = &self.job_guard {
            let _ = guard.cancel_child_jobs_sync();
        }
        // Only run cleanup hooks here when stop_subtree_with_mode did not
        // already fire them for this stop.
        if stop_mode.is_none()
            && matches!(
                final_state,
                ChildState::Failed
                    | ChildState::TimedOut
                    | ChildState::Interrupted
                    | ChildState::Killed
            )
        {
            inner.run_approval_cleanup(&child_session_id);
        }
        let manifest_cap = self
            .setup
            .spec
            .context_manifest
            .as_ref()
            .and_then(|manifest| manifest.return_budget);
        let return_budget = inner
            .return_budget_for_parent(&self.setup.spec.parent_session_id)
            .narrowed_by(self.setup.spec.definition.return_budget)
            .narrowed_by(manifest_cap);
        let definition = {
            let name = self.setup.spec.definition.name.trim();
            (!name.is_empty()).then(|| self.setup.spec.definition.name.clone())
        };
        let hook_status = match final_state {
            ChildState::Idle => "idle",
            ChildState::Paused { .. } => "paused",
            ChildState::Failed => "failed",
            ChildState::TimedOut => "timed_out",
            ChildState::Interrupted => "interrupted",
            ChildState::Killed => "killed",
            ChildState::Running => "running",
        };
        let events = self.setup.events.clone();
        let sink = self.setup.notification_sink.clone();
        match result {
            Ok(mut run_result) => {
                if run_result.diff_summary.is_none() {
                    run_result.diff_summary = finalizer_diff;
                }
                let body_text = match run_result.envelope.take() {
                    Some(mut envelope) => {
                        if envelope.child_session_id.trim().is_empty() {
                            envelope.child_session_id = child_session_id.clone();
                        }
                        if envelope.definition.is_none() {
                            envelope.definition = definition.clone();
                        }
                        envelope.render_untrusted_markdown()
                    }
                    None => run_result.final_text,
                };
                let notification = bound_child_notification(
                    ChildNotification {
                        child_session_id: child_session_id.clone(),
                        kind: ChildNotificationKind::Completed,
                        text: body_text,
                        definition,
                        diff_summary: run_result.diff_summary,
                    },
                    &return_budget,
                );
                emit_background(
                    &events,
                    SubAgentEvent::completed(
                        child_session_id.clone(),
                        Some(notification.text.clone()),
                    ),
                );
                inner.notify_completed(&child_session_id, hook_status);
                inner.emit_hook_sync(HookEvent::SubagentEnded {
                    child_session_id: child_session_id.clone(),
                    status: hook_status.to_string(),
                });
                self.release_permit();
                if !stopped {
                    notify_guarded(&sink, notification);
                }
            }
            Err(error) => {
                let notification = bound_child_notification(
                    ChildNotification {
                        child_session_id: child_session_id.clone(),
                        kind: ChildNotificationKind::Failed,
                        text: error.to_string(),
                        definition,
                        diff_summary: finalizer_diff,
                    },
                    &return_budget,
                );
                emit_background(
                    &events,
                    SubAgentEvent::failed(child_session_id.clone(), notification.text.clone()),
                );
                inner.notify_completed(&child_session_id, hook_status);
                inner.emit_hook_sync(HookEvent::SubagentEnded {
                    child_session_id: child_session_id.clone(),
                    status: hook_status.to_string(),
                });
                self.release_permit();
                if !stopped {
                    notify_guarded(&sink, notification);
                }
            }
        }
    }
}

impl Drop for BackgroundRun {
    fn drop(&mut self) {
        if !self.finished {
            let abandoned = LoomError::new(ErrorKind::Internal, "subagent run was abandoned");
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                self.finish_inner(Err(abandoned), Some(ChildRunEndKind::Abandoned));
            }));
        }
    }
}

pub(super) async fn run_background_attempt(
    mut run: BackgroundRun,
    input: AgentInput,
    cancel: CancellationToken,
    attempt: BackgroundAttempt,
) {
    if run.permit.is_none() {
        let semaphore = run.inner.semaphore.clone();
        match acquire_cancellable(&semaphore, &cancel).await {
            Ok(permit) => run.permit = Some(permit),
            Err(error) => {
                run.finish(Err(error));
                return;
            }
        }
    }
    if let Some(permit) = run.permit.take() {
        let slot = run
            .inner
            .register_active_permit(&run.child_session_id, permit);
        run.permit_slot = Some(slot);
    }
    {
        let mut children = run.inner.lock_children();
        if let Some(child) = children.get_mut(&run.child_session_id)
            && child.run_id == run.run_id
            && child.state == ChildState::Running
        {
            child.phase = ChildPhase::Running;
        }
    }
    let result = if cancel.is_cancelled() {
        Err(LoomError::cancel())
    } else {
        let (prompt, extra_content) = split_agent_input(&input);
        let run_spec = ChildRunSpec {
            child_session_id: run.child_session_id.clone(),
            definition: run.setup.spec.definition.clone(),
            depth: run.setup.spec.depth,
            prompt,
            max_turns: run.setup.max_turns,
            timeout_ms: run.setup.timeout_ms,
            context_manifest: run.setup.spec.context_manifest.clone(),
            extra_content,
        };
        let runner = run.setup.runner.clone();
        let progress = run
            .inner
            .wrap_progress(run.child_session_id.clone(), run.setup.progress.clone());
        let run_cancel = cancel.clone();
        let attempt_kind = match attempt {
            BackgroundAttempt::Initial => "initial",
            BackgroundAttempt::Resume => "resume",
        };
        let run_fut = async move {
            match attempt {
                BackgroundAttempt::Initial => {
                    runner.run_child(run_spec, run_cancel, progress).await
                }
                BackgroundAttempt::Resume => {
                    runner.resume_child(run_spec, run_cancel, progress).await
                }
            }
        };
        let subagent_span = tracing::info_span!(
            SPAN_SUBAGENT_INVOCATION,
            child_session_id = %run.child_session_id,
            parent_session_id = %run.setup.spec.parent_session_id,
            definition = %run.setup.spec.definition.name,
            depth = run.setup.spec.depth,
            mode = "background",
            attempt = attempt_kind,
        );
        let guarded = AssertUnwindSafe(run_fut.instrument(subagent_span)).catch_unwind();
        futures::pin_mut!(guarded);
        let timeout_ms = run.setup.timeout_ms;
        match timeout_ms {
            Some(timeout_ms) => {
                let delay = futures_timer::Delay::new(Duration::from_millis(timeout_ms));
                futures::pin_mut!(delay);
                match futures::future::select(guarded, delay).await {
                    futures::future::Either::Left((Ok(result), _)) => result,
                    futures::future::Either::Left((Err(_), _)) => Err(LoomError::new(
                        ErrorKind::Internal,
                        "subagent runner panicked",
                    )),
                    futures::future::Either::Right(_) => {
                        cancel.cancel();
                        Err(LoomError::new(
                            ErrorKind::ToolTimeout,
                            format!("subagent timed out after {timeout_ms}ms"),
                        ))
                    }
                }
            }
            None => match guarded.await {
                Ok(result) => result,
                Err(_) => Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent runner panicked",
                )),
            },
        }
    };
    run.finish(result);
}

#[cfg(test)]
mod tests;
