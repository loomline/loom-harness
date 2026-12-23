use std::path::Path;

use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, PromptSection,
    RequestContext, SystemPrompt, ToolDefinition,
};
use loom_resources::ResourceSet;
use loom_runtime::PromptParts;

use crate::permission::PlanModeState;

/// Maximum inline plan characters included in S3 `request_context` before
/// truncating with a pointer to read the full plan file.
pub const PLAN_CONTEXT_MAX_CHARS: usize = 2_000;

const PLAN_MODE_CONSTRAINT: &str = "Plan mode is active (read-only; only plan file edits are permitted until the plan is approved).";

pub const GUIDELINES: [&str; 6] = [
    "- Use tools to inspect and modify files in the workspace.",
    "- Prefer read and edit over bash for file edits.",
    "- Paths are resolved relative to the workspace.",
    "- For non-trivial tasks, use enter_plan_mode to plan and exit_plan_mode to submit the plan for approval.",
    "- Keep answers concise.",
    "- Report what changed.",
];

const ROLE_BODY: &str = "You are loom, a coding agent working in the user's workspace.";

pub(crate) fn default_role_section() -> PromptSection {
    PromptSection::new("role", "Role", ROLE_BODY)
}

pub(crate) fn default_guidelines_section() -> PromptSection {
    PromptSection::new("guidelines", "Guidelines", GUIDELINES.join("\n"))
}

/// Structured, deterministic system prompt. Sections stay addressable so
/// snapshots can report per-section changes; the wire prompt is `render()`.
/// Project trust defaults to false (fail closed); callers with a trust
/// decision use [`build_system_prompt_sections_with_trust`].
pub fn build_system_prompt_sections(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
) -> SystemPrompt {
    build_system_prompt_sections_with_trust(workspace, tools, resources, false)
}

/// Builds the prompt sections with explicit project trust for instruction
/// overrides (`SYSTEM.md`/`APPEND_SYSTEM.md`).
pub fn build_system_prompt_sections_with_trust(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
    trust_project: bool,
) -> SystemPrompt {
    build_system_prompt_sections_inner(
        workspace,
        tools,
        resources,
        trust_project,
        &crate::session::config_dir(workspace),
        Some(loom_resources::DEFAULT_SKILLS_METADATA_MAX_BYTES),
    )
}

fn build_system_prompt_sections_inner(
    workspace: &Path,
    _tools: &[ToolDefinition],
    resources: &ResourceSet,
    trust_project: bool,
    config_dir: &Path,
    skills_metadata_max_bytes: Option<usize>,
) -> SystemPrompt {
    let workspace_path = std::fs::canonicalize(workspace)
        .or_else(|_| std::path::absolute(workspace))
        .unwrap_or_else(|_| workspace.to_path_buf());

    // Tool schemas already travel in `ModelRequest.tools`; omitting a static
    // `# Tools` copy from S0 prevents token duplication and stale S0 text
    // after `tool_search` or `tool_loadout`. Mutable plan contents live in S3
    // via `PlanPromptHook::request_context` so plan edits preserve S0 cache.
    let mut parts = PromptParts::new()
        .with_role(default_role_section())
        .with_environment(PromptSection::new(
            "workspace",
            "Workspace",
            workspace_path.display().to_string(),
        ));
    if let Some(skills) = resources.skills_metadata_body_with_budget(skills_metadata_max_bytes) {
        parts = parts.with_instruction(PromptSection::new("skills", "Skills", skills));
    }
    parts = parts.with_guidelines(default_guidelines_section());
    let mut prompt: SystemPrompt = loom_runtime::build_prompt(&parts);
    crate::context_files::apply_context_sections_with_trust(
        &mut prompt.sections,
        workspace,
        config_dir,
        trust_project,
    );
    prompt
}

fn truncate_plan_preview(contents: &str, max_chars: usize) -> (&str, bool) {
    match contents.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&contents[..byte_idx], true),
        None => (contents, false),
    }
}

/// Injects active plan mode status and a bounded preview + path handle of the
/// session plan into S3 (`request_context`) on every model call. Keeping
/// mutable plan state out of S0 (`SystemPrompt`) prevents plan edits from
/// invalidating the system prompt cache or bumping `context_epoch`.
pub struct PlanPromptHook {
    plan: PlanModeState,
}

impl PlanPromptHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait::async_trait]
impl Hook for PlanPromptHook {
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
            let path_display = self.plan.plan_path().display();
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
                    source: "coding_agent:plan".to_string(),
                    trust: ContextTrust::Trusted,
                    kind: "plan_context".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_PLAN)
            .with_dedupe_key("coding_agent:plan"),
        ])
    }
}

/// Rendered system prompt text for backward-compatible callers and snapshots.
pub fn build_system_prompt(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
) -> String {
    build_system_prompt_sections(workspace, tools, resources).render()
}

pub(crate) fn system_prompt_for_with_trust_and_config_dir_and_budget(
    workspace: &Path,
    definitions: &[ToolDefinition],
    resources: &ResourceSet,
    trust_project: bool,
    config_dir: &Path,
    skills_metadata_max_bytes: Option<usize>,
) -> SystemPrompt {
    build_system_prompt_sections_inner(
        workspace,
        definitions,
        resources,
        trust_project,
        config_dir,
        skills_metadata_max_bytes,
    )
}
