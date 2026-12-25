//! Fail-closed resolution and confinement of `SubagentDefinition.dependencies.skills`.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use loom_core::{ErrorKind, LoomError};
use loom_resources::{
    DiskSkillNameRule, ResourceKind, ResourceSet, Skill, SkillBuilder, SkillOrigin,
    SkillOriginScope,
};
use loom_subagent::{DefinitionSource, SubagentDefinition};

use crate::builtin_policy::BuiltinKind;
use crate::config::{detect_git_repo_root, resource_filters};

use super::SubagentContext;
use super::skills::{DefinitionProvenance, normalize_lexical, verify_no_symlinks_under};

pub(crate) struct DependencyResolutionContext<'a> {
    pub(crate) parent: &'a SubagentContext,
    pub(crate) definition: &'a SubagentDefinition,
    pub(crate) base_resources: &'a ResourceSet,
    pub(crate) in_worktree: bool,
    pub(crate) effective_workspace: &'a Path,
    pub(crate) effective_repo_root: &'a Path,
    pub(crate) parent_repo_root: Option<&'a Path>,
    pub(crate) provenance: &'a DefinitionProvenance,
}

pub(crate) fn resolve_dependency_skills(
    ctx: &DependencyResolutionContext<'_>,
) -> Result<Vec<Skill>, LoomError> {
    let filters = resource_filters(&ctx.parent.config)?;
    let disabled = ctx.parent.config.disabled_builtins();
    let mut resolved = Vec::with_capacity(ctx.definition.dependencies.skills.len());
    // Track every resolved skill by name mapped to its backing canonical path
    // (`None` = inline, `Some(path)` = file) so inline/file and file/file name
    // collisions both fail closed.
    let mut seen_by_name: HashMap<String, Option<PathBuf>> = HashMap::new();

    for raw_item in &ctx.definition.dependencies.skills {
        if raw_item.contains('\0') {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` dependencies.skills entry contains NUL byte",
                    ctx.definition.name
                ),
            ));
        }
        let item = raw_item.trim();
        if item.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` dependencies.skills contains an empty entry",
                    ctx.definition.name
                ),
            ));
        }
        let skill = if is_path_like(item) {
            resolve_dependency_skill_path(ctx, item)?
        } else {
            ctx.base_resources.skill(item).cloned().ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "subagent `{}` depends on unknown skill `{item}`",
                        ctx.definition.name
                    ),
                )
            })?
        };

        if skill.disable_model_invocation {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "subagent `{}` cannot preload skill `{}` because disable-model-invocation is set",
                    ctx.definition.name, skill.name
                ),
            ));
        }
        if !filters.allows(
            ResourceKind::Skill,
            &skill.name,
            skill.origin.filter_scope(),
        ) {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "subagent `{}` cannot preload skill `{}` because it is excluded by [resources] filters",
                    ctx.definition.name, skill.name
                ),
            ));
        }
        if disabled.contains(BuiltinKind::Skill, &skill.name) {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "subagent `{}` cannot preload skill `{}` because it is disabled by [builtins] disabled",
                    ctx.definition.name, skill.name
                ),
            ));
        }
        if let Some(allowlist) = &ctx.parent.skill_allowlist
            && !allowlist.contains(&skill.name)
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "subagent `{}` cannot preload skill `{}` because it is outside the parent subagent's skill allowlist",
                    ctx.definition.name, skill.name
                ),
            ));
        }

        let backing_path =
            (!skill.path().as_os_str().is_empty()).then(|| skill.path().to_path_buf());
        if let Some(existing) = seen_by_name.get(&skill.name) {
            if existing == &backing_path {
                continue;
            }
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` dependencies.skills resolves conflicting sources for skill `{}`",
                    ctx.definition.name, skill.name
                ),
            ));
        }
        seen_by_name.insert(skill.name.clone(), backing_path);

        resolved.push(skill);
    }

    Ok(resolved)
}

fn is_path_like(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with("//")
        || value.starts_with('~')
        || value.contains('/')
        || value.contains('\\')
}

fn dep_err(kind: ErrorKind, def: &str, item: &str, detail: impl std::fmt::Display) -> LoomError {
    LoomError::new(
        kind,
        format!("subagent `{def}` dependency skill `{item}` {detail}"),
    )
}

fn resolve_dependency_skill_path(
    ctx: &DependencyResolutionContext<'_>,
    item: &str,
) -> Result<Skill, LoomError> {
    let def = &ctx.definition.name;
    if item.starts_with('~') {
        return Err(dep_err(
            ErrorKind::Permission,
            def,
            item,
            "cannot use tilde expansion",
        ));
    }

    let canon_repo = fs::canonicalize(ctx.effective_repo_root)
        .unwrap_or_else(|_| ctx.effective_repo_root.to_path_buf());

    if let Some(repo_rel) = item.strip_prefix("//") {
        if !ctx.parent.config.trust_project {
            return Err(dep_err(
                ErrorKind::Permission,
                def,
                item,
                "cannot resolve repo-relative path because project is untrusted",
            ));
        }
        if repo_rel.is_empty() || repo_rel.starts_with('/') || repo_rel.starts_with('\\') {
            return Err(dep_err(
                ErrorKind::InvalidRequest,
                def,
                item,
                "must not start with an extra slash",
            ));
        }
        let lexical = normalize_lexical(&canon_repo.join(repo_rel));
        if !lexical.starts_with(&canon_repo) {
            return Err(dep_err(
                ErrorKind::Permission,
                def,
                item,
                "escapes repository root",
            ));
        }
        return load_confined_disk_skill(
            def,
            item,
            &lexical,
            Some(&canon_repo),
            SkillOriginScope::Project,
            ctx.base_resources,
        );
    }

    let path = Path::new(item);
    if path.is_absolute() {
        let allowed = matches!(
            ctx.provenance.source,
            Some(DefinitionSource::Global | DefinitionSource::PersonalCustomization)
        );
        if !allowed {
            return Err(dep_err(
                ErrorKind::Permission,
                def,
                item,
                "cannot use an absolute path",
            ));
        }
        if matches!(
            ctx.provenance.source,
            Some(DefinitionSource::PersonalCustomization)
        ) && !ctx.parent.config.trust_project
        {
            return Err(dep_err(
                ErrorKind::Permission,
                def,
                item,
                "cannot resolve project customization path because project is untrusted",
            ));
        }
        let scope = if matches!(ctx.provenance.source, Some(DefinitionSource::Global)) {
            SkillOriginScope::User
        } else {
            SkillOriginScope::Project
        };
        return load_confined_disk_skill(def, item, path, None, scope, ctx.base_resources);
    }

    let (base_dir, confinement_root, origin_scope, requires_trust) =
        resolve_relative_boundary(ctx, &canon_repo)?;

    let lexical = normalize_lexical(&base_dir.join(path));
    if !lexical.starts_with(&confinement_root) {
        return Err(dep_err(
            ErrorKind::Permission,
            def,
            item,
            "escapes allowed root",
        ));
    }
    if requires_trust && !ctx.parent.config.trust_project {
        return Err(dep_err(
            ErrorKind::Permission,
            def,
            item,
            "cannot resolve project-relative path because project is untrusted",
        ));
    }

    load_confined_disk_skill(
        def,
        item,
        &lexical,
        Some(&confinement_root),
        origin_scope,
        ctx.base_resources,
    )
}

fn resolve_relative_boundary(
    ctx: &DependencyResolutionContext<'_>,
    canon_repo: &Path,
) -> Result<(PathBuf, PathBuf, SkillOriginScope, bool), LoomError> {
    let config_dir = ctx
        .parent
        .services
        .as_ref()
        .map(|s| s.config_dir().to_path_buf());
    match (&ctx.provenance.source, &ctx.provenance.origin_path) {
        (Some(DefinitionSource::Global), Some(origin)) => {
            let origin_parent = origin.parent().unwrap_or(Path::new("."));
            let canon_parent = canonicalize_existing_prefix(origin_parent);
            let confinement = config_dir
                .as_deref()
                .map(|dir| dir.join("agents"))
                .and_then(|agents_dir| fs::canonicalize(agents_dir).ok())
                .filter(|canon_agents| canon_parent.starts_with(canon_agents))
                .unwrap_or_else(|| canon_parent.clone());
            Ok((canon_parent, confinement, SkillOriginScope::User, false))
        }
        (Some(DefinitionSource::Plugin { .. }), Some(origin)) => {
            let origin_parent = origin.parent().unwrap_or(Path::new("."));
            let canon_parent = canonicalize_existing_prefix(origin_parent);
            Ok((
                canon_parent.clone(),
                canon_parent,
                SkillOriginScope::UserPackage,
                false,
            ))
        }
        (
            Some(DefinitionSource::Workspace | DefinitionSource::PersonalCustomization),
            Some(origin),
        ) => {
            let origin_parent = origin.parent().unwrap_or(ctx.effective_workspace);
            let resolved_parent = canonicalize_existing_prefix(origin_parent);
            let base_parent = if ctx.in_worktree {
                reroot_worktree_origin_dir(&resolved_parent, ctx.parent_repo_root, canon_repo)
                    .unwrap_or(resolved_parent)
            } else {
                resolved_parent
            };
            Ok((
                base_parent,
                canon_repo.to_path_buf(),
                SkillOriginScope::Project,
                true,
            ))
        }
        _ => {
            let canon_ws = fs::canonicalize(ctx.effective_workspace)
                .unwrap_or_else(|_| ctx.effective_workspace.to_path_buf());
            Ok((
                canon_ws,
                canon_repo.to_path_buf(),
                SkillOriginScope::Project,
                true,
            ))
        }
    }
}

/// Re-root a workspace-sourced definition's parent directory into the active
/// worktree without requiring the original definition file to still exist on
/// disk (cold resume) and handling nested worktrees where the definition came
/// from an outer repository root.
fn reroot_worktree_origin_dir(
    resolved_origin_parent: &Path,
    parent_repo_root: Option<&Path>,
    canon_wt_repo: &Path,
) -> Option<PathBuf> {
    if resolved_origin_parent.starts_with(canon_wt_repo) {
        return Some(resolved_origin_parent.to_path_buf());
    }
    let rel_from_parent = parent_repo_root.and_then(|parent_repo| {
        let canon_parent =
            fs::canonicalize(parent_repo).unwrap_or_else(|_| parent_repo.to_path_buf());
        resolved_origin_parent
            .strip_prefix(&canon_parent)
            .ok()
            .or_else(|| resolved_origin_parent.strip_prefix(parent_repo).ok())
            .map(Path::to_path_buf)
    });
    let rel = rel_from_parent.or_else(|| {
        let detected = detect_git_repo_root(resolved_origin_parent)?;
        resolved_origin_parent
            .strip_prefix(&detected)
            .ok()
            .map(Path::to_path_buf)
    })?;
    if !rel
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(if rel.as_os_str().is_empty() {
        canon_wt_repo.to_path_buf()
    } else {
        canon_wt_repo.join(rel)
    })
}

/// Canonicalize `path` if it exists; otherwise canonicalize the deepest
/// existing ancestor and re-append the remaining normalized segments so deleted
/// agent directories/files still re-root cleanly on cold resume.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let normalized = normalize_lexical(path);
    if let Ok(canon) = fs::canonicalize(&normalized) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut rebuilt = canon_parent;
            for part in suffix.into_iter().rev() {
                rebuilt.push(part);
            }
            return rebuilt;
        }
        cursor = parent;
    }
    normalized
}

fn load_confined_disk_skill(
    def_name: &str,
    raw_item: &str,
    target: &Path,
    confinement_root: Option<&Path>,
    origin_scope: SkillOriginScope,
    base_resources: &ResourceSet,
) -> Result<Skill, LoomError> {
    if let Some(root) = confinement_root {
        verify_no_symlinks_under(root, target).map_err(|msg| {
            dep_err(
                ErrorKind::Permission,
                def_name,
                raw_item,
                format!("rejected: {msg}"),
            )
        })?;
    } else {
        verify_no_symlinks_absolute(target).map_err(|msg| {
            dep_err(
                ErrorKind::Permission,
                def_name,
                raw_item,
                format!("rejected: {msg}"),
            )
        })?;
    }

    let meta = fs::symlink_metadata(target).map_err(|err| {
        dep_err(
            ErrorKind::InvalidRequest,
            def_name,
            raw_item,
            format!("could not be read: {err}"),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(dep_err(
            ErrorKind::Permission,
            def_name,
            raw_item,
            "must not be a symbolic link",
        ));
    }

    let utf8_name = |os: Option<&std::ffi::OsStr>, what: &str| {
        os.and_then(|s| s.to_str())
            .map(str::to_string)
            .ok_or_else(|| {
                dep_err(
                    ErrorKind::InvalidRequest,
                    def_name,
                    raw_item,
                    format!("{what} is not valid UTF-8"),
                )
            })
    };

    let (skill_md, bundle_root, name_rule) = if meta.is_dir() {
        let skill_md = target.join("SKILL.md");
        let dir_name = utf8_name(target.file_name(), "directory name")?;
        (
            skill_md,
            Some(target.to_path_buf()),
            DiskSkillNameRule::DirectoryMatch(dir_name),
        )
    } else if meta.is_file() {
        if target.file_name().and_then(|s| s.to_str()) == Some("SKILL.md") {
            let parent_dir = target.parent().ok_or_else(|| {
                dep_err(
                    ErrorKind::InvalidRequest,
                    def_name,
                    raw_item,
                    "has no parent directory",
                )
            })?;
            let dir_name = utf8_name(parent_dir.file_name(), "parent directory name")?;
            (
                target.to_path_buf(),
                Some(parent_dir.to_path_buf()),
                DiskSkillNameRule::DirectoryMatch(dir_name),
            )
        } else {
            let stem = utf8_name(target.file_stem(), "file name")?;
            (
                target.to_path_buf(),
                None,
                DiskSkillNameRule::FileStemDefault(stem),
            )
        }
    } else {
        return Err(dep_err(
            ErrorKind::InvalidRequest,
            def_name,
            raw_item,
            "must be a regular file or skill directory",
        ));
    };

    // Unconditionally verify `skill_md` and `bundle_root` are non-symlink
    // regular file / directory BEFORE canonicalizing or matching `base_resources`.
    if let Some(root) = confinement_root {
        verify_no_symlinks_under(root, &skill_md).map_err(|msg| {
            dep_err(
                ErrorKind::Permission,
                def_name,
                raw_item,
                format!("rejected: {msg}"),
            )
        })?;
    } else {
        verify_no_symlinks_absolute(&skill_md).map_err(|msg| {
            dep_err(
                ErrorKind::Permission,
                def_name,
                raw_item,
                format!("rejected: {msg}"),
            )
        })?;
    }
    let md_meta = fs::symlink_metadata(&skill_md).map_err(|err| {
        dep_err(
            ErrorKind::InvalidRequest,
            def_name,
            raw_item,
            format!("does not exist: {err}"),
        )
    })?;
    if md_meta.file_type().is_symlink() {
        return Err(dep_err(
            ErrorKind::Permission,
            def_name,
            raw_item,
            "must not be a symbolic link",
        ));
    }
    if !md_meta.is_file() {
        return Err(dep_err(
            ErrorKind::InvalidRequest,
            def_name,
            raw_item,
            "must be a regular file",
        ));
    }
    if let Some(bundle) = &bundle_root {
        let bundle_meta = fs::symlink_metadata(bundle).map_err(|err| {
            dep_err(
                ErrorKind::InvalidRequest,
                def_name,
                raw_item,
                format!("bundle directory could not be read: {err}"),
            )
        })?;
        if bundle_meta.file_type().is_symlink() {
            return Err(dep_err(
                ErrorKind::Permission,
                def_name,
                raw_item,
                "bundle directory must not be a symbolic link",
            ));
        }
        if !bundle_meta.is_dir() {
            return Err(dep_err(
                ErrorKind::InvalidRequest,
                def_name,
                raw_item,
                "bundle directory is not a directory",
            ));
        }
    }

    let canon_md = fs::canonicalize(&skill_md).map_err(|err| {
        dep_err(
            ErrorKind::InvalidRequest,
            def_name,
            raw_item,
            format!("does not exist: {err}"),
        )
    })?;
    if let Some(root) = confinement_root {
        if !canon_md.starts_with(root) {
            return Err(dep_err(
                ErrorKind::Permission,
                def_name,
                raw_item,
                "escapes allowed root",
            ));
        }
        if let Some(bundle) = &bundle_root {
            let canon_bundle = fs::canonicalize(bundle).map_err(|err| {
                dep_err(
                    ErrorKind::InvalidRequest,
                    def_name,
                    raw_item,
                    format!("bundle directory could not be resolved: {err}"),
                )
            })?;
            if !canon_bundle.starts_with(root) {
                return Err(dep_err(
                    ErrorKind::Permission,
                    def_name,
                    raw_item,
                    "bundle directory escapes allowed root",
                ));
            }
        }
    }

    if let Some(existing) = base_resources
        .skills
        .iter()
        .find(|skill| skill.path() == canon_md)
    {
        return Ok(existing.clone());
    }

    let origin = SkillOrigin::file(origin_scope, canon_md.clone());
    let built =
        SkillBuilder::from_file(canon_md, bundle_root, name_rule, origin, None).map_err(|err| {
            dep_err(
                ErrorKind::InvalidRequest,
                def_name,
                raw_item,
                format!("is invalid: {}", err.message),
            )
        })?;
    Ok(built.skill)
}

/// Walk every component of an absolute path rejecting symbolic links, while
/// tolerating macOS's standard OS root symlinks (`/var`, `/tmp`, `/etc`).
fn verify_no_symlinks_absolute(target: &Path) -> Result<(), String> {
    let normalized = normalize_lexical(target);
    let mut current = PathBuf::new();
    for component in normalized.components() {
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => continue,
            Component::ParentDir => {
                return Err("path contains unnormalized parent segment".to_string());
            }
            Component::Normal(part) => {
                current.push(part);
                if is_macos_root_system_symlink(&current) {
                    continue;
                }
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(format!(
                            "symbolic link at `{}` is not allowed",
                            current.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(err) => {
                        return Err(format!("failed to inspect `{}`: {err}", current.display()));
                    }
                }
            }
        }
    }
    Ok(())
}

fn is_macos_root_system_symlink(path: &Path) -> bool {
    cfg!(target_os = "macos") && matches!(path.to_str(), Some("/var" | "/tmp" | "/etc"))
}
