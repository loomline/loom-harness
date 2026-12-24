//! Path confinement, manifest validation, and dependency resolution helpers
//! shared by [`crate::discovery`].

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::definition::{DefinitionSource, LoadedDefinition, ResolvedRule};
use crate::definition_parse::DefinitionDiagnostic;
use crate::discovery::AgentsManifest;

pub(crate) fn validate_personal_user(user: &str) -> Result<(), String> {
    if user.is_empty() {
        return Err("personal_user must not be empty".to_string());
    }
    if user == "." || user == ".." {
        return Err(format!("personal_user `{user}` is not a safe path segment"));
    }
    if user.contains('/') || user.contains('\\') || user.contains('\0') {
        return Err(format!(
            "personal_user `{user}` must be a single path segment without separators or NUL"
        ));
    }
    Ok(())
}

pub(crate) fn ancestor_chain(repo_root: Option<&Path>, workspace_root: &Path) -> Vec<PathBuf> {
    let Some(repo_root) = repo_root else {
        return vec![workspace_root.to_path_buf()];
    };
    let (Ok(canon_repo), Ok(canon_ws)) = (
        fs::canonicalize(repo_root),
        fs::canonicalize(workspace_root),
    ) else {
        return vec![workspace_root.to_path_buf()];
    };
    if !canon_ws.starts_with(&canon_repo) {
        return vec![workspace_root.to_path_buf()];
    }
    let mut chain = Vec::new();
    let mut cursor = canon_ws.as_path();
    loop {
        chain.push(cursor.to_path_buf());
        if cursor == canon_repo {
            break;
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    chain.reverse();
    chain
}

pub(crate) fn validate_manifest_no_wildcards(
    manifest: &AgentsManifest,
    manifest_path: &Path,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) -> bool {
    let mut ok = true;
    for (field, values) in [
        ("entries", manifest.entries.as_slice()),
        ("inherits", manifest.inherits.as_slice()),
        ("exclude", manifest.exclude.as_slice()),
    ] {
        for value in values {
            if contains_wildcard(value) {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    Some(manifest_path),
                    Some(field),
                    format!("wildcard pattern `{value}` is forbidden in manifest field `{field}`"),
                ));
                ok = false;
            }
        }
    }
    if let Some(include_only) = &manifest.include_only {
        for value in include_only {
            if contains_wildcard(value) {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    Some(manifest_path),
                    Some("include_only"),
                    format!(
                        "wildcard pattern `{value}` is forbidden in manifest field `include_only`"
                    ),
                ));
                ok = false;
            }
        }
    }
    if let Some(dir) = &manifest.personal_customization_dir
        && contains_wildcard(dir)
    {
        diagnostics.push(DefinitionDiagnostic::error(
            None,
            Some(manifest_path),
            Some("personal_customization_dir"),
            format!(
                "wildcard pattern `{dir}` is forbidden in manifest field `personal_customization_dir`"
            ),
        ));
        ok = false;
    }
    ok
}

fn contains_wildcard(text: &str) -> bool {
    text.contains('*') || text.contains('?')
}

pub(crate) fn expand_personal_customization_dir(
    template: &str,
    validated_user: Option<&str>,
    repo_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let expanded = if template.contains("{user}") {
        let Some(user) = validated_user else {
            return Err(
                "personal_customization_dir uses `{user}` but no valid personal_user is configured"
                    .to_string(),
            );
        };
        template.replace("{user}", user)
    } else {
        template.to_string()
    };
    let rel = Path::new(&expanded);
    if rel.is_absolute() {
        return Err(format!(
            "personal_customization_dir `{expanded}` must be relative to repository root"
        ));
    }
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::Prefix(_) | Component::RootDir
        )
    }) {
        return Err(format!(
            "personal_customization_dir `{expanded}` must not escape repository root"
        ));
    }
    let Some(root) = repo_root else {
        return Err("personal_customization_dir requires repo_root or workspace_root".to_string());
    };
    Ok(root.join(rel))
}

pub(crate) fn entry_name_hint(entry: &str) -> Option<String> {
    let path = Path::new(entry);
    let stem = path.file_stem()?.to_str()?;
    if stem.eq_ignore_ascii_case("agent") {
        path.parent()?.file_name()?.to_str().map(str::to_string)
    } else {
        Some(stem.to_string())
    }
}

pub(crate) fn resolve_manifest_ref(
    raw: &str,
    base_dir: &Path,
    confinement_root: Option<&Path>,
    repo_root: Option<&Path>,
    source: &DefinitionSource,
    manifest_filename: &str,
) -> Option<PathBuf> {
    let resolved =
        resolve_confined_path(raw, base_dir, confinement_root, repo_root, source).ok()?;
    if resolved.is_dir() {
        Some(resolved.join(manifest_filename))
    } else {
        Some(resolved)
    }
}

pub(crate) fn check_confined_file(
    path: &Path,
    confinement_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let canon = fs::canonicalize(path)
        .map_err(|err| format!("failed to resolve `{}`: {err}", path.display()))?;
    if !canon.is_file() {
        return Err(format!("`{}` must be a regular file", path.display()));
    }
    if let Some(root) = confinement_root
        && !canon.starts_with(root)
    {
        return Err(format!(
            "path `{}` escapes allowed root `{}`",
            path.display(),
            root.display()
        ));
    }
    Ok(canon)
}

fn allows_absolute_dep_paths(source: &DefinitionSource) -> bool {
    matches!(
        source,
        DefinitionSource::Global | DefinitionSource::PersonalCustomization
    )
}

fn is_path_like(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with("//")
        || value.contains('/')
        || value.contains('\\')
}

pub(crate) fn resolve_confined_path(
    raw: &str,
    base_dir: &Path,
    confinement_root: Option<&Path>,
    repo_root: Option<&Path>,
    source: &DefinitionSource,
) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("path contains NUL byte".to_string());
    }
    if let Some(repo_rel) = raw.strip_prefix("//") {
        if repo_rel.starts_with('/') || repo_rel.starts_with('\\') {
            return Err(format!(
                "repo-root path `{raw}` must not have a leading slash after `//`"
            ));
        }
        let Some(root) = repo_root else {
            return Err(format!(
                "repo-root path `{raw}` requires repo_root or workspace_root"
            ));
        };
        let joined = root.join(repo_rel);
        let canon =
            fs::canonicalize(&joined).map_err(|err| format!("failed to resolve `{raw}`: {err}"))?;
        if !canon.starts_with(root) {
            return Err(format!("repo-root path `{raw}` escapes root"));
        }
        return Ok(canon);
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        if !allows_absolute_dep_paths(source) {
            return Err(format!(
                "absolute path `{raw}` is not allowed for {source:?} definitions"
            ));
        }
        return fs::canonicalize(path).map_err(|err| format!("failed to resolve `{raw}`: {err}"));
    }
    let joined = base_dir.join(path);
    let canon =
        fs::canonicalize(&joined).map_err(|err| format!("failed to resolve `{raw}`: {err}"))?;
    if let Some(root) = confinement_root
        && !canon.starts_with(root)
    {
        return Err(format!("relative path `{raw}` escapes root"));
    }
    Ok(canon)
}

pub(crate) fn resolve_dependencies(
    loaded: &mut LoadedDefinition,
    confinement_root: Option<&Path>,
    repo_root: Option<&Path>,
    known_extension_ids: Option<&BTreeSet<String>>,
) -> Result<(), DefinitionDiagnostic> {
    let def_name = loaded.definition.name.clone();
    let origin = loaded.origin_path.clone();
    let base_dir = origin
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."));
    let deps = &loaded.definition.dependencies;

    for (field, items) in [("skills", &deps.skills), ("agents", &deps.agents)] {
        for item in items {
            if is_path_like(item) {
                resolve_confined_path(item, base_dir, confinement_root, repo_root, &loaded.source)
                    .map_err(|msg| {
                        DefinitionDiagnostic::error(
                            Some(&def_name),
                            origin.as_deref(),
                            Some(&format!("dependencies.{field}")),
                            format!("dependency `{item}` rejected: {msg}"),
                        )
                    })?;
            }
        }
    }

    let mut resolved_rules = Vec::with_capacity(deps.rules.len());
    for rule_ref in &deps.rules {
        let resolved = resolve_confined_path(
            rule_ref,
            base_dir,
            confinement_root,
            repo_root,
            &loaded.source,
        )
        .map_err(|msg| {
            DefinitionDiagnostic::error(
                Some(&def_name),
                origin.as_deref(),
                Some("dependencies.rules"),
                format!("rule dependency `{rule_ref}` rejected: {msg}"),
            )
        })?;
        if !resolved.is_file() {
            return Err(DefinitionDiagnostic::error(
                Some(&def_name),
                origin.as_deref(),
                Some("dependencies.rules"),
                format!("rule dependency `{rule_ref}` must be a regular file"),
            ));
        }
        let content = fs::read_to_string(&resolved).map_err(|err| {
            DefinitionDiagnostic::error(
                Some(&def_name),
                origin.as_deref(),
                Some("dependencies.rules"),
                format!("failed to read rule `{rule_ref}`: {err}"),
            )
        })?;
        resolved_rules.push(ResolvedRule {
            path: resolved,
            content,
        });
    }
    loaded.resolved_rules = resolved_rules;

    for (field, items) in [("plugins", &deps.plugins), ("hooks", &deps.hooks)] {
        for item in items {
            if is_path_like(item) {
                return Err(DefinitionDiagnostic::error(
                    Some(&def_name),
                    origin.as_deref(),
                    Some(&format!("dependencies.{field}")),
                    format!(
                        "raw filesystem path `{item}` is forbidden in `dependencies.{field}`; use an extension/package ID"
                    ),
                ));
            }
            if let Some(known) = known_extension_ids
                && !known.contains(item)
            {
                return Err(DefinitionDiagnostic::error(
                    Some(&def_name),
                    origin.as_deref(),
                    Some(&format!("dependencies.{field}")),
                    format!("unknown {field} ID `{item}` is not installed/verified"),
                ));
            }
        }
    }

    Ok(())
}
