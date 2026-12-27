//! `[resources]` configuration merging, validation, option building, and
//! project skill-directory confinement.

use std::path::{Component, Path, PathBuf};

use loom_core::LoomError;
use loom_resources::{
    DEFAULT_ANCESTOR_BASE_PRECEDENCE, DEFAULT_MANIFEST_SKILLS_PRECEDENCE,
    DEFAULT_SKILL_BODY_MAX_BYTES, DEFAULT_SKILL_BUNDLE_MAX_BYTES,
    DEFAULT_SKILLS_METADATA_MAX_BYTES, DEFAULT_VERSIONED_CHANNEL, ManifestSpec,
    ResourceLoadOptions, ResourceSource, SkillDirSpec, SkillOriginScope, SkillRootSpec,
    collect_ancestor_skill_roots,
};
use loom_runtime::ResourceReloadPolicy;

use super::{DEFAULT_STATE_DIR_NAME, detect_git_repo_root};

/// Precedence for workspace-local legacy `.agent/skills`: strictly above
/// ancestor roots (`DEFAULT_ANCESTOR_BASE_PRECEDENCE = 100`) and strictly below
/// workspace `.agents/skills` (`1_000`) and `.loom/skills` (`2_000`).
const DEFAULT_LEGACY_AGENT_SKILLS_PRECEDENCE: u32 = 900;

/// Base precedence for explicit versioned skill directories: strictly above
/// `extra_skill_dirs` (`3_000..`) and strictly below discovery manifests
/// (`4_000`).
const DEFAULT_VERSIONED_SKILLS_BASE_PRECEDENCE: u32 = 3_500;

/// `[resources]`: visibility filters, skill discovery toggles, explicit/versioned
/// roots, discovery manifests, budgets, and reload/watcher controls. User
/// settings always apply; project settings apply only when the project is
/// trusted (enforced by [`super::Config::merged_with`]) and subject to strict
/// layer-trust invariants.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourcesSettings {
    #[serde(default)]
    pub filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_skill_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_agents_skills: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_legacy_agent_skills: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestor_discovery: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_boundary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versioned_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_metadata_max_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_body_page_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_bundle_max_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watcher_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_symlinks: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_manifest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versioned_skill_dirs: Vec<String>,
    #[serde(skip)]
    pub project_extra_skill_dirs: Vec<String>,
    #[serde(skip)]
    pub project_discovery_manifests: Vec<String>,
    #[serde(skip)]
    pub project_versioned_skill_dirs: Vec<String>,
}

impl ResourcesSettings {
    /// Merge a trusted project overlay onto user resource settings.
    ///
    /// Security invariants:
    /// - `skills_enabled`, `include_agents_skills`, `include_legacy_agent_skills`,
    ///   and `ancestor_discovery` are monotonic `false`: once disabled (or left
    ///   at a `false` default) by the user layer, a project overlay cannot
    ///   enable or re-enable them.
    /// - `repo_boundary`, `versioned_channel`, `reload_policy`, and
    ///   `watcher_enabled` are strictly user-layer only; project values are
    ///   ignored.
    /// - `skills_metadata_max_bytes`, `skill_body_page_bytes`, and
    ///   `skill_bundle_max_bytes` are narrowing-only (`min`); project `Some(0)`
    ///   is ignored so a project cannot widen a finite cap or disable limits.
    /// - Project `extra_skill_dirs`, `discovery_manifest`, and
    ///   `versioned_skill_dirs` are segregated into `project_*` vectors for
    ///   strict repository confinement and trust gating.
    pub(crate) fn merged_with(&self, overlay: &ResourcesSettings) -> ResourcesSettings {
        let mut filters = self.filters.clone();
        filters.extend(overlay.filters.iter().cloned());

        let mut project_extra_skill_dirs = self.project_extra_skill_dirs.clone();
        project_extra_skill_dirs.extend(overlay.extra_skill_dirs.iter().cloned());
        project_extra_skill_dirs.extend(overlay.project_extra_skill_dirs.iter().cloned());

        let mut project_discovery_manifests = self.project_discovery_manifests.clone();
        if let Some(manifest) = &overlay.discovery_manifest {
            project_discovery_manifests.push(manifest.clone());
        }
        project_discovery_manifests.extend(overlay.project_discovery_manifests.iter().cloned());

        let mut project_versioned_skill_dirs = self.project_versioned_skill_dirs.clone();
        project_versioned_skill_dirs.extend(overlay.versioned_skill_dirs.iter().cloned());
        project_versioned_skill_dirs.extend(overlay.project_versioned_skill_dirs.iter().cloned());

        ResourcesSettings {
            filters,
            skills_enabled: merge_monotonic_false_default_true(
                self.skills_enabled,
                overlay.skills_enabled,
            ),
            extra_skill_dirs: self.extra_skill_dirs.clone(),
            include_agents_skills: merge_monotonic_false_default_true(
                self.include_agents_skills,
                overlay.include_agents_skills,
            ),
            include_legacy_agent_skills: merge_monotonic_false_default_false(
                self.include_legacy_agent_skills,
                overlay.include_legacy_agent_skills,
            ),
            ancestor_discovery: merge_monotonic_false_default_true(
                self.ancestor_discovery,
                overlay.ancestor_discovery,
            ),
            // User-layer only: project cannot widen repo discovery boundary,
            // switch versioned channel, force before-turn disk scans, or start
            // a background filesystem watcher.
            repo_boundary: self.repo_boundary.clone(),
            versioned_channel: self.versioned_channel.clone(),
            skills_metadata_max_bytes: merge_skills_metadata_max_bytes(
                self.skills_metadata_max_bytes,
                overlay.skills_metadata_max_bytes,
            ),
            skill_body_page_bytes: merge_narrowing_positive_cap(
                self.skill_body_page_bytes,
                overlay.skill_body_page_bytes,
                DEFAULT_SKILL_BODY_MAX_BYTES,
            ),
            skill_bundle_max_bytes: merge_narrowing_positive_cap(
                self.skill_bundle_max_bytes,
                overlay.skill_bundle_max_bytes,
                DEFAULT_SKILL_BUNDLE_MAX_BYTES,
            ),
            reload_policy: self.reload_policy.clone(),
            watcher_enabled: self.watcher_enabled,
            allow_symlinks: self.allow_symlinks,
            discovery_manifest: self.discovery_manifest.clone(),
            versioned_skill_dirs: self.versioned_skill_dirs.clone(),
            project_extra_skill_dirs,
            project_discovery_manifests,
            project_versioned_skill_dirs,
        }
    }
}

fn merge_monotonic_false_default_true(user: Option<bool>, project: Option<bool>) -> Option<bool> {
    match (user, project) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (user, project) => project.or(user),
    }
}

fn merge_monotonic_false_default_false(user: Option<bool>, project: Option<bool>) -> Option<bool> {
    match (user, project) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) => Some(true),
        // Default is `false`: a project overlay cannot enable it when the user
        // omitted the setting.
        (None, _) => None,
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
        (None, Some(project_limit)) => Some(DEFAULT_SKILLS_METADATA_MAX_BYTES.min(project_limit)),
    }
}

fn merge_narrowing_positive_cap(
    user: Option<usize>,
    project: Option<usize>,
    default_cap: usize,
) -> Option<usize> {
    match (user, project) {
        (user, None | Some(0)) => user,
        (Some(user_limit), Some(project_limit)) => {
            let effective_user = if user_limit == 0 {
                default_cap
            } else {
                user_limit
            };
            Some(effective_user.min(project_limit))
        }
        (None, Some(project_limit)) => Some(default_cap.min(project_limit)),
    }
}

/// Parse and validate `[resources] reload_policy` (`"manual"` or
/// `"before_turn"`, case-insensitive).
pub(crate) fn parse_reload_policy(raw: Option<&str>) -> Result<ResourceReloadPolicy, LoomError> {
    let Some(raw) = raw else {
        return Ok(ResourceReloadPolicy::Manual);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "manual" => Ok(ResourceReloadPolicy::Manual),
        "before_turn" => Ok(ResourceReloadPolicy::BeforeTurn),
        _ => Err(LoomError::config(format!(
            "invalid `[resources] reload_policy`: `{}` (expected `manual` or `before_turn`)",
            raw.trim()
        ))),
    }
}

/// Validate `[resources] versioned_channel` when set so path traversal or
/// empty channel names fail fast at config load time.
pub(crate) fn validate_versioned_channel(raw: Option<&str>) -> Result<(), LoomError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    let channel = raw.trim();
    if channel.is_empty()
        || channel == "."
        || channel == ".."
        || channel.contains('/')
        || channel.contains('\\')
        || channel.contains('\0')
    {
        return Err(LoomError::config(format!(
            "invalid `[resources] versioned_channel`: `{raw}`"
        )));
    }
    Ok(())
}

/// Resolve a user-layer path with optional `~` expansion, absolute paths, or
/// paths relative to `base_dir`.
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

fn resolve_user_repo_boundary(
    raw: &str,
    effective_ws: &Path,
    ws_canonicalized: bool,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let resolved = resolve_user_extra_skill_dir(trimmed, effective_ws, home);
    if ws_canonicalized {
        std::fs::canonicalize(&resolved)
            .ok()
            .or_else(|| Some(normalize_lexical(&resolved)))
    } else {
        Some(normalize_lexical(&absolutize(&resolved)))
    }
}

/// Build [`ResourceLoadOptions`] from merged `[resources]` settings.
pub(crate) fn build_resource_load_options(
    settings: &ResourcesSettings,
    workspace: &Path,
    config_dir: &Path,
    allow_home_lookup: bool,
) -> ResourceLoadOptions {
    let home = if allow_home_lookup {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    } else {
        None
    };

    let skills_enabled = settings.skills_enabled.unwrap_or(true);
    let include_agents = settings.include_agents_skills.unwrap_or(true);
    let include_legacy_agent = settings.include_legacy_agent_skills.unwrap_or(false);
    let ancestor_discovery = settings.ancestor_discovery.unwrap_or(true);
    let metadata_budget = match settings.skills_metadata_max_bytes {
        None => Some(DEFAULT_SKILLS_METADATA_MAX_BYTES),
        Some(0) => None,
        Some(limit) => Some(limit),
    };
    let channel = settings
        .versioned_channel
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_VERSIONED_CHANNEL);

    let mut options = ResourceLoadOptions::new()
        .with_load_skills(skills_enabled)
        .with_agents_skills(include_agents)
        .with_metadata_budget_bytes(metadata_budget)
        .with_allow_symlinks(settings.allow_symlinks.unwrap_or(false));

    if !skills_enabled {
        return options;
    }

    if include_agents && let Some(home_dir) = &home {
        options = options.with_user_agents_skills_dir(home_dir.join(".agents").join("skills"));
    }

    let (effective_ws, ws_canonicalized) = match std::fs::canonicalize(workspace) {
        Ok(canon_ws) => (canon_ws, true),
        Err(_) => (normalize_lexical(&absolutize(workspace)), false),
    };
    let detected_repo_root =
        detect_git_repo_root(&effective_ws).unwrap_or_else(|| effective_ws.clone());

    if ancestor_discovery {
        let boundary_root = settings
            .repo_boundary
            .as_deref()
            .and_then(|raw| {
                resolve_user_repo_boundary(raw, &effective_ws, ws_canonicalized, home.as_deref())
            })
            .unwrap_or_else(|| detected_repo_root.clone());

        let state_skills_subdir = format!("{DEFAULT_STATE_DIR_NAME}/skills");
        let mut subdirs: Vec<&str> = Vec::with_capacity(3);
        if include_legacy_agent {
            subdirs.push(".agent/skills");
        }
        if include_agents {
            subdirs.push(".agents/skills");
        }
        subdirs.push(state_skills_subdir.as_str());

        let ancestor_roots = collect_ancestor_skill_roots(
            &effective_ws,
            &boundary_root,
            &subdirs,
            SkillOriginScope::Project,
            DEFAULT_ANCESTOR_BASE_PRECEDENCE,
            true,
        );
        options = options.with_skill_roots(ancestor_roots);
    }

    if include_legacy_agent {
        options = options.with_skill_root(SkillRootSpec::flat(
            workspace.join(".agent").join("skills"),
            SkillOriginScope::Project,
            DEFAULT_LEGACY_AGENT_SKILLS_PRECEDENCE,
            true,
        ));
    }

    for raw in &settings.extra_skill_dirs {
        let resolved = resolve_user_extra_skill_dir(raw, config_dir, home.as_deref());
        options =
            options.with_extra_skill_dir(SkillDirSpec::new(resolved, ResourceSource::User, false));
    }
    for raw in &settings.project_extra_skill_dirs {
        match resolve_project_extra_skill_dir(raw, workspace) {
            Ok(resolved) => {
                options = options.with_extra_skill_dir(SkillDirSpec::new(
                    resolved,
                    ResourceSource::Project,
                    true,
                ));
            }
            Err(reason) => {
                tracing::warn!(
                    entry = %raw,
                    reason,
                    "ignoring rejected project extra_skill_dirs entry"
                );
            }
        }
    }

    for (idx, raw) in settings.versioned_skill_dirs.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            continue;
        }
        let resolved = resolve_user_extra_skill_dir(trimmed, config_dir, home.as_deref());
        options = options.with_skill_root(SkillRootSpec::versioned(
            resolved,
            SkillOriginScope::User,
            DEFAULT_VERSIONED_SKILLS_BASE_PRECEDENCE.saturating_add(idx as u32),
            false,
            channel,
        ));
    }
    for (idx, raw) in settings.project_versioned_skill_dirs.iter().enumerate() {
        match resolve_project_extra_skill_dir(raw, workspace) {
            Ok(resolved) => {
                options = options.with_skill_root(SkillRootSpec::versioned(
                    resolved,
                    SkillOriginScope::Project,
                    DEFAULT_VERSIONED_SKILLS_BASE_PRECEDENCE.saturating_add(idx as u32),
                    true,
                    channel,
                ));
            }
            Err(reason) => {
                tracing::warn!(
                    entry = %raw,
                    reason,
                    "ignoring rejected project versioned_skill_dirs entry"
                );
            }
        }
    }

    if let Some(raw) = settings
        .discovery_manifest
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.contains('\0'))
    {
        let resolved = resolve_user_extra_skill_dir(raw, config_dir, home.as_deref());
        options = options.with_manifest(ManifestSpec::user(
            resolved,
            DEFAULT_MANIFEST_SKILLS_PRECEDENCE,
            home.clone(),
        ));
    }
    for (idx, raw) in settings.project_discovery_manifests.iter().enumerate() {
        match resolve_project_extra_skill_dir(raw, workspace) {
            Ok(resolved) => {
                options = options.with_manifest(ManifestSpec::project(
                    resolved,
                    DEFAULT_MANIFEST_SKILLS_PRECEDENCE.saturating_add(idx as u32),
                    detected_repo_root.clone(),
                ));
            }
            Err(reason) => {
                tracing::warn!(
                    entry = %raw,
                    reason,
                    "ignoring rejected project discovery_manifest entry"
                );
            }
        }
    }

    options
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
