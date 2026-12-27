//! New-project onboarding: local `.loom/` resource inspection and trust prompt.
//!
//! Never calls a model and never allows a project's own `.loom/config.toml` to
//! trust itself. Trust and dismissal decisions are persisted exclusively in the
//! user-level `~/.loom/state.json`.

use std::io::{self, IsTerminal, Write};
use std::path::Path;

use crate::config::{Config, OnboardingState};

/// Summary of project-level `.loom/` resources that require explicit trust.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectTrustInventory {
    pub has_config_toml: bool,
    pub skills_count: usize,
    pub prompts_count: usize,
    pub agents_count: usize,
}

impl ProjectTrustInventory {
    /// Whether any trust-gated `.loom/` resource was found.
    pub fn has_any(&self) -> bool {
        self.has_config_toml
            || self.skills_count > 0
            || self.prompts_count > 0
            || self.agents_count > 0
    }

    /// Compact human-readable summary of discovered resources.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.has_config_toml {
            parts.push(".loom/config.toml".to_string());
        }
        if self.skills_count > 0 {
            parts.push(format!(".loom/skills ({})", self.skills_count));
        }
        if self.prompts_count > 0 {
            parts.push(format!(".loom/prompts ({})", self.prompts_count));
        }
        if self.agents_count > 0 {
            parts.push(format!(".loom/agents ({})", self.agents_count));
        }
        parts.join(", ")
    }
}

/// Inspect `<workspace>/.loom/` locally without reading file contents or calling a model.
pub fn scan_project_trust_inventory(workspace: &Path) -> ProjectTrustInventory {
    let loom_dir = workspace.join(".loom");
    if !loom_dir.is_dir() {
        return ProjectTrustInventory::default();
    }
    ProjectTrustInventory {
        has_config_toml: loom_dir.join("config.toml").is_file(),
        skills_count: count_dir_entries(&loom_dir.join("skills")),
        prompts_count: count_dir_entries(&loom_dir.join("prompts")),
        agents_count: count_dir_entries(&loom_dir.join("agents")),
    }
}

/// Return the inventory when the user should be asked whether to trust `workspace`.
pub fn should_prompt_project_trust(
    workspace: &Path,
    config: &Config,
    state: &OnboardingState,
) -> Option<ProjectTrustInventory> {
    if config.trust_project
        || state.is_project_trusted(workspace)
        || state.is_project_dismissed(workspace)
    {
        return None;
    }
    let inventory = scan_project_trust_inventory(workspace);
    inventory.has_any().then_some(inventory)
}

/// Apply persisted user-level trust and, on interactive TTYs, prompt once for
/// previously unseen untrusted `.loom/` resources.
pub fn resolve_project_trust(
    workspace: &Path,
    config: &mut Config,
    state: &mut OnboardingState,
    state_path: Option<&Path>,
) {
    if state.is_project_trusted(workspace) {
        config.trust_project = true;
        return;
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return;
    }
    let Some(inventory) = should_prompt_project_trust(workspace, config, state) else {
        return;
    };

    println!("\n◆ New project detected: {}", workspace.display());
    println!("  Found project-level resources: {}", inventory.summary());
    print!("  Trust this project and load these .loom/ resources? [y/N]: ");
    if io::stdout().flush().is_err() {
        return;
    }
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return;
    }
    let trimmed = answer.trim().to_ascii_lowercase();
    if trimmed == "y" || trimmed == "yes" {
        config.trust_project = true;
        state.trust_project(workspace);
    } else {
        config.trust_project = false;
        state.dismiss_project(workspace);
    }
    if let Some(path) = state_path {
        let _ = state.save_to(path);
    }
}

fn count_dir_entries(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_none_or(|name| !name.starts_with('.'))
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_loom_resources_and_formats_summary() {
        let dir = tempfile::tempdir().unwrap();
        let loom = dir.path().join(".loom");
        std::fs::create_dir_all(loom.join("skills/a")).unwrap();
        std::fs::create_dir_all(loom.join("skills/b")).unwrap();
        std::fs::create_dir_all(loom.join("prompts")).unwrap();
        std::fs::write(loom.join("config.toml"), "model = \"x\"\n").unwrap();
        std::fs::write(loom.join("prompts/review.md"), "review").unwrap();

        let inv = scan_project_trust_inventory(dir.path());
        assert!(inv.has_any());
        assert!(inv.has_config_toml);
        assert_eq!(inv.skills_count, 2);
        assert_eq!(inv.prompts_count, 1);
        assert_eq!(inv.agents_count, 0);
        assert_eq!(
            inv.summary(),
            ".loom/config.toml, .loom/skills (2), .loom/prompts (1)"
        );
    }

    #[test]
    fn skips_prompt_when_trusted_dismissed_or_empty() {
        let empty_dir = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let mut state = OnboardingState::default();
        assert!(should_prompt_project_trust(empty_dir.path(), &cfg, &state).is_none());

        let repo_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo_dir.path().join(".loom/skills/demo")).unwrap();
        assert!(should_prompt_project_trust(repo_dir.path(), &cfg, &state).is_some());

        state.dismiss_project(repo_dir.path());
        assert!(should_prompt_project_trust(repo_dir.path(), &cfg, &state).is_none());

        state.trust_project(repo_dir.path());
        assert!(should_prompt_project_trust(repo_dir.path(), &cfg, &state).is_none());
    }
}
