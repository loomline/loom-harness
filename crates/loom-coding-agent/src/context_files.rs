//! Instruction files loaded into the system prompt: `AGENTS.md` context
//! blocks, an optional `SYSTEM.md` override, and an optional
//! `APPEND_SYSTEM.md` suffix. Files are re-read per model call so edits apply
//! to a running session.

use std::path::{Path, PathBuf};

use loom_core::{Hook, LoomError, PromptSection};
use loom_runtime::{ContextFileEntry, ContextFilePolicy};

/// Upper bound on the combined `AGENTS.md` context body, in bytes.
pub const CONTEXT_MAX_BYTES: usize = loom_runtime::DEFAULT_CONTEXT_MAX_BYTES;

/// Coding-agent instruction file policy: trust-gated `SYSTEM.md` and
/// `APPEND_SYSTEM.md` overrides around the merged `AGENTS.md` ancestry.
fn context_policy() -> ContextFilePolicy {
    ContextFilePolicy::new([
        ContextFileEntry::nearest("system", "System", "SYSTEM.md")
            .require_trust(true)
            .without_max_bytes(),
        ContextFileEntry::merged_ancestors("context", "Context", "AGENTS.md")
            .with_max_bytes(CONTEXT_MAX_BYTES),
        ContextFileEntry::nearest("system_append", "System Append", "APPEND_SYSTEM.md")
            .require_trust(true)
            .without_max_bytes(),
    ])
}

/// Load the context, system override, and appended system sections for
/// `workspace`, failing closed on project instructions. Missing files yield no
/// sections.
pub fn load_context_sections(workspace: &Path, user_config_dir: &Path) -> Vec<PromptSection> {
    load_context_sections_with_trust(workspace, user_config_dir, false)
}

/// Loads instruction sections with explicit project trust: workspace and
/// ancestor `SYSTEM.md`/`APPEND_SYSTEM.md` require trust, while `AGENTS.md`
/// continues to follow the documented ancestry hierarchy.
pub fn load_context_sections_with_trust(
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
) -> Vec<PromptSection> {
    loom_runtime::load_context_files(
        workspace,
        Some(user_config_dir),
        trust_project,
        &context_policy(),
    )
    .into_prompt_sections()
}

/// Re-apply context instructions to an existing section list. Existing
/// `context`, `system`, and `system_append` sections are replaced; a
/// `SYSTEM.md` override removes the default `role` and `guidelines` sections.
pub fn apply_context_sections(
    sections: &mut Vec<PromptSection>,
    workspace: &Path,
    user_config_dir: &Path,
) {
    apply_context_sections_with_trust(sections, workspace, user_config_dir, false);
}

/// Re-applies instruction sections with explicit project trust.
pub fn apply_context_sections_with_trust(
    sections: &mut Vec<PromptSection>,
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
) {
    apply_context_sections_with_options(
        sections,
        workspace,
        user_config_dir,
        trust_project,
        true,
        false,
    );
}

/// Re-applies instruction sections with explicit project trust, context-file
/// injection toggle (`AGENTS.md`), and `exclude_default_components` behavior.
pub fn apply_context_sections_with_options(
    sections: &mut Vec<PromptSection>,
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
    inject_context_files: bool,
    exclude_default_components: bool,
) {
    let loaded = load_context_sections_with_trust(workspace, user_config_dir, trust_project);
    let system = if exclude_default_components {
        None
    } else {
        loaded
            .iter()
            .find(|section| section.id == "system")
            .cloned()
    };
    let context = if inject_context_files {
        loaded
            .iter()
            .find(|section| section.id == "context")
            .cloned()
    } else {
        None
    };
    let system_append = if exclude_default_components {
        None
    } else {
        loaded
            .iter()
            .find(|section| section.id == "system_append")
            .cloned()
    };

    sections
        .retain(|section| !matches!(section.id.as_str(), "context" | "system" | "system_append"));
    let role_position = sections.iter().position(|section| section.id == "role");
    if system.is_some() {
        sections.retain(|section| section.id != "role" && section.id != "guidelines");
    }
    if let Some(section) = system {
        let index = role_position.unwrap_or(0).min(sections.len());
        sections.insert(index, section);
    } else if !exclude_default_components {
        // Removing a previously loaded SYSTEM.md restores the canonical
        // default sections instead of leaving the prompt mutated forever.
        if !sections.iter().any(|section| section.id == "role") {
            sections.insert(0, crate::prompt::default_role_section());
        }
        if !sections.iter().any(|section| section.id == "guidelines") {
            let index = sections
                .iter()
                .position(|section| section.id == "system_append")
                .unwrap_or(sections.len());
            sections.insert(index, crate::prompt::default_guidelines_section());
        }
    }
    if let Some(section) = context {
        let index = sections
            .iter()
            .position(|section| section.id == "workspace")
            .map(|position| position + 1)
            .or_else(|| {
                sections
                    .iter()
                    .position(|section| section.id == "system")
                    .map(|position| position + 1)
            })
            .or_else(|| {
                sections
                    .iter()
                    .position(|section| section.id == "role")
                    .map(|position| position + 1)
            })
            .unwrap_or(0);
        sections.insert(index, section);
    }
    if let Some(section) = system_append {
        sections.push(section);
    }
}

/// Hook that re-reads instruction files before every model call so edits to
/// `AGENTS.md`, `SYSTEM.md`, or `APPEND_SYSTEM.md` apply within a live
/// session.
#[derive(Debug, Clone)]
pub struct ContextPromptHook {
    pub workspace: PathBuf,
    pub user_config_dir: PathBuf,
    trust_project: Option<bool>,
    inject_context_files: bool,
    exclude_default_components: bool,
}

impl ContextPromptHook {
    pub fn new(workspace: impl Into<PathBuf>, user_config_dir: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            user_config_dir: user_config_dir.into(),
            trust_project: None,
            inject_context_files: true,
            exclude_default_components: false,
        }
    }

    pub fn with_trust_project(mut self, trust_project: bool) -> Self {
        self.trust_project = Some(trust_project);
        self
    }

    pub fn with_inject_context_files(mut self, inject: bool) -> Self {
        self.inject_context_files = inject;
        self
    }

    pub fn with_exclude_default_components(mut self, exclude: bool) -> Self {
        self.exclude_default_components = exclude;
        self
    }

    /// Rebind the hook to another workspace while keeping the user config
    /// directory and project trust policy.
    pub fn for_workspace(&self, workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            user_config_dir: self.user_config_dir.clone(),
            trust_project: self.trust_project,
            inject_context_files: self.inject_context_files,
            exclude_default_components: self.exclude_default_components,
        }
    }
}

#[async_trait::async_trait]
impl Hook for ContextPromptHook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        // Explicit per-hook trust only: a hook without a trust decision fails
        // closed instead of consulting shared process state.
        let trusted = self.trust_project.unwrap_or(false);
        apply_context_sections_with_options(
            sections,
            &self.workspace,
            &self.user_config_dir,
            trusted,
            self.inject_context_files,
            self.exclude_default_components,
        );
        Ok(())
    }
}
