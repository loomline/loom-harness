use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt;

use loom_core::HookEvent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::budget::{bound_failure_with_diff, bound_subagent_payload};
use crate::contracts::{ChildSessionLauncher, ChildSessionSpec, SubAgentEvent};
use crate::definition::SubagentDefinition;
use crate::isolation::ChildJobGuard;
use crate::runner::{ChildAgentRunner, ChildRunEndKind, ChildRunSpec, SubagentProgress};
use crate::semaphore::acquire_cancellable;

use super::background::{ForegroundFinalizer, emit_foreground, end_kind_for_result};
use super::{SubagentOutcome, SubagentRuntime, validate_depth, validate_limits};

impl SubagentRuntime {
    /// Run one single-level delegation end to end with the default definition
    /// at depth 1. The permit is held from before `spawn_child` until after the
    /// terminal event is emitted, so concurrent callers are serialized by
    /// `limits.max_concurrent`. A spawn error returns before any `Started`
    /// event because no child id exists yet.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::named("subagent");
        self.delegate_with_definition(
            launcher,
            runner,
            spec,
            prompt,
            &definition,
            1,
            cancel,
            progress,
            events,
        )
        .await
    }

    /// Run one delegation at `depth` using a generic placeholder definition.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_with_depth(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        depth: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::named("subagent");
        self.delegate_with_definition(
            launcher,
            runner,
            spec,
            prompt,
            &definition,
            depth,
            cancel,
            progress,
            events,
        )
        .await
    }

    /// Run one delegation using a resolved definition.
    ///
    /// The definition is validated and `depth` is checked against
    /// `limits.max_depth` before acquiring a permit. The definition's
    /// `max_turns` overrides the runtime default and its `timeout_ms` races
    /// the child run against a timer; on timeout the child's cancellation token
    /// fires, a `Failed` event is emitted, and a `ToolTimeout` error returns.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_with_definition(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        mut spec: ChildSessionSpec,
        prompt: &str,
        definition: &SubagentDefinition,
        depth: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        definition.validate()?;
        validate_depth(&self.inner.limits, depth)?;
        let max_turns = definition.max_turns.unwrap_or(self.inner.limits.max_turns);
        // `timeout_ms: Some(0)` explicitly disables per-run timeout.
        let timeout_ms = definition.timeout_ms.filter(|&ms| ms > 0);
        let permit = acquire_cancellable(&self.inner.semaphore, &cancel).await?;
        if cancel.is_cancelled() {
            drop(permit);
            return Err(LoomError::cancel());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
        let context_manifest = spec.context_manifest.clone();
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec))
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
        self.inner
            .emit_hook_async(HookEvent::SubagentSpawned {
                child_session_id: child_session_id.clone(),
            })
            .await;
        let child_cancel = cancel.child_token();
        let wrapped_progress = self.inner.wrap_progress(child_session_id.clone(), progress);
        let run_spec = ChildRunSpec {
            child_session_id: child_session_id.clone(),
            definition: definition.clone(),
            depth,
            prompt: prompt.to_string(),
            max_turns,
            timeout_ms,
            context_manifest: context_manifest.clone(),
        };
        let run_result = {
            let run = AssertUnwindSafe(runner.run_child(
                run_spec,
                child_cancel.clone(),
                wrapped_progress,
            ))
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
        let kind = end_kind_for_result(&result, false);
        let finalizer_diff = finalizer.finalize(kind, result.as_ref().ok());
        if let Some(guard) = &job_guard {
            let _ = guard.cancel_child_jobs().await;
        }
        let manifest_cap = context_manifest.as_ref().and_then(|m| m.return_budget);
        let return_budget = self
            .return_budget()
            .narrowed_by(definition.return_budget)
            .narrowed_by(manifest_cap);
        let def_name = {
            let name = definition.name.trim();
            (!name.is_empty()).then(|| name.to_string())
        };
        let hook_status = match kind {
            ChildRunEndKind::Completed => "completed",
            ChildRunEndKind::Failed => "failed",
            ChildRunEndKind::TimedOut => "timed_out",
            ChildRunEndKind::Cancelled => "cancelled",
            ChildRunEndKind::Abandoned => "interrupted",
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
                self.inner
                    .emit_hook_async(HookEvent::SubagentEnded {
                        child_session_id: child_session_id.clone(),
                        status: hook_status.to_string(),
                    })
                    .await;
                Ok(SubagentOutcome {
                    child_session_id,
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
                self.inner
                    .emit_hook_async(HookEvent::SubagentEnded {
                        child_session_id,
                        status: hook_status.to_string(),
                    })
                    .await;
                if bounded.truncated {
                    error.message = bounded.text;
                }
                Err(error)
            }
        };
        drop(permit);
        outcome
    }
}
