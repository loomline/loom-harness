//! Fail-closed `before_spawn` and `before_resume` gate hooks for subagent
//! lifecycle enforcement.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::permission::PermissionMode;

use crate::contracts::ChildSessionSpec;
use crate::definition::SubagentDefinition;
use crate::host::mode_restrictiveness;

/// Built-in gate hooks use negative priority so they execute before
/// extension-registered hooks (default priority `0`).
pub const BUILTIN_GATE_PRIORITY: i32 = -100;

/// Optional narrowing patch returned by [`SubagentGateHook::before_spawn`].
/// Every field may only restrict or preserve the child's effective bounds; any
/// attempt to widen fails closed with [`ErrorKind::Permission`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentSpawnPatch {
    pub permission_mode: Option<PermissionMode>,
    pub read_only: Option<bool>,
    pub max_turns: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub return_budget: Option<usize>,
    pub disallowed_tools: Vec<String>,
    pub tools: Option<Vec<String>>,
}

impl SubagentSpawnPatch {
    pub fn is_empty(&self) -> bool {
        self.permission_mode.is_none()
            && self.read_only.is_none()
            && self.max_turns.is_none()
            && self.timeout_ms.is_none()
            && self.return_budget.is_none()
            && self.disallowed_tools.is_empty()
            && self.tools.is_none()
    }
}

/// Decision returned by [`SubagentGateHook::before_spawn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnGateDecision {
    Allow,
    Deny(String),
    Narrow(SubagentSpawnPatch),
}

/// Decision returned by [`SubagentGateHook::before_resume`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeGateDecision {
    Allow,
    Deny(String),
}

/// Host- or extension-supplied lifecycle gate invoked before spawning or
/// resuming a child subagent.
#[async_trait]
pub trait SubagentGateHook: Send + Sync {
    fn name(&self) -> &str {
        "subagent_gate"
    }

    /// Lower values execute first. Built-in hooks use [`BUILTIN_GATE_PRIORITY`].
    fn priority(&self) -> i32 {
        0
    }

    /// Optional generation tag. When `Some(gen)` does not match the runtime's
    /// active gate generation, the stale hook is skipped.
    fn generation(&self) -> Option<u64> {
        None
    }

    async fn before_spawn(
        &self,
        _spec: &ChildSessionSpec,
        _definition: &SubagentDefinition,
        _prompt: &str,
        _cancel: &CancellationToken,
    ) -> Result<SpawnGateDecision, LoomError> {
        Ok(SpawnGateDecision::Allow)
    }

    async fn before_resume(
        &self,
        _child_session_id: &str,
        _spec: &ChildSessionSpec,
        _text: &str,
        _cancel: &CancellationToken,
    ) -> Result<ResumeGateDecision, LoomError> {
        Ok(ResumeGateDecision::Allow)
    }
}

/// Validate and apply a narrowing [`SubagentSpawnPatch`] onto `definition`,
/// `max_turns`, and `timeout_ms`. Rejects any widening fail-closed with
/// [`ErrorKind::Permission`].
pub fn apply_spawn_patch(
    definition: &mut SubagentDefinition,
    max_turns: &mut usize,
    timeout_ms: &mut Option<u64>,
    patch: &SubagentSpawnPatch,
) -> Result<(), LoomError> {
    if let Some(new_mode) = &patch.permission_mode {
        if let Some(existing_mode) = &definition.permission_mode
            && mode_restrictiveness(new_mode) < mode_restrictiveness(existing_mode)
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "before_spawn patch permission_mode `{new_mode}` cannot widen `{existing_mode}`"
                ),
            ));
        }
        if definition.permission_mode.is_none() && new_mode.as_str() == PermissionMode::BYPASS {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "before_spawn patch cannot set permission_mode to `bypass` when unset",
            ));
        }
        definition.permission_mode = Some(new_mode.clone());
    }
    if let Some(new_read_only) = patch.read_only {
        if definition.read_only && !new_read_only {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "before_spawn patch cannot relax read_only from true to false",
            ));
        }
        definition.read_only = new_read_only;
    }
    if let Some(new_max_turns) = patch.max_turns {
        if new_max_turns == 0 {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "before_spawn patch max_turns must be at least 1",
            ));
        }
        if new_max_turns > *max_turns {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "before_spawn patch max_turns {new_max_turns} cannot widen limit {max_turns}"
                ),
            ));
        }
        *max_turns = new_max_turns;
        definition.max_turns = Some(new_max_turns);
    }
    if let Some(new_timeout_ms) = patch.timeout_ms {
        match *timeout_ms {
            Some(current) => {
                if new_timeout_ms == 0 || new_timeout_ms > current {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "before_spawn patch timeout_ms {new_timeout_ms} cannot widen or disable timeout {current}ms"
                        ),
                    ));
                }
                *timeout_ms = Some(new_timeout_ms);
                definition.timeout_ms = Some(new_timeout_ms);
            }
            None => {
                if new_timeout_ms > 0 {
                    *timeout_ms = Some(new_timeout_ms);
                    definition.timeout_ms = Some(new_timeout_ms);
                }
            }
        }
    }
    if let Some(new_budget) = patch.return_budget {
        if new_budget == 0 {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "before_spawn patch return_budget must be at least 1",
            ));
        }
        if let Some(current) = definition.return_budget
            && new_budget > current
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "before_spawn patch return_budget {new_budget} cannot widen limit {current}"
                ),
            ));
        }
        definition.return_budget = Some(new_budget);
    }
    for tool in &patch.disallowed_tools {
        if !definition.disallowed_tools.contains(tool) {
            definition.disallowed_tools.push(tool.clone());
        }
    }
    if let Some(requested_tools) = &patch.tools {
        if let Some(existing_tools) = &definition.tools {
            for tool in requested_tools {
                if !existing_tools.contains(tool) {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!("before_spawn patch tool `{tool}` cannot widen existing allowlist"),
                    ));
                }
            }
        }
        definition.tools = Some(requested_tools.clone());
    }
    Ok(())
}

/// Mutable spawn parameters updated in place by `before_spawn` gate patches.
pub(crate) struct SpawnGateState<'a> {
    pub(crate) definition: &'a mut SubagentDefinition,
    pub(crate) max_turns: &'a mut usize,
    pub(crate) timeout_ms: &'a mut Option<u64>,
}

/// Run registered `before_spawn` hooks in priority/registration order with
/// generation validation, cancellation racing, and fail-closed panic/error
/// isolation.
pub(crate) async fn run_spawn_gates(
    hooks: &[Arc<dyn SubagentGateHook>],
    active_generation: u64,
    spec: &ChildSessionSpec,
    state: SpawnGateState<'_>,
    prompt: &str,
    cancel: &CancellationToken,
) -> Result<(), LoomError> {
    let ordered = active_hooks(hooks, active_generation);
    for hook in ordered {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let hook_name = hook.name().to_string();
        let outcome = {
            let fut = AssertUnwindSafe(hook.before_spawn(spec, state.definition, prompt, cancel))
                .catch_unwind();
            let cancelled = cancel.cancelled();
            futures::pin_mut!(fut);
            futures::pin_mut!(cancelled);
            match futures::future::select(fut, cancelled).await {
                futures::future::Either::Left((res, _)) => res,
                futures::future::Either::Right(_) => return Err(LoomError::cancel()),
            }
        };
        match outcome {
            Ok(Ok(SpawnGateDecision::Allow)) => {}
            Ok(Ok(SpawnGateDecision::Deny(reason))) => {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("subagent spawn denied by gate `{hook_name}`: {reason}"),
                ));
            }
            Ok(Ok(SpawnGateDecision::Narrow(patch))) => {
                apply_spawn_patch(state.definition, state.max_turns, state.timeout_ms, &patch)?;
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("subagent spawn gate `{hook_name}` panicked"),
                ));
            }
        }
    }
    Ok(())
}

/// Run registered `before_resume` hooks in priority/registration order with
/// generation validation, cancellation racing, and fail-closed panic/error
/// isolation.
pub(crate) async fn run_resume_gates(
    hooks: &[Arc<dyn SubagentGateHook>],
    active_generation: u64,
    child_session_id: &str,
    spec: &ChildSessionSpec,
    text: &str,
    cancel: &CancellationToken,
) -> Result<(), LoomError> {
    let ordered = active_hooks(hooks, active_generation);
    for hook in ordered {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let hook_name = hook.name().to_string();
        let fut = AssertUnwindSafe(hook.before_resume(child_session_id, spec, text, cancel))
            .catch_unwind();
        let cancelled = cancel.cancelled();
        futures::pin_mut!(fut);
        futures::pin_mut!(cancelled);
        let outcome = match futures::future::select(fut, cancelled).await {
            futures::future::Either::Left((res, _)) => res,
            futures::future::Either::Right(_) => return Err(LoomError::cancel()),
        };
        match outcome {
            Ok(Ok(ResumeGateDecision::Allow)) => {}
            Ok(Ok(ResumeGateDecision::Deny(reason))) => {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("subagent resume denied by gate `{hook_name}`: {reason}"),
                ));
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("subagent resume gate `{hook_name}` panicked"),
                ));
            }
        }
    }
    Ok(())
}

/// Synchronous wrapper used from non-async runtime paths (`send_input`,
/// `queue_input`, model-switch wake).
pub(crate) fn run_resume_gates_sync(
    hooks: &[Arc<dyn SubagentGateHook>],
    active_generation: u64,
    child_session_id: &str,
    spec: &ChildSessionSpec,
    text: &str,
    cancel: &CancellationToken,
) -> Result<(), LoomError> {
    if hooks.is_empty() {
        return Ok(());
    }
    futures::executor::block_on(run_resume_gates(
        hooks,
        active_generation,
        child_session_id,
        spec,
        text,
        cancel,
    ))
}

fn active_hooks(
    hooks: &[Arc<dyn SubagentGateHook>],
    active_generation: u64,
) -> Vec<Arc<dyn SubagentGateHook>> {
    let mut active: Vec<(i32, usize, Arc<dyn SubagentGateHook>)> = hooks
        .iter()
        .enumerate()
        .filter(|(_, hook)| hook.generation().is_none_or(|g| g == active_generation))
        .map(|(idx, hook)| (hook.priority(), idx, Arc::clone(hook)))
        .collect();
    active.sort_by_key(|(priority, idx, _)| (*priority, *idx));
    active.into_iter().map(|(_, _, hook)| hook).collect()
}
