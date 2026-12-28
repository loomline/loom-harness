//! New-project onboarding: local `.loom/` and `.agents/skills/` resource
//! inventory scanner.
//!
//! Never reads file contents, never calls a model, and never allows a project's
//! own `.loom/config.toml` to trust itself. Trust decisions live exclusively
//! in `<config_dir>/trust.json`.

use std::path::{Path, PathBuf};

use crate::config::detect_git_repo_root;

/// Summary of project-level resources that require explicit user trust.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectTrustInventory {
    pub has_config_toml: bool,
    pub has_mcp_json: bool,
    pub extensions_count: usize,
    pub packages_count: usize,
    pub skills_count: usize,
    pub prompts_count: usize,
    pub agents_count: usize,
    pub themes_count: usize,
    pub agents_skills_count: usize,
}

impl ProjectTrustInventory {
    /// Whether any trust-gated project resource was found.
    pub fn has_any(&self) -> bool {
        self.has_config_toml
            || self.has_mcp_json
            || self.extensions_count > 0
            || self.packages_count > 0
            || self.skills_count > 0
            || self.prompts_count > 0
            || self.agents_count > 0
            || self.themes_count > 0
            || self.agents_skills_count > 0
    }

    /// Compact human-readable summary of discovered resources.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.has_config_toml {
            parts.push(".loom/config.toml".to_string());
        }
        if self.has_mcp_json {
            parts.push(".loom/mcp.json".to_string());
        }
        if self.extensions_count > 0 {
            parts.push(format!(".loom/extensions ({})", self.extensions_count));
        }
        if self.packages_count > 0 {
            parts.push(format!(".loom/packages ({})", self.packages_count));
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
        if self.themes_count > 0 {
            parts.push(format!(".loom/themes ({})", self.themes_count));
        }
        if self.agents_skills_count > 0 {
            parts.push(format!(".agents/skills ({})", self.agents_skills_count));
        }
        parts.join(", ")
    }
}

/// Inspect `<workspace>/.loom/` and `.agents/skills/` (in `<workspace>` and
/// ancestor directories up to the git repo root or filesystem root, strictly
/// excluding `~/.agents/skills`) without reading file contents or calling a
/// model.
pub fn scan_project_trust_inventory(workspace: &Path) -> ProjectTrustInventory {
    let loom_dir = workspace.join(".loom");
    let (
        has_config_toml,
        has_mcp_json,
        extensions_count,
        packages_count,
        skills_count,
        prompts_count,
        agents_count,
        themes_count,
    ) = if loom_dir.is_dir() {
        (
            loom_dir.join("config.toml").is_file(),
            loom_dir.join("mcp.json").is_file(),
            count_dir_entries(&loom_dir.join("extensions")),
            count_dir_entries(&loom_dir.join("packages")),
            count_dir_entries(&loom_dir.join("skills")),
            count_dir_entries(&loom_dir.join("prompts")),
            count_dir_entries(&loom_dir.join("agents")),
            count_dir_entries(&loom_dir.join("themes")),
        )
    } else {
        (false, false, 0, 0, 0, 0, 0, 0)
    };

    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let agents_skills_count = count_agents_skills_with_home(workspace, home.as_deref());

    ProjectTrustInventory {
        has_config_toml,
        has_mcp_json,
        extensions_count,
        packages_count,
        skills_count,
        prompts_count,
        agents_count,
        themes_count,
        agents_skills_count,
    }
}

/// Count non-hidden entries in `.agents/skills/` across `workspace` and
/// ancestor directories up to the git repo root (when inside a repo) or
/// `workspace` itself (outside any git repo), strictly excluding
/// `<home>/.agents/skills`.
pub(crate) fn count_agents_skills_with_home(workspace: &Path, home: Option<&Path>) -> usize {
    let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let boundary_root = detect_git_repo_root(&canonical_ws).unwrap_or_else(|| canonical_ws.clone());
    let excluded_home_skills = home.map(|home_dir| {
        let raw = home_dir.join(".agents").join("skills");
        let canon = std::fs::canonicalize(&raw).unwrap_or_else(|_| {
            let canon_home =
                std::fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf());
            canon_home.join(".agents").join("skills")
        });
        (raw, canon)
    });

    let mut total = 0usize;
    for ancestor in canonical_ws.ancestors() {
        let candidate = ancestor.join(".agents").join("skills");
        if candidate.is_dir() {
            let is_home_skills = excluded_home_skills.as_ref().is_some_and(|(raw, canon)| {
                let candidate_canon =
                    std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                candidate == *raw || candidate_canon == *canon
            });
            if !is_home_skills {
                total += count_dir_entries(&candidate);
            }
        }
        if ancestor == boundary_root.as_path() {
            break;
        }
    }
    total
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
    fn scans_all_loom_resources_and_formats_summary() {
        let dir = tempfile::tempdir().unwrap();
        // Bound git root to tempdir so unrelated ancestor dirs cannot pollute counts.
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let loom = dir.path().join(".loom");
        std::fs::create_dir_all(loom.join("extensions/ext-a")).unwrap();
        std::fs::create_dir_all(loom.join("packages/pkg-a")).unwrap();
        std::fs::create_dir_all(loom.join("skills/a")).unwrap();
        std::fs::create_dir_all(loom.join("skills/b")).unwrap();
        std::fs::create_dir_all(loom.join("prompts")).unwrap();
        std::fs::create_dir_all(loom.join("agents")).unwrap();
        std::fs::create_dir_all(loom.join("themes")).unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/s1")).unwrap();
        std::fs::write(loom.join("config.toml"), "model = \"x\"\n").unwrap();
        std::fs::write(loom.join("mcp.json"), "{}\n").unwrap();
        std::fs::write(loom.join("prompts/review.md"), "review").unwrap();
        std::fs::write(loom.join("agents/helper.md"), "helper").unwrap();
        std::fs::write(loom.join("themes/dark.json"), "{}").unwrap();
        // Dotfiles are ignored.
        std::fs::write(loom.join("skills/.hidden"), "ignored").unwrap();

        let inv = scan_project_trust_inventory(dir.path());
        assert!(inv.has_any());
        assert!(inv.has_config_toml);
        assert!(inv.has_mcp_json);
        assert_eq!(inv.extensions_count, 1);
        assert_eq!(inv.packages_count, 1);
        assert_eq!(inv.skills_count, 2);
        assert_eq!(inv.prompts_count, 1);
        assert_eq!(inv.agents_count, 1);
        assert_eq!(inv.themes_count, 1);
        assert_eq!(inv.agents_skills_count, 1);
        assert_eq!(
            inv.summary(),
            ".loom/config.toml, .loom/mcp.json, .loom/extensions (1), .loom/packages (1), .loom/skills (2), .loom/prompts (1), .loom/agents (1), .loom/themes (1), .agents/skills (1)"
        );
    }

    #[test]
    fn excludes_home_agents_skills_and_stops_at_git_repo_root() {
        let root = tempfile::tempdir().unwrap();
        // Outside repo root: should not be counted when nested workspace has .git.
        std::fs::create_dir_all(root.path().join(".agents/skills/outside")).unwrap();

        let repo = root.path().join("repo");
        let sub = repo.join("packages/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".agents/skills/repo-skill")).unwrap();
        std::fs::create_dir_all(sub.join(".agents/skills/app-skill")).unwrap();

        assert_eq!(
            count_agents_skills_with_home(&sub, Some(root.path().join("other-home").as_path())),
            2
        );

        // When HOME == workspace, workspace's own ~/.agents/skills must be excluded.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".git")).unwrap();
        std::fs::create_dir_all(home.path().join(".agents/skills/user-global")).unwrap();
        assert_eq!(
            count_agents_skills_with_home(home.path(), Some(home.path())),
            0
        );
        // When workspace is a subdir of HOME without a .git boundary, HOME/.agents/skills
        // is still excluded while the workspace's own .agents/skills is counted.
        let child = home.path().join("proj");
        std::fs::create_dir_all(child.join(".agents/skills/local")).unwrap();
        assert_eq!(count_agents_skills_with_home(&child, Some(home.path())), 1);
    }

    #[test]
    fn outside_git_repo_does_not_count_ancestor_agents_skills_above_workspace() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("a/b/ws");
        std::fs::create_dir_all(root.path().join(".agents/skills/outside-root")).unwrap();
        std::fs::create_dir_all(root.path().join("a/.agents/skills/outside-a")).unwrap();
        std::fs::create_dir_all(ws.join(".agents/skills/inside-ws")).unwrap();

        let other_home = root.path().join("other-home");
        assert_eq!(count_agents_skills_with_home(&ws, Some(&other_home)), 1);
    }
}
