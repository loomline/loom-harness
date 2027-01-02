//! Policy-backed [`TaskControlAuthorizer`] for `loom-coding-agent`.
//!
//! Re-evaluates the session's live permission rules and plan-mode overlay on
//! every post-spawn `task_input` / `task_stop` control call so newly added
//! `deny` rules, `dont_ask` mode, or active plan mode block control fail-closed
//! while leaving already-approved interactive `Ask` calls and direct `/tasks stop`
//! usable.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_core::{
    ErrorKind, LoomError, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_runtime::{LivePermissionSource, RuntimeSession};
use loom_tasks::{
    TASK_INPUT_TOOL_NAME, TASK_STOP_TOOL_NAME, TaskControlAction, TaskControlAuthorizer, TaskRecord,
};
use serde_json::json;

use crate::permission::{CodingPermissionPolicy, PlanModeState};

use super::state::CodingHostState;

/// Re-checks live session ownership, permission rules, and plan mode on every
/// post-spawn task control call without creating an `Arc` cycle with
/// [`CodingHostState`].
pub(crate) struct CodingTaskControlAuthorizer {
    session_id: Arc<Mutex<String>>,
    workspace: PathBuf,
    protected_paths: Vec<String>,
    plan: PlanModeState,
    fallback_mode: PermissionMode,
    fallback_rules: Vec<PermissionRule>,
    live_permissions: Option<LivePermissionSource>,
    subagent: Option<crate::subagent::SubagentHost>,
}

impl CodingTaskControlAuthorizer {
    pub(crate) fn initial(
        session_id: String,
        workspace: PathBuf,
        protected_paths: Vec<String>,
        plan: PlanModeState,
        permission_mode: PermissionMode,
        permission_rules: Vec<PermissionRule>,
    ) -> Self {
        Self {
            session_id: Arc::new(Mutex::new(session_id)),
            workspace,
            protected_paths,
            plan,
            fallback_mode: permission_mode,
            fallback_rules: permission_rules,
            live_permissions: None,
            subagent: None,
        }
    }

    pub(crate) fn from_session(session: &RuntimeSession, state: &CodingHostState) -> Self {
        Self {
            session_id: state.session_id_shared(),
            workspace: session.workspace().to_path_buf(),
            protected_paths: crate::permission::coding_protected_paths(
                session.services().config_dir(),
            ),
            plan: state.plan(),
            fallback_mode: session.live_permission_mode(),
            fallback_rules: session.permission_rules(),
            live_permissions: Some(session.live_permission_source()),
            subagent: Some(state.subagent().clone()),
        }
    }
}

impl TaskControlAuthorizer for CodingTaskControlAuthorizer {
    fn authorize(
        &self,
        caller_session_id: &str,
        record: &TaskRecord,
        action: &TaskControlAction,
    ) -> Result<(), LoomError> {
        let current_session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (tool_name, args) = match action {
            TaskControlAction::SendInput { data_bytes } => (
                TASK_INPUT_TOOL_NAME,
                json!({
                    "task_id": record.id.as_str(),
                    "origin_tool": record.authority.tool_name,
                    "data_bytes": data_bytes,
                }),
            ),
            TaskControlAction::Stop => (
                TASK_STOP_TOOL_NAME,
                json!({
                    "task_id": record.id.as_str(),
                    "origin_tool": record.authority.tool_name,
                }),
            ),
        };
        if caller_session_id != current_session_id {
            let Some(subagent) = &self.subagent else {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "control denied for task `{}`: caller session `{caller_session_id}` is not active",
                        record.id
                    ),
                )
                .with_retryable(false));
            };
            if caller_session_id != record.session_id
                || !subagent
                    .runtime()
                    .is_descendant_of(&current_session_id, caller_session_id)
            {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "control denied for task `{}`: caller session `{caller_session_id}` is not active",
                        record.id
                    ),
                )
                .with_retryable(false));
            }
            let child_ctx = subagent.context_for(caller_session_id)?;
            let child_mode = child_ctx.permission_snapshot.effective_mode();
            let request = PermissionRequest::new(
                format!("task-ctrl-{}", record.id),
                tool_name,
                args,
                child_mode,
                false,
            );
            return match child_ctx.permission_snapshot.evaluate(&request) {
                PermissionDecision::Allow | PermissionDecision::Ask { .. } => Ok(()),
                PermissionDecision::Deny { reason } => Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("task control `{tool_name}` denied: {reason}"),
                )
                .with_retryable(false)),
                PermissionDecision::UserRejected { reason } => Err(LoomError::new(
                    ErrorKind::UserRejected,
                    format!("task control `{tool_name}` rejected: {reason}"),
                )
                .with_retryable(false)),
                PermissionDecision::TimedOut { reason } => Err(LoomError::new(
                    ErrorKind::ApprovalTimeout,
                    format!("task control `{tool_name}` timed out: {reason}"),
                )
                .with_retryable(false)),
            };
        }

        let (mode, rules) = match &self.live_permissions {
            Some(live) => (live.mode(), live.rules()),
            None => (self.fallback_mode.clone(), self.fallback_rules.clone()),
        };

        let request = PermissionRequest::new(
            format!("task-ctrl-{}", record.id),
            tool_name,
            args,
            mode.clone(),
            false,
        );
        let engine = PolicyEngine::with_rules(mode, rules)
            .with_workspace_root(self.workspace.clone())
            .with_protected_paths(self.protected_paths.clone());
        let policy = CodingPermissionPolicy::new(engine, self.plan.clone());

        match policy.evaluate(&request) {
            PermissionDecision::Allow | PermissionDecision::Ask { .. } => Ok(()),
            PermissionDecision::Deny { reason } => Err(LoomError::new(
                ErrorKind::Permission,
                format!("task control `{tool_name}` denied: {reason}"),
            )
            .with_retryable(false)),
            PermissionDecision::UserRejected { reason } => Err(LoomError::new(
                ErrorKind::UserRejected,
                format!("task control `{tool_name}` rejected: {reason}"),
            )
            .with_retryable(false)),
            PermissionDecision::TimedOut { reason } => Err(LoomError::new(
                ErrorKind::ApprovalTimeout,
                format!("task control `{tool_name}` timed out: {reason}"),
            )
            .with_retryable(false)),
        }
    }
}
