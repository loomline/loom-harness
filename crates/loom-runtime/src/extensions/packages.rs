//! Package-layer discovery and management helpers for host sessions.
//!
//! Discovery scans the layout's user package directory and, only when the
//! project is trusted, the project package directory under the host-chosen
//! state directory, plus host-supplied explicit package directories. Static
//! validation delegates language-specific entry checks to an injected
//! [`PackageValidator`]; `loom-runtime` never embeds a script runtime.

use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use loom_core::LoomError;
use loom_ext::{CapabilityGrant, ExtensionManifest, HostCapabilities, parse_manifest_toml};
use loom_layout::WorkspaceLayout;
use loom_packages::{
    Lockfile, PackageConfig, PackageManager, PackageValidator, RegistrySource,
    inspect_package_with_validator,
};
use loom_resources::{
    ResourceFilterSet, ResourceScope, ResourceSet, ResourceSource,
    load_package_resources_with_themes,
};
use loom_subagent::SubagentDefinition;

use super::resources::merge_resource_sets;

/// One installed package version directory discovered under a scope root or
/// supplied explicitly by the host.
#[derive(Debug, Clone)]
pub struct InstalledPackage {
    pub dir: PathBuf,
    pub manifest: ExtensionManifest,
    pub source: ResourceSource,
}

/// One package-layer load or validation diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageDiagnostic {
    /// Declared package name when the manifest parsed.
    pub package: Option<String>,
    /// Package directory or resource path involved.
    pub path: PathBuf,
    pub message: String,
}

impl fmt::Display for PackageDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Ordered package directories and the resources, subagents, and diagnostics
/// they contribute.
#[derive(Debug, Clone, Default)]
pub struct PackageLayer {
    /// Package directories handed to the extension host, in load order.
    pub dirs: Vec<PathBuf>,
    /// Merged skills, prompt templates, and themes from accepted packages.
    pub resources: ResourceSet,
    /// Subagent definitions contributed by accepted packages.
    pub subagents: Vec<SubagentDefinition>,
    /// Rejected packages and load errors for host display.
    pub diagnostics: Vec<PackageDiagnostic>,
}

/// Inputs for [`discover_package_layer`].
#[derive(Clone)]
pub struct PackageLayerOptions {
    /// Whether `<state_dir>/packages` may be scanned and loaded.
    pub project_trusted: bool,
    /// Host-supplied package directories validated before installed packages.
    pub extra_package_dirs: Vec<PathBuf>,
    /// Base resources whose skills are visible to package capability checks.
    pub base_resources: ResourceSet,
    /// Host capability tokens before accepted package skills are added.
    pub host_capabilities: HostCapabilities,
    /// Optional language-specific entry validator.
    pub validator: Option<Arc<dyn PackageValidator>>,
}

impl Default for PackageLayerOptions {
    fn default() -> Self {
        Self {
            project_trusted: false,
            extra_package_dirs: Vec::new(),
            base_resources: ResourceSet::default(),
            host_capabilities: HostCapabilities::standard(),
            validator: None,
        }
    }
}

impl fmt::Debug for PackageLayerOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackageLayerOptions")
            .field("project_trusted", &self.project_trusted)
            .field("extra_package_dirs", &self.extra_package_dirs)
            .field("host_capabilities", &self.host_capabilities)
            .field("has_validator", &self.validator.is_some())
            .finish_non_exhaustive()
    }
}

impl PackageLayerOptions {
    pub fn new(project_trusted: bool) -> Self {
        Self {
            project_trusted,
            ..Self::default()
        }
    }

    pub fn with_project_trusted(mut self, trusted: bool) -> Self {
        self.project_trusted = trusted;
        self
    }

    pub fn with_extra_package_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.extra_package_dirs = dirs;
        self
    }

    pub fn with_base_resources(mut self, resources: ResourceSet) -> Self {
        self.base_resources = resources;
        self
    }

    pub fn with_host_capabilities(mut self, capabilities: HostCapabilities) -> Self {
        self.host_capabilities = capabilities;
        self
    }

    pub fn with_validator(mut self, validator: Arc<dyn PackageValidator>) -> Self {
        self.validator = Some(validator);
        self
    }
}

struct Candidate {
    index: usize,
    package: InstalledPackage,
    resources: ResourceSet,
    resource_diagnostics: Vec<PackageDiagnostic>,
    subagents: Vec<SubagentDefinition>,
    subagent_diagnostics: Vec<PackageDiagnostic>,
}

fn sorted_dir_children(dir: &Path) -> Vec<PathBuf> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            fs::symlink_metadata(path)
                .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    dirs
}

fn read_installed_manifest(dir: &Path) -> Result<ExtensionManifest, String> {
    let manifest_path = dir.join("manifest.toml");
    let meta = fs::symlink_metadata(&manifest_path)
        .map_err(|error| format!("failed to read `{}`: {error}", manifest_path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "manifest `{}` must be a regular file",
            manifest_path.display()
        ));
    }
    let text = fs::read_to_string(&manifest_path)
        .map_err(|error| format!("failed to read `{}`: {error}", manifest_path.display()))?;
    parse_manifest_toml(&text).map_err(|error| error.message)
}

fn scan_installed_packages(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> (Vec<InstalledPackage>, Vec<PackageDiagnostic>) {
    let mut packages = Vec::new();
    let mut diagnostics = Vec::new();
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
    for (root, source, lock_path) in roots {
        let lockfile = match Lockfile::load(&lock_path) {
            Ok(lockfile) => lockfile,
            Err(error) => {
                diagnostics.push(PackageDiagnostic {
                    package: None,
                    path: lock_path.clone(),
                    message: format!("failed to load package lockfile: {error}"),
                });
                Lockfile::default()
            }
        };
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
            match read_installed_manifest(&version_dir) {
                Ok(manifest) => packages.push(InstalledPackage {
                    dir: version_dir,
                    manifest,
                    source,
                }),
                Err(message) => diagnostics.push(PackageDiagnostic {
                    package: Some(package_name),
                    path: version_dir,
                    message: format!("invalid package manifest: {message}"),
                }),
            }
        }
        // Linked developer packages have no installed version directory; their
        // lockfile entry points at the local source tree.
        for entry in lockfile.packages() {
            if !entry.linked {
                continue;
            }
            let dir = entry.effective_dir(&root);
            match read_installed_manifest(&dir) {
                Ok(manifest) => packages.push(InstalledPackage {
                    dir,
                    manifest,
                    source,
                }),
                Err(message) => diagnostics.push(PackageDiagnostic {
                    package: Some(entry.name.clone()),
                    path: dir,
                    message: format!("invalid package manifest: {message}"),
                }),
            }
        }
    }
    (packages, diagnostics)
}

/// Scans the layout's user package directory and, when trusted, its project
/// package directory for `<name>/<version>/manifest.toml` layouts. Symlinks
/// and invalid manifests are skipped; each package contributes only its active
/// version (the lockfile entry for the scope when present, otherwise the
/// highest semantic version).
pub fn discover_installed_packages(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> Vec<InstalledPackage> {
    scan_installed_packages(layout, project_trusted).0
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

/// Runs full static package validation while satisfying the manifest's own
/// capability requirements so capability checks can be applied separately to
/// the fixed-point capability pool.
fn validate_package_static(
    package: &InstalledPackage,
    validator: Option<&dyn PackageValidator>,
) -> Result<(), String> {
    let bypass =
        HostCapabilities::standard().with_capabilities(package.manifest.requires.iter().cloned());
    inspect_package_with_validator(&package.dir, &bypass, validator)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn load_package_resources(package: &InstalledPackage) -> (ResourceSet, Vec<PackageDiagnostic>) {
    let mut resources = load_package_resources_with_themes(
        &package.dir,
        &package.manifest.skills,
        &package.manifest.prompts,
        &package.manifest.themes,
        package.source,
    );
    let mut diagnostics: Vec<PackageDiagnostic> = resources
        .errors
        .drain(..)
        .map(|error| PackageDiagnostic {
            package: Some(package.manifest.name.clone()),
            path: error.path,
            message: error.message,
        })
        .collect();
    if !package.manifest.resource_filters.is_empty() {
        match ResourceFilterSet::parse(package.manifest.resource_filters.iter().map(String::as_str))
        {
            Ok(filters) => filters.apply(&mut resources, ResourceScope::Package),
            Err(error) => diagnostics.push(PackageDiagnostic {
                package: Some(package.manifest.name.clone()),
                path: package.dir.clone(),
                message: format!("package manifest resource_filters: {}", error.message),
            }),
        }
    }
    (resources, diagnostics)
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
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    if components.is_empty() {
        return Err("subagent definition path does not name a file".to_string());
    }
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return Err("subagent definition path escapes the package directory".to_string());
        };
        current.push(part);
        let meta = fs::symlink_metadata(&current)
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
    let canonical_root = fs::canonicalize(package_dir)
        .map_err(|error| format!("failed to resolve package directory: {error}"))?;
    let canonical = fs::canonicalize(&current)
        .map_err(|error| format!("failed to resolve subagent definition: {error}"))?;
    if !canonical.starts_with(&canonical_root) {
        return Err("subagent definition escapes the package directory".to_string());
    }
    Ok(current)
}

fn load_package_subagents(
    package: &InstalledPackage,
) -> (Vec<SubagentDefinition>, Vec<PackageDiagnostic>) {
    let mut definitions = Vec::new();
    let mut diagnostics = Vec::new();
    for relative in &package.manifest.subagents {
        let path = match resolve_package_file(&package.dir, relative) {
            Ok(path) => path,
            Err(message) => {
                diagnostics.push(PackageDiagnostic {
                    package: Some(package.manifest.name.clone()),
                    path: package.dir.join(relative),
                    message: format!("subagent definition: {message}"),
                });
                continue;
            }
        };
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                diagnostics.push(PackageDiagnostic {
                    package: Some(package.manifest.name.clone()),
                    path: path.clone(),
                    message: format!("failed to read subagent definition: {error}"),
                });
                continue;
            }
        };
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.to_ascii_lowercase());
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
                Err(error) => diagnostics.push(PackageDiagnostic {
                    package: Some(package.manifest.name.clone()),
                    path,
                    message: format!("invalid subagent definition: {}", error.message),
                }),
            },
            Err(message) => diagnostics.push(PackageDiagnostic {
                package: Some(package.manifest.name.clone()),
                path,
                message: format!("invalid subagent definition: {message}"),
            }),
        }
    }
    (definitions, diagnostics)
}

/// Discovers installed packages plus explicit host package directories,
/// validates them statically and against the fixed-point capability pool, and
/// merges the resources and subagent definitions of accepted packages.
///
/// Precedence follows load order: explicit host package directories first,
/// then user packages, then project packages (only when trusted). Later
/// accepted packages override same-named resources.
pub fn discover_package_layer(
    layout: &WorkspaceLayout,
    options: PackageLayerOptions,
) -> PackageLayer {
    let mut diagnostics = Vec::new();
    let mut discovered = Vec::new();
    for dir in &options.extra_package_dirs {
        match read_installed_manifest(dir) {
            Ok(manifest) => discovered.push(InstalledPackage {
                dir: dir.clone(),
                manifest,
                source: ResourceSource::Extension,
            }),
            Err(message) => diagnostics.push(PackageDiagnostic {
                package: None,
                path: dir.clone(),
                message: format!("invalid package manifest: {message}"),
            }),
        }
    }
    let (installed, scan_diagnostics) = scan_installed_packages(layout, options.project_trusted);
    diagnostics.extend(scan_diagnostics);
    discovered.extend(installed);

    let mut candidates = Vec::new();
    for (index, package) in discovered.into_iter().enumerate() {
        match validate_package_static(&package, options.validator.as_deref()) {
            Ok(()) => {
                let (resources, resource_diagnostics) = load_package_resources(&package);
                let (subagents, subagent_diagnostics) = load_package_subagents(&package);
                candidates.push(Candidate {
                    index,
                    package,
                    resources,
                    resource_diagnostics,
                    subagents,
                    subagent_diagnostics,
                });
            }
            Err(message) => diagnostics.push(PackageDiagnostic {
                package: Some(package.manifest.name.clone()),
                path: package.dir.clone(),
                message: format!(
                    "package `{}` ({}) rejected: {message}",
                    package.manifest.name, package.manifest.version
                ),
            }),
        }
    }

    let mut accepted: Vec<Candidate> = Vec::new();
    let mut pending = candidates;
    loop {
        let capabilities = capability_pool(&options, &accepted);
        let mut next = Vec::new();
        let mut progressed = false;
        for candidate in pending {
            if CapabilityGrant::from_manifest(&candidate.package.manifest, &capabilities).is_ok() {
                accepted.push(candidate);
                progressed = true;
            } else {
                next.push(candidate);
            }
        }
        pending = next;
        if !progressed {
            break;
        }
    }
    if !pending.is_empty() {
        let capabilities = capability_pool(&options, &accepted);
        for candidate in pending {
            if let Err(error) =
                CapabilityGrant::from_manifest(&candidate.package.manifest, &capabilities)
            {
                diagnostics.push(PackageDiagnostic {
                    package: Some(candidate.package.manifest.name.clone()),
                    path: candidate.package.dir.clone(),
                    message: format!(
                        "package `{}` ({}) rejected: {}",
                        candidate.package.manifest.name,
                        candidate.package.manifest.version,
                        error.message
                    ),
                });
            }
        }
    }
    accepted.sort_by_key(|candidate| candidate.index);
    let mut layer = PackageLayer {
        diagnostics,
        ..PackageLayer::default()
    };
    for candidate in accepted {
        layer.dirs.push(candidate.package.dir);
        merge_resource_sets(&mut layer.resources, &candidate.resources);
        layer.subagents.extend(candidate.subagents);
        layer.diagnostics.extend(candidate.resource_diagnostics);
        layer.diagnostics.extend(candidate.subagent_diagnostics);
    }
    layer
}

fn capability_pool(options: &PackageLayerOptions, accepted: &[Candidate]) -> HostCapabilities {
    let mut pool = options.base_resources.clone();
    for candidate in accepted {
        merge_resource_sets(&mut pool, &candidate.resources);
    }
    options
        .host_capabilities
        .clone()
        .with_skills(pool.skills.iter().map(|skill| skill.name.clone()))
}

/// Builds the package manager configuration for a layout, carrying the
/// caller's trust decision and host capability tokens.
pub fn package_manager_config(
    layout: &WorkspaceLayout,
    project_trusted: bool,
    host_capabilities: HostCapabilities,
) -> Result<PackageConfig, LoomError> {
    Ok(PackageConfig::from_layout(layout)?
        .with_project_trusted(project_trusted)
        .with_host_capabilities(host_capabilities))
}

/// Builds a package manager rooted at the layout with an optional injected
/// language validator and registry source.
pub fn build_package_manager(
    layout: &WorkspaceLayout,
    project_trusted: bool,
    host_capabilities: HostCapabilities,
    validator: Option<Arc<dyn PackageValidator>>,
    registry: Option<RegistrySource>,
) -> Result<PackageManager, LoomError> {
    let mut config = package_manager_config(layout, project_trusted, host_capabilities)?;
    if let Some(registry) = registry {
        config = config.with_registry(registry);
    }
    let mut manager = PackageManager::new(config);
    if let Some(validator) = validator {
        manager = manager.with_validator(validator);
    }
    Ok(manager)
}
