//! Subagent skill derivation: worktree-confined project skill rediscovery,
//! `dependencies.skills` allowlist narrowing, budgeted `!resume` preload
//! injection, child `SkillTool` cache isolation, and S0 `# Skills` /
//! `# Workspace` prompt synchronization.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use loom_core::{ErrorKind, LoomError, PromptSection, Tool};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    BoundedSkillLoadCache, DefaultSkillIndexRenderer, ResourceLoadOptions, ResourceSet,
    ResourceSnapshot, ResourceSnapshotHandle, ResourceSource, Skill, SkillDirSpec,
    SkillOriginScope, load_resources_with_options, read_verified_skill_body,
    resolve_skill_candidates,
};
use loom_runtime::SkillsRuntimeConfig;
use loom_subagent::{DefinitionSource, SubagentDefinition};

use crate::config::{Config, DEFAULT_STATE_DIR_NAME, detect_git_repo_root, resource_filters};

use super::SubagentContext;
use super::skills_deps::{DependencyResolutionContext, resolve_dependency_skills};

/// Per-skill byte budget for preloading `dependencies.skills` into a child's
/// initial user message (24,000 bytes).
pub const DEFAULT_SUBAGENT_SKILL_PRELOAD_ITEM_BYTES: usize = 24_000;

/// Total byte budget across all preloaded `dependencies.skills` for one child
/// launch (48,000 bytes).
pub const DEFAULT_SUBAGENT_SKILL_PRELOAD_TOTAL_BYTES: usize = 48_000;

/// Provenance pinned in `ChildMetadata` (or read from the live registry) so
/// `dependencies.skills` path resolution remains deterministic across initial
/// spawn, warm resume, and cold resume.
#[derive(Debug, Clone, Default)]
pub(crate) struct DefinitionProvenance {
    pub(crate) origin_path: Option<PathBuf>,
    pub(crate) source: Option<DefinitionSource>,
}

/// Result of deriving a child's effective skill catalog, preloaded
/// `dependencies.skills`, and inherited skill allowlist.
pub(crate) struct DerivedChildSkills {
    pub(crate) resources_snapshot: ResourceSnapshotHandle,
    pub(crate) preloaded_skills: Vec<Skill>,
    pub(crate) skill_allowlist: Option<BTreeSet<String>>,
}

/// Whether `definition` explicitly excludes the `"skill"` tool via
/// `disallowed_tools` or a `tools` allowlist that omits `"skill"`.
pub(crate) fn definition_excludes_skill(definition: &SubagentDefinition) -> bool {
    if definition.disallowed_tools.iter().any(|t| t == "skill") {
        return true;
    }
    definition
        .tools
        .as_ref()
        .is_some_and(|allowed| !allowed.iter().any(|t| t == "skill"))
}

/// Build a fresh child `SkillTool` bound to `snapshot` and a brand-new
/// [`BoundedSkillLoadCache`], re-wrapped with configured tool timeouts.
pub(crate) fn build_child_skill_tool(
    snapshot: ResourceSnapshotHandle,
    skills_config: &SkillsRuntimeConfig,
    config: &Config,
) -> Arc<dyn Tool> {
    let tool: Arc<dyn Tool> = Arc::new(loom_runtime::build_skill_tool_from_handle(
        snapshot,
        skills_config,
        Arc::new(BoundedSkillLoadCache::new()),
        None,
    ));
    super::derive_runtime::wrap_child_tool(tool, config)
}

/// Render the S0 `# Skills` body for a child session, respecting the child's
/// configured `skills_metadata_max_bytes` budget while reusing the snapshot's
/// pre-rendered index when budgets match.
pub(crate) fn render_child_skills_body(
    snapshot: &ResourceSnapshot,
    config: &Config,
) -> Option<String> {
    let configured_budget = config.resolved_skills_metadata_max_bytes();
    if snapshot.resources.metadata_budget_bytes == configured_budget {
        snapshot.rendered_model_index.body.clone()
    } else {
        snapshot
            .resources
            .skills_metadata_body_with_budget(configured_budget)
    }
}

/// Synchronize cloned `parent_prompt_sections` for a `self` subagent run so
/// worktree `# Workspace` and tool-gated / narrowed `# Skills` never leak
/// stale parent state.
pub(crate) fn update_self_prompt_sections(
    sections: &mut Vec<PromptSection>,
    child_workspace: &Path,
    worktree_path: Option<&Path>,
    skills_body: Option<&str>,
    inject_context_files: bool,
) {
    if worktree_path.is_some() {
        let workspace_path = fs::canonicalize(child_workspace)
            .or_else(|_| std::path::absolute(child_workspace))
            .unwrap_or_else(|_| child_workspace.to_path_buf());
        let display = workspace_path.display().to_string();
        if let Some(section) = sections.iter_mut().find(|s| s.id == "workspace") {
            section.body = display;
        }
    }
    match skills_body {
        Some(body) => {
            if let Some(section) = sections.iter_mut().find(|s| s.id == "skills") {
                section.body = body.to_string();
            } else {
                let insert_pos = sections
                    .iter()
                    .position(|s| s.id == "workspace")
                    .map(|idx| idx + 1)
                    .unwrap_or(sections.len());
                sections.insert(insert_pos, PromptSection::new("skills", "Skills", body));
            }
        }
        None => {
            sections.retain(|s| s.id != "skills");
        }
    }
    if !inject_context_files {
        sections.retain(|s| s.id != "context");
    }
}

/// Derive a child's effective [`ResourceSnapshotHandle`], resolved
/// `dependencies.skills`, and inherited skill allowlist from the immediate
/// parent.
pub(crate) fn derive_child_skills(
    parent: &SubagentContext,
    definition: &SubagentDefinition,
    worktree_path: Option<&Path>,
    provenance: &DefinitionProvenance,
) -> Result<DerivedChildSkills, LoomError> {
    if !definition.dependencies.skills.is_empty() && !parent.skills_config.enabled {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent `{}` declares dependencies.skills but skills are disabled",
                definition.name
            ),
        ));
    }

    let (base_snapshot, effective_workspace, effective_repo_root, parent_repo_root) =
        if let Some(wt) = worktree_path {
            let (snap, eff_ws, wt_repo, parent_repo) = rediscover_worktree_skills(parent, wt)?;
            (snap, eff_ws, wt_repo, parent_repo)
        } else {
            let canon_ws =
                fs::canonicalize(&parent.workspace).unwrap_or_else(|_| parent.workspace.clone());
            let repo = detect_git_repo_root(&canon_ws).unwrap_or_else(|| canon_ws.clone());
            (
                parent.resources_snapshot.clone(),
                canon_ws,
                repo.clone(),
                Some(repo),
            )
        };

    if definition.dependencies.skills.is_empty() {
        return Ok(DerivedChildSkills {
            resources_snapshot: base_snapshot,
            preloaded_skills: Vec::new(),
            skill_allowlist: parent.skill_allowlist.clone(),
        });
    }

    let base_snap = base_snapshot.current();
    let base_resources = &base_snap.resources;
    let dep_ctx = DependencyResolutionContext {
        parent,
        definition,
        base_resources,
        in_worktree: worktree_path.is_some(),
        effective_workspace: &effective_workspace,
        effective_repo_root: &effective_repo_root,
        parent_repo_root: parent_repo_root.as_deref(),
        provenance,
    };
    let resolved_skills = resolve_dependency_skills(&dep_ctx)?;

    let allowlist: BTreeSet<String> = resolved_skills.iter().map(|s| s.name.clone()).collect();
    let mut narrowed_skills = resolved_skills.clone();
    narrowed_skills.sort_by(|a, b| a.name.cmp(&b.name));
    let budget = parent.config.resolved_skills_metadata_max_bytes();
    let narrowed_resources = ResourceSet {
        skills: narrowed_skills,
        templates: base_resources.templates.clone(),
        themes: base_resources.themes.clone(),
        custom: base_resources.custom.clone(),
        errors: base_resources.errors.clone(),
        diagnostics: base_resources.diagnostics.clone(),
        metadata_budget_bytes: budget,
    };
    let narrowed_snapshot = Arc::new(ResourceSnapshot::from_resources(
        base_snap.generation,
        base_snap.command_generation,
        Arc::new(narrowed_resources),
        &DefaultSkillIndexRenderer,
        budget,
        parent.skills_config.enabled,
    ));

    Ok(DerivedChildSkills {
        resources_snapshot: ResourceSnapshotHandle::new(narrowed_snapshot),
        preloaded_skills: resolved_skills,
        skill_allowlist: Some(allowlist),
    })
}

/// Read verified bodies of all preloaded `dependencies.skills`, enforcing per-skill
/// and total byte caps, and render the `<preloaded_skills>` prompt block.
pub(crate) async fn build_preloaded_skills_prompt_block(
    skills: &[Skill],
    max_file_bytes: usize,
    item_budget_bytes: usize,
    total_budget_bytes: usize,
) -> Result<Option<String>, LoomError> {
    if skills.is_empty() {
        return Ok(None);
    }
    let mut total_bytes: usize = 0;
    let mut sections = Vec::with_capacity(skills.len());
    for skill in skills {
        let body = read_verified_skill_body(skill, max_file_bytes).await?;
        if body.len() > item_budget_bytes {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "preloaded skill `{}` body ({} bytes) exceeds per-skill preload budget of {} bytes",
                    skill.name,
                    body.len(),
                    item_budget_bytes
                ),
            ));
        }
        total_bytes = total_bytes.saturating_add(body.len());
        if total_bytes > total_budget_bytes {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "preloaded skills total body size ({} bytes) exceeds preload budget of {} bytes",
                    total_bytes, total_budget_bytes
                ),
            ));
        }
        let section = match skill.filesystem_directory() {
            Some(dir) => format!(
                "## Skill: {}\nSkill directory: {}\n\n{}",
                skill.name,
                dir.display(),
                body
            ),
            None => format!("## Skill: {}\n\n{}", skill.name, body),
        };
        sections.push(section);
    }
    Ok(Some(format!(
        "<preloaded_skills>\n{}\n</preloaded_skills>",
        sections.join("\n\n")
    )))
}

fn rediscover_worktree_skills(
    parent: &SubagentContext,
    worktree_path: &Path,
) -> Result<(ResourceSnapshotHandle, PathBuf, PathBuf, Option<PathBuf>), LoomError> {
    let canon_wt = fs::canonicalize(worktree_path).unwrap_or_else(|_| worktree_path.to_path_buf());
    let canon_parent_ws =
        fs::canonicalize(&parent.workspace).unwrap_or_else(|_| parent.workspace.clone());
    let parent_repo_root = detect_git_repo_root(&canon_parent_ws);
    let effective_wt_ws =
        effective_worktree_workspace(&canon_parent_ws, parent_repo_root.as_deref(), &canon_wt);
    // Re-detect git repo root starting strictly from the worktree and clamp so
    // ancestor walks can never escape `<parent>/.loom/worktrees/<child_id>` back
    // into the parent repository.
    let wt_repo_root = detect_git_repo_root(&effective_wt_ws)
        .filter(|root| root.starts_with(&canon_wt))
        .unwrap_or_else(|| canon_wt.clone());

    let parent_snap = parent.resources_snapshot.current();
    let parent_resources = &parent_snap.resources;

    let mut candidates: Vec<Skill> = parent_resources
        .skills
        .iter()
        .filter(|skill| skill.origin.scope != SkillOriginScope::Project)
        .cloned()
        .collect();
    let mut errors = Vec::new();
    let mut diagnostics = Vec::new();

    if parent.skills_config.enabled && parent.config.trust_project {
        let ancestors = confined_ancestor_chain(&wt_repo_root, &effective_wt_ws, &canon_wt);
        let last_idx = ancestors.len().saturating_sub(1);
        for (idx, ancestor) in ancestors.iter().enumerate() {
            // Omit `config_dir` and `user_agents_skills_dir` so only worktree
            // project-scoped roots are discovered here.
            let layout = WorkspaceLayout::new(ancestor, DEFAULT_STATE_DIR_NAME);
            let mut opts = ResourceLoadOptions::new()
                .with_agents_skills(parent.config.include_agents_skills())
                .with_load_prompts(false)
                .with_load_themes(false);
            if idx == last_idx {
                for raw in &parent.config.resources.project_extra_skill_dirs {
                    if let Ok(resolved) =
                        resolve_confined_project_dir(raw, &effective_wt_ws, &wt_repo_root)
                    {
                        opts = opts.with_extra_skill_dir(SkillDirSpec::new(
                            resolved,
                            ResourceSource::Project,
                            true,
                        ));
                    }
                }
            }
            let discovered = load_resources_with_options(&layout, true, &opts);
            for skill in discovered.skills {
                if skill.path().starts_with(&canon_wt) {
                    candidates.push(skill);
                }
            }
            errors.extend(discovered.errors);
            diagnostics.extend(discovered.diagnostics);
        }
    }

    // Preserve monotonic narrowing when the parent subagent was constrained by
    // `dependencies.skills`: worktree rediscovery in a nested child must never
    // re-expose skills outside the parent's allowlist.
    if let Some(allowlist) = &parent.skill_allowlist {
        candidates.retain(|skill| allowlist.contains(&skill.name));
    }

    let filters = resource_filters(&parent.config)?;
    let mut skills = resolve_skill_candidates(candidates, &filters, &mut diagnostics);
    if let Some(allowlist) = &parent.skill_allowlist {
        skills.retain(|skill| allowlist.contains(&skill.name));
    }
    let budget = parent.config.resolved_skills_metadata_max_bytes();
    let mut child_resources = ResourceSet {
        skills,
        templates: parent_resources.templates.clone(),
        themes: parent_resources.themes.clone(),
        custom: parent_resources.custom.clone(),
        errors,
        diagnostics,
        metadata_budget_bytes: budget,
    };
    crate::builtin_policy::apply_resource_policy(&mut child_resources, &parent.config);

    let snapshot = Arc::new(ResourceSnapshot::from_resources(
        parent_snap.generation,
        parent_snap.command_generation,
        Arc::new(child_resources),
        &DefaultSkillIndexRenderer,
        budget,
        parent.skills_config.enabled,
    ));
    Ok((
        ResourceSnapshotHandle::new(snapshot),
        effective_wt_ws,
        wt_repo_root,
        parent_repo_root,
    ))
}

fn effective_worktree_workspace(
    canon_parent_ws: &Path,
    parent_repo_root: Option<&Path>,
    canon_wt: &Path,
) -> PathBuf {
    let Some(parent_repo) = parent_repo_root else {
        return canon_wt.to_path_buf();
    };
    let Ok(rel) = canon_parent_ws.strip_prefix(parent_repo) else {
        return canon_wt.to_path_buf();
    };
    if rel.as_os_str().is_empty() {
        return canon_wt.to_path_buf();
    }
    if !rel
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return canon_wt.to_path_buf();
    }
    let candidate = canon_wt.join(rel);
    if verify_no_symlinks_under(canon_wt, &candidate).is_err() {
        return canon_wt.to_path_buf();
    }
    match fs::canonicalize(&candidate) {
        Ok(canon_candidate)
            if canon_candidate.is_dir() && canon_candidate.starts_with(canon_wt) =>
        {
            canon_candidate
        }
        _ => canon_wt.to_path_buf(),
    }
}

fn confined_ancestor_chain(repo_root: &Path, workspace: &Path, canon_wt: &Path) -> Vec<PathBuf> {
    if !workspace.starts_with(repo_root) || !repo_root.starts_with(canon_wt) {
        return vec![workspace.to_path_buf()];
    }
    let mut chain = Vec::new();
    let mut cursor = workspace;
    loop {
        if cursor.starts_with(canon_wt) {
            chain.push(cursor.to_path_buf());
        }
        if cursor == repo_root {
            break;
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    chain.reverse();
    if chain.is_empty() {
        chain.push(canon_wt.to_path_buf());
    }
    chain
}

fn resolve_confined_project_dir(
    raw: &str,
    workspace: &Path,
    repo_root: &Path,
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
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err("absolute paths are forbidden in project extra_skill_dirs");
    }
    let candidate = normalize_lexical(&workspace.join(rel));
    if !candidate.starts_with(repo_root) {
        return Err("path escapes worktree repository boundary");
    }
    if candidate.exists() {
        verify_no_symlinks_under(repo_root, &candidate)
            .map_err(|_| "symbolic links are not allowed")?;
        let canon = fs::canonicalize(&candidate).map_err(|_| "cannot canonicalize path")?;
        if !canon.starts_with(repo_root) {
            return Err("path escapes canonical worktree repository boundary");
        }
        return Ok(canon);
    }
    Ok(candidate)
}

pub(crate) fn verify_no_symlinks_under(root: &Path, target: &Path) -> Result<(), String> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| "path escapes allowed root".to_string())?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(part) => {
                current.push(part);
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
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("path escapes allowed root".to_string());
            }
        }
    }
    Ok(())
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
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
