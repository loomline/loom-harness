//! Package-layer discovery and management helpers for host sessions.
//!
//! Discovery scans the layout's user package directory and, only when the
//! project is trusted, the project package directory under the host-chosen
//! state directory, plus host-supplied explicit package directories. Static
//! validation delegates language-specific entry checks to an injected
//! [`PackageValidator`]; `loom-runtime` never embeds a script runtime.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use loom_core::LoomError;
use loom_ext::abi::{AbiManifest, CapabilityGrant, HostCapabilities, parse_abi_manifest_toml};
use loom_layout::WorkspaceLayout;
use loom_packages::{
    Lockfile, PackageConfig, PackageManager, PackageValidationOptions, PackageValidator,
    RegistrySource, inspect_package_with_options, is_resource_only_package,
    verify_and_intersect_capabilities,
};
use loom_resources::{
    ResourceFilterSet, ResourceSet, ResourceSource, SkillOriginScope,
    load_package_resources_with_integrity, resolve_skill_candidates, resolve_template_candidates,
    resolve_theme_candidates, sort_diagnostics,
};
use loom_subagent::SubagentDefinition;

use super::resources::merge_resource_sets;

/// One installed package version directory discovered under a scope root or
/// supplied explicitly by the host.
#[derive(Debug, Clone)]
pub struct InstalledPackage {
    pub dir: PathBuf,
    pub manifest: AbiManifest,
    pub source: ResourceSource,
    pub origin_scope: SkillOriginScope,
    /// Per-file lowercase SHA-256 hex hashes keyed by normalized `/`-separated
    /// relative paths for lockfile-verified non-linked packages; `None` for
    /// linked developer packages and unpinned `extra_package_dirs`.
    pub file_hashes: Option<BTreeMap<String, String>>,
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
    /// Names of accepted pure resource packages that were omitted from
    /// [`Self::dirs`] because they contain no executable extension entry.
    pub resource_only_packages: Vec<String>,
    /// Merged skills, prompt templates, and themes from accepted packages.
    pub resources: ResourceSet,
    /// Un-collapsed candidates and per-package load diagnostics/errors from
    /// accepted packages before cross-package override resolution, used by
    /// single-pass resolution in [`super::resources::merge_resources`].
    pub raw_resources: ResourceSet,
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
    /// Optional resource filters applied to package candidates before
    /// precedence override resolution.
    pub filters: ResourceFilterSet,
    /// Whether package skills are loaded and added to the capability pool.
    /// Defaults to `true`.
    pub skills_enabled: bool,
    /// When `true`, skip validating installed packages that declare zero
    /// declarative resources (`skills`, `prompts`, `themes`, `subagents`).
    /// Used when extensions are disabled so disabled code-only packages never
    /// inject spurious capability errors into session resources.
    pub declarative_resources_only: bool,
}

impl Default for PackageLayerOptions {
    fn default() -> Self {
        Self {
            project_trusted: false,
            extra_package_dirs: Vec::new(),
            base_resources: ResourceSet::default(),
            host_capabilities: HostCapabilities::standard(),
            validator: None,
            filters: ResourceFilterSet::default(),
            skills_enabled: true,
            declarative_resources_only: false,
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
            .field("skills_enabled", &self.skills_enabled)
            .field(
                "declarative_resources_only",
                &self.declarative_resources_only,
            )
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

    pub fn with_filters(mut self, filters: ResourceFilterSet) -> Self {
        self.filters = filters;
        self
    }

    pub fn with_skills_enabled(mut self, enabled: bool) -> Self {
        self.skills_enabled = enabled;
        self
    }

    pub fn with_declarative_resources_only(mut self, only: bool) -> Self {
        self.declarative_resources_only = only;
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

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

pub(crate) fn is_resource_only_package_dir(dir: &Path) -> bool {
    read_installed_manifest(dir)
        .ok()
        .is_some_and(|manifest| is_resource_only_package(&manifest, dir))
}

fn read_installed_manifest(dir: &Path) -> Result<AbiManifest, String> {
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
    parse_abi_manifest_toml(&text).map_err(|error| error.message)
}

/// Scans installed packages for one scope root. The lockfile is authoritative:
/// malformed lockfiles fail closed for the whole scope, and only entries whose
/// installed tree digest verifies and whose manifest identity matches are
/// loaded. Unlocked directories are skipped with diagnostics.
fn scan_scope_packages(
    root: &Path,
    origin_scope: SkillOriginScope,
    lock_path: &Path,
) -> (Vec<InstalledPackage>, Vec<PackageDiagnostic>, Lockfile) {
    let source = origin_scope.resource_source();
    let mut packages = Vec::new();
    let mut diagnostics = Vec::new();
    let lockfile = match Lockfile::load(lock_path) {
        Ok(lockfile) => lockfile,
        Err(error) => {
            diagnostics.push(PackageDiagnostic {
                package: None,
                path: lock_path.to_path_buf(),
                message: format!("failed to load package lockfile: {error}"),
            });
            return (packages, diagnostics, Lockfile::new());
        }
    };
    let mut allowed_dirs = std::collections::BTreeSet::new();
    for entry in lockfile.packages() {
        let dir = entry.effective_dir(root);
        let file_hashes = match entry.verify_installed_with_manifest(root) {
            Ok(file_hashes) => file_hashes,
            Err(error) => {
                diagnostics.push(PackageDiagnostic {
                    package: Some(entry.name.clone()),
                    path: dir,
                    message: error.to_string(),
                });
                continue;
            }
        };
        if !entry.linked {
            allowed_dirs.insert(entry.installed_dir(root));
        }
        if let Some(previous) = &entry.previous {
            allowed_dirs.insert(previous.installed_dir(root, &entry.name));
        }
        let manifest = match read_installed_manifest(&dir) {
            Ok(manifest) => manifest,
            Err(message) => {
                diagnostics.push(PackageDiagnostic {
                    package: Some(entry.name.clone()),
                    path: dir,
                    message: format!("invalid package manifest: {message}"),
                });
                continue;
            }
        };
        if let Err(error) = entry.verify_manifest_identity(&manifest) {
            diagnostics.push(PackageDiagnostic {
                package: Some(entry.name.clone()),
                path: dir,
                message: error.to_string(),
            });
            continue;
        }
        if entry.linked
            && let Err(error) = verify_and_intersect_capabilities(entry, &manifest)
        {
            diagnostics.push(PackageDiagnostic {
                package: Some(entry.name.clone()),
                path: dir,
                message: error.to_string(),
            });
            continue;
        }
        packages.push(InstalledPackage {
            dir,
            manifest,
            source,
            origin_scope,
            file_hashes,
        });
    }

    let root_meta = match fs::symlink_metadata(root) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            diagnostics.push(PackageDiagnostic {
                package: None,
                path: root.to_path_buf(),
                message: format!("failed to inspect package directory: {error}"),
            });
            None
        }
    };
    if root_meta
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_symlink() || !meta.is_dir())
    {
        diagnostics.push(PackageDiagnostic {
            package: None,
            path: root.to_path_buf(),
            message: "package directory must be a plain directory".to_string(),
        });
        return (packages, diagnostics, lockfile);
    }
    if root_meta.is_none() {
        return (packages, diagnostics, lockfile);
    }
    for package_dir in sorted_children(root) {
        let meta = match fs::symlink_metadata(&package_dir) {
            Ok(meta) => meta,
            Err(error) => {
                diagnostics.push(PackageDiagnostic {
                    package: None,
                    path: package_dir,
                    message: format!("failed to inspect package path: {error}"),
                });
                continue;
            }
        };
        let package_name = package_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string);
        // Ignore the per-scope OS advisory lock file created by loom-packages
        // when it is a regular non-symlink file.
        if package_name.as_deref() == Some(".packages.lock.flock")
            && meta.file_type().is_file()
            && !meta.file_type().is_symlink()
        {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            diagnostics.push(PackageDiagnostic {
                package: package_name,
                path: package_dir,
                message: "unlocked package path is not a plain directory".to_string(),
            });
            continue;
        }
        let entry = package_name.as_deref().and_then(|name| lockfile.get(name));
        if entry.is_some_and(|entry| entry.linked) {
            diagnostics.push(PackageDiagnostic {
                package: package_name,
                path: package_dir,
                message: "unlocked package directory conflicts with a linked lockfile entry"
                    .to_string(),
            });
            continue;
        }
        let version_dirs = sorted_children(&package_dir);
        if version_dirs.is_empty() {
            diagnostics.push(PackageDiagnostic {
                package: package_name,
                path: package_dir,
                message: "unlocked package directory is not in the lockfile".to_string(),
            });
            continue;
        }
        for version_dir in version_dirs {
            let meta = match fs::symlink_metadata(&version_dir) {
                Ok(meta) => meta,
                Err(error) => {
                    diagnostics.push(PackageDiagnostic {
                        package: package_name.clone(),
                        path: version_dir,
                        message: format!("failed to inspect package version path: {error}"),
                    });
                    continue;
                }
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                diagnostics.push(PackageDiagnostic {
                    package: package_name.clone(),
                    path: version_dir,
                    message: "unlocked package version path is not a plain directory".to_string(),
                });
                continue;
            }
            if !allowed_dirs.contains(&version_dir) {
                diagnostics.push(PackageDiagnostic {
                    package: package_name.clone(),
                    path: version_dir,
                    message: "unlocked package version directory is not in the lockfile"
                        .to_string(),
                });
            }
        }
    }
    (packages, diagnostics, lockfile)
}

fn scan_installed_packages(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> (Vec<InstalledPackage>, Vec<PackageDiagnostic>) {
    let mut by_name: std::collections::BTreeMap<String, Vec<InstalledPackage>> =
        std::collections::BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut merged_lock = Lockfile::new();
    let mut roots = Vec::new();
    if let (Some(root), Some(lockfile)) =
        (layout.user_packages_dir(), layout.user_packages_lockfile())
    {
        roots.push((root, SkillOriginScope::UserPackage, lockfile));
    }
    if project_trusted {
        roots.push((
            layout.packages_dir(),
            SkillOriginScope::ProjectPackage,
            layout.packages_lockfile(),
        ));
    }
    for (root, origin_scope, lock_path) in roots {
        let (scope_packages, scope_diagnostics, lockfile) =
            scan_scope_packages(&root, origin_scope, &lock_path);
        for entry in lockfile.packages() {
            merged_lock.upsert(entry.clone());
        }
        for package in scope_packages {
            by_name
                .entry(package.manifest.name.clone())
                .or_default()
                .push(package);
        }
        diagnostics.extend(scope_diagnostics);
    }
    let ordered_names = match merged_lock.resolve_dependency_order() {
        Ok(names) => names,
        Err(error) => {
            diagnostics.push(PackageDiagnostic {
                package: None,
                path: layout.packages_lockfile(),
                message: format!("failed to resolve package dependency order: {error}"),
            });
            return (Vec::new(), diagnostics);
        }
    };
    let mut packages = Vec::new();
    for name in &ordered_names {
        if let Some(entries) = by_name.remove(name) {
            packages.extend(entries);
        }
    }
    // Preserve any verified entries not present in the merged lock (defensive).
    for entries in by_name.into_values() {
        packages.extend(entries);
    }
    let scope_of: std::collections::HashMap<String, ResourceSource> = packages
        .iter()
        .map(|package| (package.manifest.name.clone(), package.source))
        .collect();
    let has_user_dep_on_project = merged_lock.packages().iter().any(|entry| {
        scope_of.get(&entry.name) == Some(&ResourceSource::User)
            && entry
                .dependencies
                .iter()
                .any(|dep| scope_of.get(dep) == Some(&ResourceSource::Project))
    });
    if !has_user_dep_on_project {
        let topo_rank: std::collections::HashMap<&str, usize> = ordered_names
            .iter()
            .enumerate()
            .map(|(index, name)| (name.as_str(), index))
            .collect();
        packages.sort_by_key(|package| {
            let scope_rank = match package.source {
                ResourceSource::Extension => 0usize,
                ResourceSource::User => 1usize,
                ResourceSource::Project => 2usize,
            };
            let dep_rank = topo_rank
                .get(package.manifest.name.as_str())
                .copied()
                .unwrap_or(usize::MAX);
            (scope_rank, dep_rank)
        });
    }
    (packages, diagnostics)
}

/// Scans the layout's user package directory and, when trusted, its project
/// package directory using each scope's lockfile as the authority. Malformed
/// lockfiles fail closed for the scope; unlocked or tampered directories are
/// skipped with diagnostics rather than loaded.
pub fn discover_installed_packages(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> Vec<InstalledPackage> {
    scan_installed_packages(layout, project_trusted).0
}

/// Like [`discover_installed_packages`], returning load and tamper diagnostics
/// alongside the verified packages.
pub fn discover_installed_packages_with_diagnostics(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> (Vec<InstalledPackage>, Vec<PackageDiagnostic>) {
    scan_installed_packages(layout, project_trusted)
}

/// Runs full static package validation while satisfying the manifest's own
/// capability requirements so capability checks can be applied separately to
/// the fixed-point capability pool.
fn validate_package_static(
    package: &InstalledPackage,
    validator: Option<&dyn PackageValidator>,
    skills_enabled: bool,
) -> Result<(), String> {
    let bypass =
        HostCapabilities::standard().with_capabilities(package.manifest.requires.iter().cloned());
    let options = PackageValidationOptions::default().with_check_skills(skills_enabled);
    inspect_package_with_options(&package.dir, &bypass, validator, options)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn load_package_resources(
    package: &InstalledPackage,
    skills_enabled: bool,
) -> (ResourceSet, Vec<PackageDiagnostic>) {
    let skill_paths: &[String] = if skills_enabled {
        &package.manifest.skills
    } else {
        &[]
    };
    let mut resources = load_package_resources_with_integrity(
        &package.dir,
        skill_paths,
        &package.manifest.prompts,
        &package.manifest.themes,
        package.origin_scope,
        Some(&package.manifest.name),
        package.file_hashes.as_ref(),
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
            Ok(filters) => filters.apply(&mut resources, package.origin_scope.filter_scope()),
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
        match loom_packages::parse_subagent_definition(&path) {
            Ok(definition) => definitions.push(definition),
            Err(error) => diagnostics.push(PackageDiagnostic {
                package: Some(package.manifest.name.clone()),
                path,
                message: error.to_string(),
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
                origin_scope: SkillOriginScope::Builtin,
                file_hashes: None,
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
        let has_declarative_resources = !package.manifest.skills.is_empty()
            || !package.manifest.prompts.is_empty()
            || !package.manifest.themes.is_empty()
            || !package.manifest.subagents.is_empty();
        if options.declarative_resources_only && !has_declarative_resources {
            continue;
        }
        match validate_package_static(
            &package,
            options.validator.as_deref(),
            options.skills_enabled,
        ) {
            Ok(()) => {
                let (resources, resource_diagnostics) =
                    load_package_resources(&package, options.skills_enabled);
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
            if CapabilityGrant::from_abi_manifest(&candidate.package.manifest, &capabilities)
                .is_ok()
            {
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
                CapabilityGrant::from_abi_manifest(&candidate.package.manifest, &capabilities)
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
    let mut skill_candidates = Vec::new();
    let mut template_candidates = Vec::new();
    let mut theme_candidates = Vec::new();
    for candidate in accepted {
        if is_resource_only_package(&candidate.package.manifest, &candidate.package.dir) {
            layer
                .resource_only_packages
                .push(candidate.package.manifest.name);
        } else {
            layer.dirs.push(candidate.package.dir);
        }
        skill_candidates.extend(candidate.resources.skills);
        template_candidates.extend(candidate.resources.templates);
        theme_candidates.extend(candidate.resources.themes);
        layer.resources.errors.extend(candidate.resources.errors);
        layer
            .resources
            .diagnostics
            .extend(candidate.resources.diagnostics);
        layer.subagents.extend(candidate.subagents);
        layer.diagnostics.extend(candidate.resource_diagnostics);
        layer.diagnostics.extend(candidate.subagent_diagnostics);
    }
    layer.raw_resources.skills = skill_candidates.clone();
    layer.raw_resources.templates = template_candidates.clone();
    layer.raw_resources.themes = theme_candidates.clone();
    layer.raw_resources.errors = layer.resources.errors.clone();
    layer.raw_resources.diagnostics = layer.resources.diagnostics.clone();
    sort_diagnostics(&mut layer.raw_resources.diagnostics);

    layer.resources.skills = resolve_skill_candidates(
        skill_candidates,
        &options.filters,
        &mut layer.resources.diagnostics,
    );
    layer.resources.templates = resolve_template_candidates(
        template_candidates,
        &options.filters,
        &mut layer.resources.diagnostics,
    );
    layer.resources.themes = resolve_theme_candidates(
        theme_candidates,
        &options.filters,
        &mut layer.resources.diagnostics,
    );
    sort_diagnostics(&mut layer.resources.diagnostics);
    layer
}

fn capability_pool(options: &PackageLayerOptions, accepted: &[Candidate]) -> HostCapabilities {
    if !options.skills_enabled {
        return options.host_capabilities.clone();
    }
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
