//! Installed package discovery, bundled manifest resources, and package
//! manager configuration for the coding agent.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use loom_core::{LoomError, PermissionMode};
use loom_ext::{
    CapabilityGrant, EXTENSION_API_VERSION, ExtensionManifest, HostCapabilities,
    parse_manifest_toml,
};
use loom_layout::WorkspaceLayout;
use loom_packages::{Lockfile, PackageConfig, PackageManager, RegistrySource};
use loom_resources::{
    ResourceError, ResourceFilterSet, ResourceScope, ResourceSet, ResourceSource,
    load_package_resources_with_themes, load_resources,
};
use loom_subagent::SubagentDefinition;

use crate::config::Config;
use crate::session::config_dir;

/// One installed package version directory discovered under a scope root.
#[derive(Debug, Clone)]
pub(crate) struct InstalledPackage {
    pub(crate) dir: PathBuf,
    pub(crate) manifest: ExtensionManifest,
    pub(crate) source: ResourceSource,
}

/// Installed package directories and the bundled resources they contribute.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackageLayer {
    pub(crate) dirs: Vec<PathBuf>,
    pub(crate) resources: ResourceSet,
    pub(crate) subagents: Vec<SubagentDefinition>,
}

/// Host capabilities shared by package validation and extension loading.
pub(crate) fn host_capabilities(resources: &ResourceSet) -> HostCapabilities {
    let tools = crate::builtins::capability_tool_names(resources);
    let modes = PermissionMode::BUILTIN_MODES
        .iter()
        .map(|mode| mode.to_string())
        .chain(std::iter::once("plan".to_string()));
    let capabilities = HostCapabilities::standard()
        .with_modes(modes)
        .with_skills(resources.skills.iter().map(|skill| skill.name.clone()))
        .with_tools(tools);
    #[cfg(feature = "scripting")]
    let capabilities = capabilities.with_features(["scripting"]);
    capabilities
}

fn sorted_dir_children(dir: &Path) -> Vec<PathBuf> {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            std::fs::symlink_metadata(path)
                .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    dirs
}

fn read_installed_manifest(dir: &Path) -> Option<ExtensionManifest> {
    let manifest_path = dir.join("manifest.toml");
    let meta = std::fs::symlink_metadata(&manifest_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&manifest_path).ok()?;
    parse_manifest_toml(&text).ok()
}

/// Scans the layout's user packages directory and, when trusted, its project
/// packages directory for `<name>/<version>/manifest.toml` layouts. Symlinks
/// and invalid manifests are skipped; each package contributes only its active
/// version (the lockfile entry for the scope when present, otherwise the
/// highest semantic version).
pub(crate) fn discover_installed_packages(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> Vec<InstalledPackage> {
    let mut roots = Vec::new();
    if let (Some(root), Some(lockfile)) =
        (layout.user_packages_dir(), layout.user_packages_lockfile())
    {
        roots.push((root, ResourceSource::User, lockfile));
    }
    if project_trusted {
        roots.push((
            layout.packages_dir(),
            ResourceSource::Project,
            layout.packages_lockfile(),
        ));
    }
    let mut packages = Vec::new();
    for (root, source, lock_path) in roots {
        let lockfile = Lockfile::load(&lock_path).unwrap_or_default();
        for package_dir in sorted_dir_children(&root) {
            let Some(package_name) = package_dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if lockfile
                .get(&package_name)
                .is_some_and(|entry| entry.linked)
            {
                continue;
            }
            let version_dirs = sorted_dir_children(&package_dir);
            let locked_version = lockfile
                .get(&package_name)
                .map(|entry| entry.version.as_str());
            let Some(version_dir) = select_active_version(&version_dirs, locked_version) else {
                continue;
            };
            if let Some(manifest) = read_installed_manifest(&version_dir) {
                packages.push(InstalledPackage {
                    dir: version_dir,
                    manifest,
                    source,
                });
            }
        }
        // Linked developer packages have no installed version directory; their
        // lockfile entry points at the local source tree.
        for entry in lockfile.packages() {
            if !entry.linked {
                continue;
            }
            let dir = entry.effective_dir(&root);
            if let Some(manifest) = read_installed_manifest(&dir) {
                packages.push(InstalledPackage {
                    dir,
                    manifest,
                    source,
                });
            }
        }
    }
    packages
}

fn select_active_version(
    version_dirs: &[PathBuf],
    locked_version: Option<&str>,
) -> Option<PathBuf> {
    if let Some(locked) = locked_version
        && let Some(dir) = version_dirs
            .iter()
            .find(|dir| version_dir_name(dir) == locked)
    {
        return Some(dir.clone());
    }
    version_dirs
        .iter()
        .max_by(|left, right| compare_versions(version_dir_name(left), version_dir_name(right)))
        .cloned()
}

fn version_dir_name(dir: &Path) -> &str {
    dir.file_name().and_then(|name| name.to_str()).unwrap_or("")
}

fn parse_version(value: &str) -> Option<(u64, u64, u64, Vec<String>)> {
    let core_and_pre = value.split_once('+').map(|(left, _)| left).unwrap_or(value);
    let (core, prerelease) = match core_and_pre.split_once('-') {
        Some((core, pre)) => (core, pre.split('.').map(str::to_string).collect()),
        None => (core_and_pre, Vec::new()),
    };
    let mut parts = core.split('.');
    let major = parse_version_number(parts.next()?)?;
    let minor = parse_version_number(parts.next()?)?;
    let patch = parse_version_number(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, prerelease))
}

fn parse_version_number(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

fn compare_versions(left: &str, right: &str) -> Ordering {
    match (parse_version(left), parse_version(right)) {
        (Some((lmajor, lminor, lpatch, lpre)), Some((rmajor, rminor, rpatch, rpre))) => {
            (lmajor, lminor, lpatch)
                .cmp(&(rmajor, rminor, rpatch))
                .then_with(|| compare_prerelease(&lpre, &rpre))
        }
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => left.cmp(right),
    }
}

fn compare_prerelease(left: &[String], right: &[String]) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (lpart, rpart) in left.iter().zip(right) {
                let order = match (is_numeric_identifier(lpart), is_numeric_identifier(rpart)) {
                    (true, true) => compare_numeric_identifier(lpart, rpart),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => lpart.cmp(rpart),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
            left.len().cmp(&right.len())
        }
    }
}

fn is_numeric_identifier(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn compare_numeric_identifier(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn validate_package_static(package: &InstalledPackage) -> Result<(), String> {
    let manifest = &package.manifest;
    manifest
        .check_api_version(EXTENSION_API_VERSION)
        .map_err(|error| error.message)?;
    let entry_path = package.dir.join(&manifest.entry);
    let entry_meta = std::fs::symlink_metadata(&entry_path)
        .map_err(|_| format!("missing entry script: {}", entry_path.display()))?;
    if entry_meta.file_type().is_symlink() {
        return Err(format!(
            "invalid entry path: `{}` must not be a symbolic link",
            manifest.entry
        ));
    }
    if !entry_meta.is_file() {
        return Err(format!("missing entry script: {}", entry_path.display()));
    }
    let canonical_package = std::fs::canonicalize(&package.dir)
        .map_err(|error| format!("invalid package dir: {error}"))?;
    let canonical_entry = std::fs::canonicalize(&entry_path)
        .map_err(|error| format!("failed to resolve entry path: {error}"))?;
    if !canonical_entry.starts_with(&canonical_package) {
        return Err(format!(
            "invalid entry path: `{}` escapes the package directory",
            manifest.entry
        ));
    }
    if let Some(expected) = &manifest.sha256 {
        let bytes = std::fs::read(&entry_path).map_err(|error| {
            format!(
                "failed to read entry script `{}`: {error}",
                entry_path.display()
            )
        })?;
        let actual = loom_artifacts::sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "package `{}` entry `{}` sha256 mismatch: manifest declares {}, computed {actual}",
                manifest.name,
                manifest.entry,
                expected.to_ascii_lowercase()
            ));
        }
    }
    Ok(())
}

fn merge_resources(target: &mut ResourceSet, source: &ResourceSet, include_errors: bool) {
    for skill in &source.skills {
        if let Some(existing) = target
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill.clone();
        } else {
            target.skills.push(skill.clone());
        }
    }
    for template in &source.templates {
        if let Some(existing) = target
            .templates
            .iter_mut()
            .find(|existing| existing.name == template.name)
        {
            *existing = template.clone();
        } else {
            target.templates.push(template.clone());
        }
    }
    for theme in &source.themes {
        if let Some(existing) = target
            .themes
            .iter_mut()
            .find(|existing| existing.name == theme.name)
        {
            *existing = theme.clone();
        } else {
            target.themes.push(theme.clone());
        }
    }
    target.skills.sort_by(|a, b| a.name.cmp(&b.name));
    target.templates.sort_by(|a, b| a.name.cmp(&b.name));
    target.themes.sort_by(|a, b| a.name.cmp(&b.name));
    if include_errors {
        target.errors.extend(source.errors.iter().cloned());
    }
}

#[cfg(feature = "scripting")]
const BUNDLED_GOAL_VERSION: &str = "0.1.0";

#[cfg(feature = "scripting")]
const BUNDLED_GOAL_NAME: &str = "loom-goal";

#[cfg(feature = "scripting")]
const BUNDLED_GOAL_FILES: &[(&str, &str)] = &[
    (
        "manifest.toml",
        include_str!("../../../extensions/loom-goal/manifest.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../../../extensions/loom-goal/config.schema.json"),
    ),
    (
        "main.lua",
        include_str!("../../../extensions/loom-goal/main.lua"),
    ),
];

/// Materializes the bundled `loom-goal` package into a deterministic cache
/// directory outside the workspace and user config trees. File contents are
/// written only when missing or different so concurrent sessions sharing the
/// cache converge on identical bytes.
#[cfg(feature = "scripting")]
fn materialize_bundled_goal_package() -> Option<PathBuf> {
    let dir = std::env::temp_dir()
        .join("loom-bundled")
        .join(format!("{BUNDLED_GOAL_NAME}-{BUNDLED_GOAL_VERSION}"));
    if let Err(error) = materialize_bundled_goal_files(&dir) {
        let _ = error;
        return None;
    }
    Some(dir)
}

#[cfg(feature = "scripting")]
fn materialize_bundled_goal_files(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "bundled package cache path is not a directory: {}",
            dir.display()
        )));
    }
    for (name, content) in BUNDLED_GOAL_FILES {
        let path = dir.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(std::io::Error::other(format!(
                    "bundled package file is not a regular file: {}",
                    path.display()
                )));
            }
            if std::fs::read_to_string(&path).is_ok_and(|existing| existing == *content) {
                continue;
            }
        }
        std::fs::write(&path, content)?;
    }
    Ok(())
}

fn load_bundled_resources(package: &InstalledPackage) -> ResourceSet {
    let mut resources = load_package_resources_with_themes(
        &package.dir,
        &package.manifest.skills,
        &package.manifest.prompts,
        &package.manifest.themes,
        package.source,
    );
    if !package.manifest.resource_filters.is_empty() {
        match ResourceFilterSet::parse(package.manifest.resource_filters.iter().map(String::as_str))
        {
            Ok(filters) => filters.apply(&mut resources, ResourceScope::Package),
            Err(error) => resources.errors.push(ResourceError::new(
                &package.dir,
                format!("package manifest resource_filters: {}", error.message),
            )),
        }
    }
    resources
}

fn resolve_package_file(package_dir: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty() || relative.contains('\0') {
        return Err("invalid subagent definition path".to_string());
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        return Err("subagent definition path must be relative".to_string());
    }
    let mut current = package_dir.to_path_buf();
    let components: Vec<_> = path
        .components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .collect();
    if components.is_empty() {
        return Err("subagent definition path does not name a file".to_string());
    }
    for (index, component) in components.iter().enumerate() {
        let std::path::Component::Normal(part) = component else {
            return Err("subagent definition path escapes the package directory".to_string());
        };
        current.push(part);
        let meta = std::fs::symlink_metadata(&current)
            .map_err(|error| format!("failed to read subagent definition: {error}"))?;
        if meta.file_type().is_symlink() {
            return Err("subagent definitions must not be symbolic links".to_string());
        }
        let last = index + 1 == components.len();
        if last && !meta.is_file() {
            return Err("subagent definition is not a regular file".to_string());
        }
        if !last && !meta.is_dir() {
            return Err("subagent definition path component is not a directory".to_string());
        }
    }
    let canonical_root = std::fs::canonicalize(package_dir)
        .map_err(|error| format!("failed to resolve package directory: {error}"))?;
    let canonical = std::fs::canonicalize(&current)
        .map_err(|error| format!("failed to resolve subagent definition: {error}"))?;
    if !canonical.starts_with(&canonical_root) {
        return Err("subagent definition escapes the package directory".to_string());
    }
    Ok(current)
}

fn load_package_subagents(
    package: &InstalledPackage,
) -> (Vec<SubagentDefinition>, Vec<ResourceError>) {
    let mut definitions = Vec::new();
    let mut errors = Vec::new();
    for relative in &package.manifest.subagents {
        let path = match resolve_package_file(&package.dir, relative) {
            Ok(path) => path,
            Err(message) => {
                errors.push(ResourceError::new(
                    package.dir.join(relative),
                    format!("subagent definition: {message}"),
                ));
                continue;
            }
        };
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                errors.push(ResourceError::new(
                    &path,
                    format!("failed to read subagent definition: {error}"),
                ));
                continue;
            }
        };
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase());
        let parsed = match extension.as_deref() {
            Some("json") => serde_json::from_str::<SubagentDefinition>(&source)
                .map_err(|error| error.to_string()),
            Some("toml") => {
                toml::from_str::<SubagentDefinition>(&source).map_err(|error| error.to_string())
            }
            _ => Err("subagent definition must be a .json or .toml file".to_string()),
        };
        match parsed {
            Ok(definition) => match definition.validate() {
                Ok(()) => definitions.push(definition),
                Err(error) => errors.push(ResourceError::new(
                    &path,
                    format!("invalid subagent definition: {}", error.message),
                )),
            },
            Err(message) => errors.push(ResourceError::new(
                &path,
                format!("invalid subagent definition: {message}"),
            )),
        }
    }
    (definitions, errors)
}

/// Loads bundled skills and prompt templates from semantically valid installed
/// packages. Static validation (API version, entry path, sha256) runs first;
/// capability requirements are then checked to a fixed point so rejected
/// packages never contribute skills or other host capabilities. Later accepted
/// packages override same-named entries; errors accumulate. The explicit user
/// config directory keeps embedded sessions independent of HOME and
/// `LOOM_CONFIG_DIR`.
/// Discovers installed packages while validating required capabilities against
/// a caller-supplied base resource set (from an injected resource loader).
pub(crate) fn discover_package_layer_with_base(
    layout: &WorkspaceLayout,
    config: &Config,
    base: &ResourceSet,
) -> PackageLayer {
    discover_package_layer_with_base_and_bundled(layout, config, base, true)
}

/// Like [`discover_package_layer_with_base`], with control over whether the
/// bundled `loom-goal` package is included for hosts that do not enable the
/// default Lua host.
pub(crate) fn discover_package_layer_with_base_and_bundled(
    layout: &WorkspaceLayout,
    config: &Config,
    base: &ResourceSet,
    include_bundled_goal: bool,
) -> PackageLayer {
    let mut errors = Vec::new();
    let mut candidates = Vec::new();
    for (index, package) in discover_installed_packages(layout, config.trust_project)
        .into_iter()
        .enumerate()
    {
        match validate_package_static(&package) {
            Ok(()) => {
                let mut resources = load_bundled_resources(&package);
                let (subagents, subagent_errors) = load_package_subagents(&package);
                resources.errors.extend(subagent_errors);
                candidates.push((index, package, resources, subagents));
            }
            Err(message) => errors.push(ResourceError::new(
                &package.dir,
                format!(
                    "package `{}` ({}) rejected: {message}",
                    package.manifest.name, package.manifest.version
                ),
            )),
        }
    }
    let mut accepted: Vec<(
        usize,
        InstalledPackage,
        ResourceSet,
        Vec<SubagentDefinition>,
    )> = Vec::new();
    let mut pending = candidates;
    loop {
        let mut pool = base.clone();
        for (_, _, resources, _) in &accepted {
            merge_resources(&mut pool, resources, false);
        }
        let capabilities = host_capabilities(&pool);
        let mut next = Vec::new();
        let mut progressed = false;
        for candidate in pending {
            match CapabilityGrant::from_manifest(&candidate.1.manifest, &capabilities) {
                Ok(_) => {
                    accepted.push(candidate);
                    progressed = true;
                }
                Err(_) => next.push(candidate),
            }
        }
        if !progressed {
            pending = next;
            break;
        }
        pending = next;
    }
    if !pending.is_empty() {
        let mut pool = base.clone();
        for (_, _, resources, _) in &accepted {
            merge_resources(&mut pool, resources, false);
        }
        let capabilities = host_capabilities(&pool);
        for (_, package, _, _) in &pending {
            if let Err(error) = CapabilityGrant::from_manifest(&package.manifest, &capabilities) {
                errors.push(ResourceError::new(
                    &package.dir,
                    format!(
                        "package `{}` ({}) rejected: {}",
                        package.manifest.name, package.manifest.version, error.message
                    ),
                ));
            }
        }
    }
    accepted.sort_by_key(|(index, _, _, _)| *index);
    #[cfg(feature = "scripting")]
    let bundled_goal = if include_bundled_goal {
        let installed_goal = accepted
            .iter()
            .any(|(_, package, _, _)| package.manifest.name == BUNDLED_GOAL_NAME);
        if installed_goal {
            None
        } else {
            materialize_bundled_goal_package()
        }
    } else {
        None
    };
    #[cfg(not(feature = "scripting"))]
    let _ = include_bundled_goal;
    let mut dirs = Vec::new();
    #[cfg(feature = "scripting")]
    if let Some(dir) = bundled_goal {
        dirs.push(dir);
    }
    let mut resources = ResourceSet::default();
    let mut subagents = Vec::new();
    for (_, package, package_resources, package_subagents) in accepted {
        dirs.push(package.dir);
        merge_resources(&mut resources, &package_resources, true);
        subagents.extend(package_subagents);
    }
    resources.errors.extend(errors);
    PackageLayer {
        dirs,
        resources,
        subagents,
    }
}

/// Parses `[packages].registry`: HTTP(S) URLs are fetched; `file://`, `local:`,
/// and plain paths are local registry index files.
pub(crate) fn parse_registry_locator(locator: &str) -> Result<RegistrySource, LoomError> {
    let trimmed = locator.trim();
    if trimmed.is_empty() {
        return Err(LoomError::config(
            "package registry locator must not be empty",
        ));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(RegistrySource::Url(trimmed.to_string()));
    }
    let path = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("local:"))
        .unwrap_or(trimmed);
    if path.is_empty() {
        return Err(LoomError::config("package registry path must not be empty"));
    }
    Ok(RegistrySource::Path(PathBuf::from(path)))
}

/// Builds the package manager from the layered config and current resources.
pub(crate) fn build_package_manager(
    layout: &WorkspaceLayout,
    config: &Config,
    resources: &ResourceSet,
) -> Result<PackageManager, LoomError> {
    let mut package_config = PackageConfig::from_layout(layout)?
        .with_project_trusted(config.trust_project)
        .with_host_capabilities(host_capabilities(resources));
    if let Some(locator) = &config.packages.registry {
        package_config = package_config.with_registry(parse_registry_locator(locator)?);
    }
    let manager = PackageManager::new(package_config);
    #[cfg(feature = "scripting")]
    let manager = manager.with_validator(loom_script::LuaPackageValidator::new());
    Ok(manager)
}

/// Host-capability resources matching extension loading: disk resources plus
/// bundled skills from installed packages.
fn capability_resources_with_base(
    layout: &WorkspaceLayout,
    config: &Config,
    base: &ResourceSet,
) -> ResourceSet {
    let mut resources = base.clone();
    let layer = discover_package_layer_with_base(layout, config, base);
    for skill in layer.resources.skills {
        if let Some(existing) = resources
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill;
        } else {
            resources.skills.push(skill);
        }
    }
    resources.skills.sort_by(|a, b| a.name.cmp(&b.name));
    resources
}

/// Builds the package manager using the same host capabilities the extension
/// host receives.
pub(crate) fn build_package_manager_for_workspace(
    workspace: &Path,
    config: &Config,
) -> Result<PackageManager, LoomError> {
    build_package_manager_for_workspace_with_config_dir(workspace, config, &config_dir(workspace))
}

/// Builds the package manager rooted at an explicit user config directory.
pub(crate) fn build_package_manager_for_workspace_with_config_dir(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
) -> Result<PackageManager, LoomError> {
    let base = load_resources(
        &crate::config::workspace_layout_with_config_dir(workspace, config_dir),
        config.trust_project,
    );
    build_package_manager_for_workspace_with_base(workspace, config, config_dir, &base)
}

/// Builds the package manager with host capabilities computed from an
/// injected base resource set.
pub(crate) fn build_package_manager_for_workspace_with_base(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    base: &ResourceSet,
) -> Result<PackageManager, LoomError> {
    let layout = crate::config::workspace_layout_with_config_dir(workspace, config_dir);
    let resources = capability_resources_with_base(&layout, config, base);
    build_package_manager(&layout, config, &resources)
}
