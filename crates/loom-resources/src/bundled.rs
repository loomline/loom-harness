//! Bundled skills and prompt templates declared by extension package
//! manifests.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::builder::{DiskSkillNameRule, SkillBuilder};
use crate::diagnostics::{ResourceDiagnostic, sort_diagnostics};
use crate::filter::{ResourceFilterSet, ResourceKind, ResourceScope};
use crate::frontmatter::parse_markdown;
use crate::fs_util::read_bounded_regular_file_to_string;
use crate::model::{FileIntegrity, ResourceSource, Skill, SkillOrigin, SkillOriginScope};
use crate::resolve::{
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
};
use crate::resources::{
    DEFAULT_MAX_TEMPLATE_BYTES, DEFAULT_MAX_THEME_BYTES, DEFAULT_SKILLS_METADATA_MAX_BYTES,
    PromptTemplate, ResourceError, ResourceSet, Theme, is_ignored_skill_subdir,
    parse_theme_content, push_diagnostic_error, push_parse_error,
};

/// Loads a package's manifest-declared skills and prompt templates relative to
/// `package_dir`. Invalid, missing, symlinked, or escaping paths become
/// recorded resource errors instead of aborting the load.
pub fn load_package_resources(
    package_dir: &Path,
    skills: &[String],
    prompts: &[String],
    source: ResourceSource,
) -> ResourceSet {
    load_package_resources_with_themes(package_dir, skills, prompts, &[], source)
}

/// Like [`load_package_resources`], also loading manifest-declared `.json` and
/// `.toml` theme files.
pub fn load_package_resources_with_themes(
    package_dir: &Path,
    skills: &[String],
    prompts: &[String],
    themes: &[String],
    source: ResourceSource,
) -> ResourceSet {
    let origin_scope = match source {
        ResourceSource::User => SkillOriginScope::UserPackage,
        ResourceSource::Project => SkillOriginScope::ProjectPackage,
        ResourceSource::Extension => SkillOriginScope::Builtin,
    };
    load_package_resources_with_origin(package_dir, skills, prompts, themes, origin_scope, None)
}

#[derive(Clone, Copy)]
struct PackageSkillContext<'a> {
    package_dir: &'a Path,
    origin_scope: SkillOriginScope,
    provider_id: Option<&'a str>,
    file_hashes: Option<&'a BTreeMap<String, String>>,
}

/// Loads a package's manifest-declared skills, prompts, and themes with an
/// explicit [`SkillOriginScope`] and optional `provider_id` (package name) so
/// package skills retain real package/bundled provenance for scoped filters
/// and layered precedence.
pub fn load_package_resources_with_origin(
    package_dir: &Path,
    skills: &[String],
    prompts: &[String],
    themes: &[String],
    origin_scope: SkillOriginScope,
    provider_id: Option<&str>,
) -> ResourceSet {
    load_package_resources_with_integrity(
        package_dir,
        skills,
        prompts,
        themes,
        origin_scope,
        provider_id,
        None,
    )
}

/// Like [`load_package_resources_with_origin`], also binding optional
/// per-file SHA-256 [`FileIntegrity`] metadata (keyed by forward-slash
/// relative paths from `package_dir`) onto every loaded file-backed skill.
///
/// When `file_hashes` is `Some`, a missing entry for a discovered skill file
/// fails closed with a parse/integrity diagnostic rather than loading an
/// unverified skill.
pub fn load_package_resources_with_integrity(
    package_dir: &Path,
    skills: &[String],
    prompts: &[String],
    themes: &[String],
    origin_scope: SkillOriginScope,
    provider_id: Option<&str>,
    file_hashes: Option<&BTreeMap<String, String>>,
) -> ResourceSet {
    let source = origin_scope.resource_source();
    let filter_scope = origin_scope.filter_scope();
    let skill_ctx = PackageSkillContext {
        package_dir,
        origin_scope,
        provider_id,
        file_hashes,
    };
    let mut skill_candidates = Vec::new();
    let mut template_candidates = Vec::new();
    let mut theme_candidates = Vec::new();
    let mut errors = Vec::new();
    let mut diagnostics = Vec::new();

    for relative in skills {
        load_bundled_skill(
            skill_ctx,
            relative,
            &mut skill_candidates,
            &mut errors,
            &mut diagnostics,
        );
    }
    for relative in prompts {
        load_bundled_prompt(
            package_dir,
            relative,
            source,
            filter_scope,
            &mut template_candidates,
            &mut errors,
            &mut diagnostics,
        );
    }
    for relative in themes {
        load_bundled_theme(
            package_dir,
            relative,
            source,
            filter_scope,
            &mut theme_candidates,
            &mut errors,
            &mut diagnostics,
        );
    }

    let empty_filter = ResourceFilterSet::default();
    let resolved_skills =
        resolve_skill_candidates(skill_candidates, &empty_filter, &mut diagnostics);
    let resolved_templates =
        resolve_template_candidates(template_candidates, &empty_filter, &mut diagnostics);
    let resolved_themes =
        resolve_theme_candidates(theme_candidates, &empty_filter, &mut diagnostics);

    sort_diagnostics(&mut diagnostics);
    ResourceSet {
        skills: resolved_skills,
        templates: resolved_templates,
        themes: resolved_themes,
        custom: BTreeMap::new(),
        errors,
        diagnostics,
        metadata_budget_bytes: Some(DEFAULT_SKILLS_METADATA_MAX_BYTES),
    }
}

fn resolve_relative(
    package_dir: &Path,
    relative: &str,
    kind: ResourceKind,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Option<PathBuf> {
    let reported = package_dir.join(relative);
    if relative.is_empty() || relative.contains('\0') {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            package_dir,
            format!("invalid bundled resource path `{relative}`"),
        );
        return None;
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            &reported,
            format!("invalid bundled resource path `{relative}`: must be relative"),
        );
        return None;
    }
    let components: Vec<Component<'_>> = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    if components.is_empty() {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            &reported,
            format!("invalid bundled resource path `{relative}`: does not name a file"),
        );
        return None;
    }
    let mut current = package_dir.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                &reported,
                format!("invalid bundled resource path `{relative}`: escapes package directory"),
            );
            return None;
        };
        current.push(part);
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) => {
                let message = format!("failed to read bundled resource: {err}");
                if kind == ResourceKind::Skill && err.kind() == std::io::ErrorKind::NotFound {
                    errors.push(ResourceError::new(&current, message.clone()));
                    diagnostics.push(ResourceDiagnostic::missing_skill_file(&current, message));
                } else {
                    push_diagnostic_error(errors, diagnostics, Some(kind), None, &current, message);
                }
                return None;
            }
        };
        if meta.file_type().is_symlink() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                &current,
                "symbolic links are not allowed in bundled resources",
            );
            return None;
        }
        let last = index + 1 == components.len();
        if !last && !meta.is_dir() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                &current,
                "bundled resource path component is not a directory",
            );
            return None;
        }
    }
    let canonical_root = match fs::canonicalize(package_dir) {
        Ok(root) => root,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                package_dir,
                format!("failed to resolve package directory: {err}"),
            );
            return None;
        }
    };
    let canonical = match fs::canonicalize(&current) {
        Ok(path) => path,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                &current,
                format!("failed to resolve bundled resource: {err}"),
            );
            return None;
        }
    };
    if !canonical.starts_with(&canonical_root) {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            &current,
            format!("bundled resource `{relative}` escapes the package directory"),
        );
        return None;
    }
    Some(current)
}

fn require_regular_file(
    path: &Path,
    package_dir: &Path,
    kind: ResourceKind,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Option<PathBuf> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                path,
                format!("failed to read bundled resource: {err}"),
            );
            return None;
        }
    };
    if meta.file_type().is_symlink() {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            path,
            "symbolic links are not allowed in bundled resources",
        );
        return None;
    }
    if !meta.is_file() {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            path,
            "bundled resource is not a regular file",
        );
        return None;
    }
    let canonical_root = match fs::canonicalize(package_dir) {
        Ok(root) => root,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                package_dir,
                format!("failed to resolve package directory: {err}"),
            );
            return None;
        }
    };
    let canonical = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                path,
                format!("failed to resolve bundled resource: {err}"),
            );
            return None;
        }
    };
    if !canonical.starts_with(&canonical_root) {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(kind),
            None,
            path,
            "bundled resource escapes the package directory",
        );
        return None;
    }
    Some(canonical)
}

fn normalize_relative_path(relative: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| format!("path `{}` is not valid UTF-8", relative.display()))?;
                parts.push(part);
            }
            Component::CurDir => {}
            _ => {
                return Err(format!("path `{}` is not relative", relative.display()));
            }
        }
    }
    Ok(parts.join("/"))
}

fn build_file_integrity(
    package_dir: &Path,
    canonical_skill_path: &Path,
    bundle_root: Option<&Path>,
    file_hashes: Option<&BTreeMap<String, String>>,
) -> Result<Option<FileIntegrity>, String> {
    let Some(hashes) = file_hashes else {
        return Ok(None);
    };
    let canonical_package_dir = fs::canonicalize(package_dir)
        .map_err(|err| format!("failed to resolve package directory: {err}"))?;
    let skill_rel_path = canonical_skill_path
        .strip_prefix(&canonical_package_dir)
        .map_err(|_| {
            format!(
                "skill path `{}` escapes package directory",
                canonical_skill_path.display()
            )
        })?;
    let skill_rel = normalize_relative_path(skill_rel_path)?;
    let Some(file_sha256) = hashes.get(&skill_rel).cloned() else {
        return Err(format!(
            "verified package integrity manifest is missing entry for `{skill_rel}`"
        ));
    };
    let bundle_files = match bundle_root {
        Some(dir) => {
            let dir_rel_path = dir.strip_prefix(&canonical_package_dir).map_err(|_| {
                format!(
                    "skill directory `{}` escapes package directory",
                    dir.display()
                )
            })?;
            let dir_rel = normalize_relative_path(dir_rel_path)?;
            let mut subtree = BTreeMap::new();
            if dir_rel.is_empty() {
                for (path, hash) in hashes {
                    subtree.insert(path.clone(), hash.clone());
                }
            } else {
                let prefix = format!("{dir_rel}/");
                for (path, hash) in hashes {
                    if let Some(stripped) = path.strip_prefix(&prefix) {
                        subtree.insert(stripped.to_string(), hash.clone());
                    }
                }
            }
            Some(subtree)
        }
        None => None,
    };
    Ok(Some(FileIntegrity {
        file_sha256,
        bundle_files,
    }))
}

fn markdown_extension(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("md")
}

fn load_bundled_skill_file(
    ctx: PackageSkillContext<'_>,
    skill_path: PathBuf,
    is_directory_skill: bool,
    skills: &mut Vec<Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> bool {
    let Some(canonical_path) = require_regular_file(
        &skill_path,
        ctx.package_dir,
        ResourceKind::Skill,
        errors,
        diagnostics,
    ) else {
        return false;
    };

    let treat_as_dir_skill =
        is_directory_skill || canonical_path.file_name() == Some(OsStr::new("SKILL.md"));
    let (bundle_root, name_rule) = if treat_as_dir_skill {
        let Some(parent) = canonical_path.parent() else {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &canonical_path,
                "skill file has no parent directory",
            );
            return false;
        };
        let Some(dir_name) = parent.file_name().and_then(|name| name.to_str()) else {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &canonical_path,
                "skill directory name is not valid UTF-8",
            );
            return false;
        };
        (
            Some(parent.to_path_buf()),
            DiskSkillNameRule::DirectoryMatch(dir_name.to_string()),
        )
    } else {
        let Some(stem) = canonical_path.file_stem().and_then(|stem| stem.to_str()) else {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &canonical_path,
                "bundled skill file name is not valid UTF-8",
            );
            return false;
        };
        (None, DiskSkillNameRule::FileStemDefault(stem.to_string()))
    };

    let integrity = match build_file_integrity(
        ctx.package_dir,
        &canonical_path,
        bundle_root.as_deref(),
        ctx.file_hashes,
    ) {
        Ok(integrity) => integrity,
        Err(message) => {
            push_parse_error(
                errors,
                diagnostics,
                ResourceKind::Skill,
                None,
                &canonical_path,
                message,
            );
            return false;
        }
    };

    let mut origin = SkillOrigin::file(ctx.origin_scope, canonical_path.clone());
    if let Some(id) = ctx.provider_id {
        origin = origin.with_provider_id(id);
    }

    match SkillBuilder::from_file(canonical_path, bundle_root, name_rule, origin, integrity) {
        Ok(built) => {
            skills.push(built.skill);
            diagnostics.extend(built.warnings);
            true
        }
        Err(err) => {
            if err.is_parse_error {
                push_parse_error(
                    errors,
                    diagnostics,
                    ResourceKind::Skill,
                    err.name,
                    err.path,
                    err.message,
                );
            } else {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    err.name,
                    err.path,
                    err.message,
                );
            }
            false
        }
    }
}

fn load_bundled_skill_root(
    ctx: PackageSkillContext<'_>,
    root: &Path,
    skills: &mut Vec<Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    let read_dir = match fs::read_dir(root) {
        Ok(iter) => iter,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                root,
                format!("failed to read bundled skill root: {err}"),
            );
            return;
        }
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => entries.push((entry.file_name(), entry.path())),
            Err(err) => push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                root,
                format!("failed to read bundled skill root entry: {err}"),
            ),
        }
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut loaded_any = false;
    for (name, entry_path) in entries {
        if is_ignored_skill_subdir(&name) {
            continue;
        }
        let meta = match fs::symlink_metadata(&entry_path) {
            Ok(meta) => meta,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &entry_path,
                    format!("failed to read bundled resource: {err}"),
                );
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &entry_path,
                "symbolic links are not allowed in bundled resources",
            );
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        let skill_file = entry_path.join("SKILL.md");
        match fs::symlink_metadata(&skill_file) {
            Ok(_) => {
                if load_bundled_skill_file(ctx, skill_file, true, skills, errors, diagnostics) {
                    loaded_any = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                errors.push(ResourceError::new(&skill_file, "missing SKILL.md"));
                diagnostics.push(ResourceDiagnostic::missing_skill_file(
                    &skill_file,
                    "missing SKILL.md",
                ));
            }
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &skill_file,
                    format!("failed to read bundled resource: {err}"),
                );
            }
        }
    }
    if !loaded_any {
        let message = "bundled skill root contains no valid skills";
        errors.push(ResourceError::new(root, message));
        diagnostics.push(ResourceDiagnostic::missing_skill_file(root, message));
    }
}

fn load_bundled_skill(
    ctx: PackageSkillContext<'_>,
    relative: &str,
    skills: &mut Vec<Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    let Some(path) = resolve_relative(
        ctx.package_dir,
        relative,
        ResourceKind::Skill,
        errors,
        diagnostics,
    ) else {
        return;
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &path,
                format!("failed to read bundled resource: {err}"),
            );
            return;
        }
    };
    if meta.is_dir() {
        let single_skill = path.join("SKILL.md");
        match fs::symlink_metadata(&single_skill) {
            Ok(_) => {
                let _ =
                    load_bundled_skill_file(ctx, single_skill, true, skills, errors, diagnostics);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                load_bundled_skill_root(ctx, &path, skills, errors, diagnostics);
            }
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &single_skill,
                    format!("failed to read bundled resource: {err}"),
                );
            }
        }
    } else if markdown_extension(&path) {
        let _ = load_bundled_skill_file(ctx, path, false, skills, errors, diagnostics);
    } else {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(ResourceKind::Skill),
            None,
            &path,
            "bundled skill must be a directory or markdown file",
        );
    }
}

fn load_bundled_prompt(
    package_dir: &Path,
    relative: &str,
    source: ResourceSource,
    filter_scope: ResourceScope,
    templates: &mut Vec<PromptTemplate>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    let Some(path) = resolve_relative(
        package_dir,
        relative,
        ResourceKind::Prompt,
        errors,
        diagnostics,
    ) else {
        return;
    };
    if require_regular_file(
        &path,
        package_dir,
        ResourceKind::Prompt,
        errors,
        diagnostics,
    )
    .is_none()
    {
        return;
    }
    if !markdown_extension(&path) {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(ResourceKind::Prompt),
            None,
            &path,
            "bundled prompt must be a markdown file",
        );
        return;
    }
    let Some(name) = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
    else {
        push_diagnostic_error(
            errors,
            diagnostics,
            Some(ResourceKind::Prompt),
            None,
            &path,
            "bundled prompt file name is not valid UTF-8",
        );
        return;
    };
    let content =
        match read_bounded_regular_file_to_string(&path, DEFAULT_MAX_TEMPLATE_BYTES, "template") {
            Ok(content) => content,
            Err(message) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Prompt),
                    Some(name),
                    &path,
                    message,
                );
                return;
            }
        };
    let parsed = match parse_markdown(&content) {
        Ok(parsed) => parsed,
        Err(message) => {
            push_parse_error(
                errors,
                diagnostics,
                ResourceKind::Prompt,
                Some(name),
                &path,
                message,
            );
            return;
        }
    };
    let description = match parsed
        .frontmatter
        .as_ref()
        .map(|fields| fields.get_str("description"))
        .transpose()
    {
        Ok(value) => value.flatten(),
        Err(message) => {
            push_parse_error(
                errors,
                diagnostics,
                ResourceKind::Prompt,
                Some(name),
                &path,
                message,
            );
            return;
        }
    };
    templates.push(PromptTemplate {
        name,
        description,
        body: parsed.body,
        source,
        path,
        filter_scope: Some(filter_scope),
    });
}

fn load_bundled_theme(
    package_dir: &Path,
    relative: &str,
    source: ResourceSource,
    filter_scope: ResourceScope,
    themes: &mut Vec<Theme>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    let Some(path) = resolve_relative(
        package_dir,
        relative,
        ResourceKind::Theme,
        errors,
        diagnostics,
    ) else {
        return;
    };
    if require_regular_file(&path, package_dir, ResourceKind::Theme, errors, diagnostics).is_none()
    {
        return;
    }
    let is_toml = match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => false,
        Some("toml") => true,
        _ => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Theme),
                None,
                &path,
                "bundled theme must be a json or toml file",
            );
            return;
        }
    };
    let content = match read_bounded_regular_file_to_string(&path, DEFAULT_MAX_THEME_BYTES, "theme")
    {
        Ok(content) => content,
        Err(message) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Theme),
                None,
                &path,
                message,
            );
            return;
        }
    };
    match parse_theme_content(&path, source, &content, is_toml) {
        Ok(mut theme) => {
            theme.filter_scope = Some(filter_scope);
            themes.push(theme);
        }
        Err(message) => {
            push_parse_error(
                errors,
                diagnostics,
                ResourceKind::Theme,
                None,
                &path,
                message,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_file_check_fails_closed_when_package_directory_cannot_be_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt.md");
        fs::write(&path, "content").unwrap();
        let missing_root = dir.path().join("missing");
        let mut errors = Vec::new();
        let mut diagnostics = Vec::new();
        let result = require_regular_file(
            &path,
            &missing_root,
            ResourceKind::Prompt,
            &mut errors,
            &mut diagnostics,
        );
        assert!(result.is_none());
        assert!(
            errors.iter().any(|error| error
                .message
                .contains("failed to resolve package directory")),
            "{errors:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|diag| diag.message.contains("failed to resolve package directory")),
            "{diagnostics:?}"
        );
    }
}
