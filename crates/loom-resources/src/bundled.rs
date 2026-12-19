//! Bundled skills and prompt templates declared by extension package
//! manifests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::frontmatter::parse_markdown;
use crate::resources::{
    PromptTemplate, ResourceError, ResourceSet, ResourceSource, Skill, Theme, parse_theme_content,
    required_field, validate_skill_name,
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
    let mut skill_map = BTreeMap::new();
    let mut template_map = BTreeMap::new();
    let mut theme_map = BTreeMap::new();
    let mut errors = Vec::new();

    for relative in skills {
        load_bundled_skill(package_dir, relative, source, &mut skill_map, &mut errors);
    }
    for relative in prompts {
        load_bundled_prompt(
            package_dir,
            relative,
            source,
            &mut template_map,
            &mut errors,
        );
    }
    for relative in themes {
        load_bundled_theme(package_dir, relative, source, &mut theme_map, &mut errors);
    }

    ResourceSet {
        skills: skill_map.into_values().collect(),
        templates: template_map.into_values().collect(),
        themes: theme_map.into_values().collect(),
        errors,
    }
}

fn resolve_relative(
    package_dir: &Path,
    relative: &str,
    errors: &mut Vec<ResourceError>,
) -> Option<PathBuf> {
    let reported = package_dir.join(relative);
    if relative.is_empty() || relative.contains('\0') {
        errors.push(ResourceError::new(
            package_dir,
            format!("invalid bundled resource path `{relative}`"),
        ));
        return None;
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        errors.push(ResourceError::new(
            &reported,
            format!("invalid bundled resource path `{relative}`: must be relative"),
        ));
        return None;
    }
    let components: Vec<Component<'_>> = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    if components.is_empty() {
        errors.push(ResourceError::new(
            &reported,
            format!("invalid bundled resource path `{relative}`: does not name a file"),
        ));
        return None;
    }
    let mut current = package_dir.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            errors.push(ResourceError::new(
                &reported,
                format!("invalid bundled resource path `{relative}`: escapes package directory"),
            ));
            return None;
        };
        current.push(part);
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) => {
                errors.push(ResourceError::new(
                    &current,
                    format!("failed to read bundled resource: {err}"),
                ));
                return None;
            }
        };
        if meta.file_type().is_symlink() {
            errors.push(ResourceError::new(
                &current,
                "symbolic links are not allowed in bundled resources",
            ));
            return None;
        }
        let last = index + 1 == components.len();
        if !last && !meta.is_dir() {
            errors.push(ResourceError::new(
                &current,
                "bundled resource path component is not a directory",
            ));
            return None;
        }
    }
    let canonical_root = match fs::canonicalize(package_dir) {
        Ok(root) => root,
        Err(err) => {
            errors.push(ResourceError::new(
                package_dir,
                format!("failed to resolve package directory: {err}"),
            ));
            return None;
        }
    };
    let canonical = match fs::canonicalize(&current) {
        Ok(path) => path,
        Err(err) => {
            errors.push(ResourceError::new(
                &current,
                format!("failed to resolve bundled resource: {err}"),
            ));
            return None;
        }
    };
    if !canonical.starts_with(&canonical_root) {
        errors.push(ResourceError::new(
            &current,
            format!("bundled resource `{relative}` escapes the package directory"),
        ));
        return None;
    }
    Some(current)
}

fn require_regular_file(
    path: &Path,
    package_dir: &Path,
    errors: &mut Vec<ResourceError>,
) -> Option<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            errors.push(ResourceError::new(
                path,
                format!("failed to read bundled resource: {err}"),
            ));
            return None;
        }
    };
    if meta.file_type().is_symlink() {
        errors.push(ResourceError::new(
            path,
            "symbolic links are not allowed in bundled resources",
        ));
        return None;
    }
    if !meta.is_file() {
        errors.push(ResourceError::new(
            path,
            "bundled resource is not a regular file",
        ));
        return None;
    }
    let canonical_root = match fs::canonicalize(package_dir) {
        Ok(root) => root,
        Err(err) => {
            errors.push(ResourceError::new(
                package_dir,
                format!("failed to resolve package directory: {err}"),
            ));
            return None;
        }
    };
    let canonical = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(err) => {
            errors.push(ResourceError::new(
                path,
                format!("failed to resolve bundled resource: {err}"),
            ));
            return None;
        }
    };
    if !canonical.starts_with(&canonical_root) {
        errors.push(ResourceError::new(
            path,
            "bundled resource escapes the package directory",
        ));
        return None;
    }
    Some(())
}

fn markdown_extension(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("md")
}

fn load_bundled_skill(
    package_dir: &Path,
    relative: &str,
    source: ResourceSource,
    skills: &mut BTreeMap<String, Skill>,
    errors: &mut Vec<ResourceError>,
) {
    let Some(path) = resolve_relative(package_dir, relative, errors) else {
        return;
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) => {
            errors.push(ResourceError::new(
                &path,
                format!("failed to read bundled resource: {err}"),
            ));
            return;
        }
    };
    let skill_path = if meta.is_dir() {
        path.join("SKILL.md")
    } else if markdown_extension(&path) {
        path
    } else {
        errors.push(ResourceError::new(
            &path,
            "bundled skill must be a directory or markdown file",
        ));
        return;
    };
    if require_regular_file(&skill_path, package_dir, errors).is_none() {
        return;
    }
    let content = match fs::read_to_string(&skill_path) {
        Ok(content) => content,
        Err(err) => {
            errors.push(ResourceError::new(
                &skill_path,
                format!("failed to read file: {err}"),
            ));
            return;
        }
    };
    let parsed = match parse_markdown(&content) {
        Ok(parsed) => parsed,
        Err(message) => {
            errors.push(ResourceError::new(&skill_path, message));
            return;
        }
    };
    let Some(fields) = parsed.frontmatter else {
        errors.push(ResourceError::new(&skill_path, "missing frontmatter"));
        return;
    };
    let name = match required_field(&fields, "name") {
        Ok(value) => value,
        Err(message) => {
            errors.push(ResourceError::new(&skill_path, message));
            return;
        }
    };
    if let Err(message) = validate_skill_name(&name) {
        errors.push(ResourceError::new(&skill_path, message));
        return;
    }
    let description = match required_field(&fields, "description") {
        Ok(value) => value,
        Err(message) => {
            errors.push(ResourceError::new(&skill_path, message));
            return;
        }
    };
    skills.insert(
        name.clone(),
        Skill {
            name,
            description,
            body: parsed.body,
            source,
            path: skill_path,
        },
    );
}

fn load_bundled_prompt(
    package_dir: &Path,
    relative: &str,
    source: ResourceSource,
    templates: &mut BTreeMap<String, PromptTemplate>,
    errors: &mut Vec<ResourceError>,
) {
    let Some(path) = resolve_relative(package_dir, relative, errors) else {
        return;
    };
    if require_regular_file(&path, package_dir, errors).is_none() {
        return;
    }
    if !markdown_extension(&path) {
        errors.push(ResourceError::new(
            &path,
            "bundled prompt must be a markdown file",
        ));
        return;
    }
    let Some(name) = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
    else {
        errors.push(ResourceError::new(
            &path,
            "bundled prompt file name is not valid UTF-8",
        ));
        return;
    };
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            errors.push(ResourceError::new(
                &path,
                format!("failed to read file: {err}"),
            ));
            return;
        }
    };
    let parsed = match parse_markdown(&content) {
        Ok(parsed) => parsed,
        Err(message) => {
            errors.push(ResourceError::new(&path, message));
            return;
        }
    };
    let description = parsed
        .frontmatter
        .as_ref()
        .and_then(|fields| fields.get("description").cloned());
    templates.insert(
        name.clone(),
        PromptTemplate {
            name,
            description,
            body: parsed.body,
            source,
            path,
        },
    );
}

fn load_bundled_theme(
    package_dir: &Path,
    relative: &str,
    source: ResourceSource,
    themes: &mut BTreeMap<String, Theme>,
    errors: &mut Vec<ResourceError>,
) {
    let Some(path) = resolve_relative(package_dir, relative, errors) else {
        return;
    };
    if require_regular_file(&path, package_dir, errors).is_none() {
        return;
    }
    let is_toml = match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => false,
        Some("toml") => true,
        _ => {
            errors.push(ResourceError::new(
                &path,
                "bundled theme must be a json or toml file",
            ));
            return;
        }
    };
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            errors.push(ResourceError::new(
                &path,
                format!("failed to read file: {err}"),
            ));
            return;
        }
    };
    match parse_theme_content(&path, source, &content, is_toml) {
        Ok(theme) => {
            themes.insert(theme.name.clone(), theme);
        }
        Err(message) => errors.push(ResourceError::new(&path, message)),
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
        let result = require_regular_file(&path, &missing_root, &mut errors);
        assert!(result.is_none());
        assert!(
            errors.iter().any(|error| error
                .message
                .contains("failed to resolve package directory")),
            "{errors:?}"
        );
    }
}
