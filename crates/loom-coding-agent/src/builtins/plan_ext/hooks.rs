//! Hooks contributed by [`super::PlanExtension`].

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, PromptSection,
    RequestContext, ToolCallPayload, ToolGate, ToolLoadout,
};

use super::is_plan_tool;
use super::tools::EXIT_PLAN_MODE_TOOL;
use crate::permission::PlanModeState;
use crate::prompt::PLAN_CONTEXT_MAX_CHARS;

pub const PLAN_MODE_SECTION_ID: &str = "plan_mode";
pub const PLAN_MODE_SECTION_TITLE: &str = "Plan Mode";
pub const PLAN_REQUEST_CONTEXT_SOURCE: &str = "coding_agent:plan";

const PLAN_MODE_CONSTRAINT: &str = "Plan mode is active (read-only; only plan file edits are permitted until the plan is approved).";
const PLAN_WRITE_DENIED: &str =
    "plan mode is read-only; only files under .loom/plans may be modified";

fn truncate_plan_preview(contents: &str, max_chars: usize) -> (&str, bool) {
    match contents.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&contents[..byte_idx], true),
        None => (contents, false),
    }
}

/// Narrows active model-visible tools while plan mode is active using
/// declarative `ToolAnnotations`, hiding non-read-only mutating tools while
/// preserving read-only inspection tools and Plan Mode tools.
pub struct PlanToolLoadoutHook {
    plan: PlanModeState,
}

impl PlanToolLoadoutHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Hook for PlanToolLoadoutHook {
    async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        if !self.plan.is_active() {
            return Ok(());
        }
        let to_hide: Vec<String> = loadout
            .descriptors()
            .iter()
            .filter(|desc| {
                let is_plan = is_plan_tool(&desc.name);
                let is_read_only = desc.read_only && desc.annotations.read_only_hint;
                !is_plan && !is_read_only
            })
            .map(|desc| desc.name.clone())
            .collect();
        for name in to_hide {
            loadout.hide_declaration(&name);
        }
        Ok(())
    }
}

/// Fail-closed pre-call gate blocking non-read-only mutating tools while plan
/// mode is active, requiring approval before `exit_plan_mode`, and allowing
/// confined plan-directory edits.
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
    async fn before_tool_call(&self, call: &mut ToolCallPayload) -> Result<ToolGate, LoomError> {
        if !self.plan.is_active() {
            return Ok(ToolGate::Allow);
        }
        if call.tool_name == EXIT_PLAN_MODE_TOOL {
            return Ok(ToolGate::Ask {
                reason: "approve plan before leaving plan mode".to_string(),
            });
        }
        if is_plan_tool(&call.tool_name) || call.annotations.read_only_hint {
            return Ok(ToolGate::Allow);
        }
        if call.annotations.file_edit_hint && !call.annotations.destructive_hint {
            let path_key = call.annotations.path_arg.as_deref().unwrap_or("path");
            if let Some(raw_path) = call.arguments.get(path_key).and_then(|v| v.as_str())
                && self.plan.allows_write_path(raw_path)
            {
                return Ok(ToolGate::Allow);
            }
            return Ok(ToolGate::DenyToModel {
                reason: PLAN_WRITE_DENIED.to_string(),
            });
        }
        Ok(ToolGate::DenyToModel {
            reason: format!(
                "plan mode is read-only; tool `{}` is unavailable until the plan is approved",
                call.tool_name
            ),
        })
    }
}

/// Injects static plan-mode guidance into the system prompt (`on_system_prompt`)
/// while plan mode is active, keeping mutable plan contents out of S0 so plan
/// edits do not invalidate prompt caching.
pub struct PlanSystemPromptHook {
    plan: PlanModeState,
}

impl PlanSystemPromptHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Hook for PlanSystemPromptHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        sections.retain(|section| section.id != PLAN_MODE_SECTION_ID);
        if !self.plan.is_active() {
            return Ok(());
        }
        let body = format!(
            "{PLAN_MODE_CONSTRAINT}\nInspect the workspace with read-only tools, author your plan at {} (using `write_plan`), and submit it with `exit_plan_mode` for approval.",
            self.plan.plan_path().display()
        );
        sections.push(PromptSection::new(
            PLAN_MODE_SECTION_ID,
            PLAN_MODE_SECTION_TITLE,
            body,
        ));
        Ok(())
    }
}

/// Injects active plan mode status and a bounded preview + path handle of the
/// session plan file into S3 (`request_context`) on every model call.
pub struct PlanRequestContextHook {
    plan: PlanModeState,
}

impl PlanRequestContextHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Hook for PlanRequestContextHook {
    async fn request_context(
        &self,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let active = self.plan.is_active();
        let contents = self.plan.plan_contents();
        if !active && contents.is_none() {
            return Ok(Vec::new());
        }

        let mut parts = Vec::new();
        if active {
            parts.push(PLAN_MODE_CONSTRAINT.to_string());
        }
        if let Some(contents) = contents {
            let plan_path = self.plan.plan_path();
            let path_display = plan_path.display();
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
