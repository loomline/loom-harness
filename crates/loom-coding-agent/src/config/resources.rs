//! `[resources]` configuration merging and project skill-directory confinement.

use std::path::{Component, Path, PathBuf};

use super::detect_git_repo_root;

/// `[resources]`: visibility filters, extra skill roots, `.agents/skills`
/// discovery toggle, and prompt metadata budget over loaded skills, prompts,
/// and themes. User settings always apply; project settings apply only when
/// the project is trusted (enforced by [`super::Config::merged_with`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourcesSettings {
    #[serde(default)]
    pub filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_skill_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_agents_skills: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_metadata_max_bytes: Option<usize>,
    #[serde(skip)]
    pub project_extra_skill_dirs: Vec<String>,
}

impl ResourcesSettings {
    /// Merge a trusted project overlay onto user resource settings.
    ///
    /// Security invariants:
    /// - `include_agents_skills` is monotonic `false`: once disabled by the
    ///   user layer, a project overlay cannot re-enable it.
    /// - `skills_metadata_max_bytes` is narrowing-only: a project overlay can
    ///   reduce the effective cap (`min`) but cannot raise it above the
    ///   user/default cap or widen a finite cap to `0` (unbounded).
    pub(crate) fn merged_with(&self, overlay: &ResourcesSettings) -> ResourcesSettings {
        let mut filters = self.filters.clone();
        filters.extend(overlay.filters.iter().cloned());
        let mut project_extra_skill_dirs = self.project_extra_skill_dirs.clone();
        project_extra_skill_dirs.extend(overlay.extra_skill_dirs.iter().cloned());
        project_extra_skill_dirs.extend(overlay.project_extra_skill_dirs.iter().cloned());
        let include_agents_skills =
            match (self.include_agents_skills, overlay.include_agents_skills) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (user, project) => project.or(user),
            };
        let skills_metadata_max_bytes = merge_skills_metadata_max_bytes(
            self.skills_metadata_max_bytes,
            overlay.skills_metadata_max_bytes,
        );
        ResourcesSettings {
            filters,
            extra_skill_dirs: self.extra_skill_dirs.clone(),
            include_agents_skills,
            skills_metadata_max_bytes,
            project_extra_skill_dirs,
        }
    }
}

fn merge_skills_metadata_max_bytes(user: Option<usize>, project: Option<usize>) -> Option<usize> {
    match (user, project) {
        // Project omits the setting or attempts to disable the cap (`0`):
        // never widen a finite user/default cap to unbounded.
        (user, None | Some(0)) => user,
        // User explicitly chose unbounded (`0`): any positive project cap narrows it.
        (Some(0), Some(project_limit)) => Some(project_limit),
        // User chose a finite cap: project may only narrow it.
        (Some(user_limit), Some(project_limit)) => Some(user_limit.min(project_limit)),
        // User omitted the setting (default cap applies): project may only narrow it.
        (None, Some(project_limit)) => {
            Some(loom_resources::DEFAULT_SKILLS_METADATA_MAX_BYTES.min(project_limit))
        }
    }
}

/// Resolve a user-layer `extra_skill_dirs` entry with optional `~` expansion,
/// absolute paths, or paths relative to `config_dir`.
pub(crate) fn resolve_user_extra_skill_dir(
    raw: &str,
    config_dir: &Path,
    home: Option<&Path>,
) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home_dir) = home
    {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home_dir) = home
    {
        return home_dir.join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    }
}

/// Resolve a project-layer `extra_skill_dirs` entry confined to the repository
/// boundary (`detect_git_repo_root(workspace)` when present, otherwise
/// `workspace`).
///
/// Rejects NUL bytes, empty paths, tilde paths (`~`, `~/...`), absolute paths,
/// lexical escapes above the boundary, and symlinks (including ancestor or
/// dangling symlinks) that resolve outside the canonical boundary root.
pub(crate) fn resolve_project_extra_skill_dir(
    raw: &str,
    workspace: &Path,
) -> Result<PathBuf, &'static str> {
    if raw.contains('\0') {
        return Err("path contains NUL byte");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path is empty");
    }
    if trimmed.starts_with('~') {
        return Err("tilde paths are forbidden in project extra_skill_dirs");
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute()
        || rel
            .components()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
    {
        return Err("absolute paths are forbidden in project extra_skill_dirs");
    }

    let (effective_ws, boundary, canonical_boundary) = match std::fs::canonicalize(workspace) {
        Ok(canon_ws) => {
            let boundary = detect_git_repo_root(&canon_ws).unwrap_or_else(|| canon_ws.clone());
            (canon_ws, boundary.clone(), Some(boundary))
        }
        Err(_) => {
            let abs_ws = normalize_lexical(&absolutize(workspace));
            let boundary = detect_git_repo_root(&abs_ws)
                .map(|root| normalize_lexical(&root))
                .unwrap_or_else(|| abs_ws.clone());
            let canonical_boundary = std::fs::canonicalize(&boundary).ok();
            (abs_ws, boundary, canonical_boundary)
        }
    };

    let candidate_lexical = normalize_lexical(&effective_ws.join(rel));
    if !candidate_lexical.starts_with(&boundary) {
        return Err("path escapes repository boundary");
    }

    if let Some(canon_boundary) = canonical_boundary {
        for probe in candidate_lexical.ancestors() {
            if !probe.starts_with(&boundary) {
                break;
            }
            match std::fs::symlink_metadata(probe) {
                Ok(_) => match std::fs::canonicalize(probe) {
                    Ok(canon_probe) => {
                        if !canon_probe.starts_with(&canon_boundary) {
                            return Err("path resolves outside canonical repository boundary");
                        }
                    }
                    Err(_) => {
                        return Err("path contains unresolvable symlink or unreadable component");
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("failed to inspect path metadata"),
            }
        }
    } else if std::fs::symlink_metadata(&boundary).is_ok() {
        return Err("repository boundary cannot be canonicalized");
    }

    Ok(candidate_lexical)
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_extra_skill_dir_supports_tilde_absolute_and_relative() {
        let config_dir = Path::new("/cfg/loom");
        let home = Path::new("/home/alice");

        assert_eq!(
            resolve_user_extra_skill_dir("~/my-skills", config_dir, Some(home)),
            PathBuf::from("/home/alice/my-skills")
        );
        assert_eq!(
            resolve_user_extra_skill_dir("~", config_dir, Some(home)),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            resolve_user_extra_skill_dir("/opt/shared-skills", config_dir, Some(home)),
            PathBuf::from("/opt/shared-skills")
        );
        assert_eq!(
            resolve_user_extra_skill_dir("local-skills", config_dir, Some(home)),
            PathBuf::from("/cfg/loom/local-skills")
        );
        assert_eq!(
            resolve_user_extra_skill_dir("~/my-skills", config_dir, None),
            PathBuf::from("/cfg/loom/~/my-skills")
        );
    }

    #[test]
    fn project_extra_skill_dir_lexically_confines_nonexistent_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("future-ws");

        let ok = resolve_project_extra_skill_dir("nested/skills", &workspace).unwrap();
        assert_eq!(ok, workspace.join("nested/skills"));

        assert!(resolve_project_extra_skill_dir("../outside", &workspace).is_err());
        assert!(resolve_project_extra_skill_dir("../../outside", &workspace).is_err());
        assert!(resolve_project_extra_skill_dir("~", &workspace).is_err());
        assert!(resolve_project_extra_skill_dir("~/skills", &workspace).is_err());
        assert!(resolve_project_extra_skill_dir("/abs/skills", &workspace).is_err());
        assert!(resolve_project_extra_skill_dir("ok\0bad", &workspace).is_err());
        assert!(resolve_project_extra_skill_dir("   ", &workspace).is_err());
    }

    #[test]
    fn resources_settings_merge_enforces_monotonic_false_and_narrowing_cap() {
        let default_cap = loom_resources::DEFAULT_SKILLS_METADATA_MAX_BYTES;

        let user_disabled = ResourcesSettings {
            include_agents_skills: Some(false),
            skills_metadata_max_bytes: Some(2048),
            ..Default::default()
        };
        let project_widening = ResourcesSettings {
            include_agents_skills: Some(true),
            skills_metadata_max_bytes: Some(0),
            ..Default::default()
        };
        let merged = user_disabled.merged_with(&project_widening);
        assert_eq!(merged.include_agents_skills, Some(false));
        assert_eq!(merged.skills_metadata_max_bytes, Some(2048));

        let user_default = ResourcesSettings::default();
        assert_eq!(
            user_default
                .merged_with(&ResourcesSettings {
                    skills_metadata_max_bytes: Some(0),
                    ..Default::default()
                })
                .skills_metadata_max_bytes,
            None
        );
        assert_eq!(
            user_default
                .merged_with(&ResourcesSettings {
                    skills_metadata_max_bytes: Some(default_cap + 100),
                    ..Default::default()
                })
                .skills_metadata_max_bytes,
            Some(default_cap)
        );
        assert_eq!(
            user_default
                .merged_with(&ResourcesSettings {
                    skills_metadata_max_bytes: Some(256),
                    ..Default::default()
                })
                .skills_metadata_max_bytes,
            Some(256)
        );

        let user_unbounded = ResourcesSettings {
            skills_metadata_max_bytes: Some(0),
            ..Default::default()
        };
        assert_eq!(
            user_unbounded
                .merged_with(&ResourcesSettings {
                    skills_metadata_max_bytes: Some(4096),
                    ..Default::default()
                })
                .skills_metadata_max_bytes,
            Some(4096)
        );
        assert_eq!(
            user_unbounded
                .merged_with(&ResourcesSettings::default())
                .skills_metadata_max_bytes,
            Some(0)
        );
    }
}
