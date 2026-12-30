//! Hooks contributed by [`super::PlanExtension`].

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, RequestContext,
    ToolCallPayload, ToolGate,
};

use super::is_plan_tool;
use super::tools::EXIT_PLAN_MODE_TOOL;
use crate::permission::PlanModeState;
use crate::prompt::PLAN_CONTEXT_MAX_CHARS;

pub const PLAN_REQUEST_CONTEXT_SOURCE: &str = "coding_agent:plan";

const PLAN_WRITE_DENIED: &str =
    "plan mode is read-only; only files under the session plans directory may be modified";

fn is_strictly_read_only(call: &ToolCallPayload) -> bool {
    call.read_only && call.annotations.read_only_hint && !call.annotations.destructive_hint
}

fn truncate_plan_preview(contents: &str, max_chars: usize) -> (&str, bool) {
    match contents.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&contents[..byte_idx], true),
        None => (contents, false),
    }
}

/// Fail-closed pre-call gate marking non-read-only mutating tools temporarily
/// unavailable (`ToolGate::Unavailable`) while plan mode is active, keeping
/// `S0` tool schemas byte-stable across mode toggles. Requires approval before
/// `exit_plan_mode` and allows confined plan-directory edits.
pub struct PlanBeforeToolCallHook {
    plan: PlanModeState,
}

impl PlanBeforeToolCallHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Hook for PlanBeforeToolCallHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if !self.plan.is_active() {
            return Ok(ToolGate::Allow);
        }
        if call.tool_name == EXIT_PLAN_MODE_TOOL {
            return Ok(ToolGate::Ask {
                reason: "approve plan before leaving plan mode".to_string(),
            });
        }
        if is_plan_tool(&call.tool_name) || is_strictly_read_only(call) {
            return Ok(ToolGate::Allow);
        }
        if call.annotations.file_edit_hint && !call.annotations.destructive_hint {
            let path_key = call.annotations.path_arg.as_deref().unwrap_or("path");
            if let Some(raw_path) = call.arguments.get(path_key).and_then(|v| v.as_str())
                && self.plan.allows_write_path(raw_path)
            {
                return Ok(ToolGate::Allow);
            }
            return Ok(ToolGate::Unavailable {
                state: "plan_mode".to_string(),
                reason: PLAN_WRITE_DENIED.to_string(),
            });
        }
        Ok(ToolGate::Unavailable {
            state: "plan_mode".to_string(),
            reason: format!(
                "plan mode is read-only; tool `{}` is unavailable until the plan is approved",
                call.tool_name
            ),
        })
    }
}

/// Injects a bounded 1-line plan-mode hint (and optional bounded preview of
/// the session plan file) into S3 (`request_context`) while plan mode is
/// active so toggling plan mode never mutates `S0` system prompt sections or
/// invalidates prompt caches, and completed plans stop polluting context after
/// exiting plan mode.
pub struct PlanRequestContextHook {
    plan: PlanModeState,
    inject_when_inactive: bool,
}

impl PlanRequestContextHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self {
            plan,
            inject_when_inactive: false,
        }
    }

    /// Opt in to injecting persisted plan contents even after plan mode is
    /// deactivated. Defaults to `false`.
    pub fn with_inject_when_inactive(mut self, inject_when_inactive: bool) -> Self {
        self.inject_when_inactive = inject_when_inactive;
        self
    }
}

#[async_trait]
impl Hook for PlanRequestContextHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let active = self.plan.is_active();
        if !active && !self.inject_when_inactive {
            return Ok(Vec::new());
        }
        let contents = self.plan.plan_contents();
        if !active && contents.is_none() {
            return Ok(Vec::new());
        }

        let plan_path = self.plan.plan_path();
        let path_display = plan_path.display();
        let mut parts = Vec::new();
        if active {
            parts.push(format!(
                "Plan mode is active (read-only): inspect with read-only tools, write plan at {path_display} (`write_plan`), and submit with `exit_plan_mode`."
            ));
        }
        if let Some(contents) = contents {
            let (preview, truncated) = truncate_plan_preview(&contents, PLAN_CONTEXT_MAX_CHARS);
            if truncated {
                parts.push(format!(
                    "Current plan ({path_display}):\n{preview}\n...[truncated; read {path_display} for the full plan]"
                ));
            } else {
                parts.push(format!("Current plan ({path_display}):\n{preview}"));
            }
        }

        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text(parts.join("\n\n"))],
                MessageProvenance {
                    source: PLAN_REQUEST_CONTEXT_SOURCE.to_string(),
                    trust: ContextTrust::Trusted,
                    kind: "plan_context".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_PLAN)
            .with_dedupe_key(PLAN_REQUEST_CONTEXT_SOURCE),
        ])
    }
}
