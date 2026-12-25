//! Per-scope package lockfile.
//!
//! Format: pretty-printed JSON with a fixed schema version, packages sorted by
//! name, and capability/dependency lists sorted so the file is deterministic
//! regardless of install order. Writes go through a sibling temp file plus
//! rename so a failed write never corrupts an existing lockfile.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use loom_ext::abi::{AbiManifest, validate_capability_token};
use serde::{Deserialize, Serialize};

use crate::digest::{package_tree_manifest, validate_digest_format};
use crate::error::{PackageError, PackageResult, config_error, io_error, prefix_error};
use crate::fsutil::write_atomic;
use crate::provenance::{PackageProvenance, validate_provenance, validate_provenance_structure};
use crate::scope::PackageScope;
use crate::source::{ResolvedSource, SourceOrigin};

/// Schema version written by this crate.
pub const LOCKFILE_VERSION: u32 = 1;

/// One installed package recorded in a lockfile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// Canonical source spec used to resolve/update the package.
    pub source: String,
    /// Original source kind recorded at install time so updates never replace
    /// a local/git/archive package with a colliding registry package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_origin: Option<SourceOrigin>,
    /// Git commit and/or verified archive digest resolved at install time.
    #[serde(default)]
    pub resolved: ResolvedSource,
    /// Capability tokens granted to the package (sorted).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Install path relative to the scope root (`<name>/<version>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
    /// Content digest of the installed package tree (`sha256:<64 hex>`).
    /// Required for non-linked installed packages; absent for linked entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Declarative package names this package depends on (sorted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    /// Developer-mode local package linked in place without copying files.
    #[serde(default, skip_serializing_if = "is_false")]
    pub linked: bool,
    /// Canonical absolute path of a linked local package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    /// Publisher signatures/attestations bound to `digest` (provenance only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PackageProvenance>,
    /// Metadata for the replaced generation, kept for rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<PackageGeneration>>,
}

/// Bounded metadata for one replaced package generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageGeneration {
    pub version: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_origin: Option<SourceOrigin>,
    #[serde(default)]
    pub resolved: ResolvedSource,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PackageProvenance>,
}

impl PackageGeneration {
    pub(crate) fn from_locked(package: &LockedPackage) -> Self {
        Self {
            version: package.version.clone(),
            source: package.source.clone(),
            source_origin: package.source_origin,
            resolved: package.resolved.clone(),
            capabilities: package.capabilities.clone(),
            digest: package.digest.clone(),
            installed_path: package
                .installed_path
                .clone()
                .or_else(|| Some(package.relative_install_path())),
            dependencies: package.dependencies.clone(),
            provenance: package.provenance.clone(),
        }
    }

    /// Installed directory for this generation under `scope_root`.
    pub fn installed_dir(&self, scope_root: &Path, name: &str) -> PathBuf {
        match &self.installed_path {
            Some(path) => scope_root.join(path),
            None => scope_root.join(name).join(&self.version),
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl LockedPackage {
    /// Source origin recorded at install time, falling back to source-string
    /// inference for legacy lockfiles without `source_origin`.
    pub fn effective_source_origin(&self) -> SourceOrigin {
        self.source_origin
            .unwrap_or_else(|| SourceOrigin::infer_from_source(&self.source))
    }

    /// Relative install directory inside the scope root.
    pub fn relative_install_path(&self) -> String {
        format!("{}/{}", self.name, self.version)
    }

    /// Absolute install directory under `scope_root`.
    pub fn installed_dir(&self, scope_root: &Path) -> PathBuf {
        scope_root.join(&self.name).join(&self.version)
    }

    /// Directory whose files are loaded for this entry: the linked local path
    /// for linked packages, otherwise the installed version directory.
    pub fn effective_dir(&self, scope_root: &Path) -> PathBuf {
        if self.linked
            && let Some(local_path) = &self.local_path
        {
            return PathBuf::from(local_path);
        }
        self.installed_dir(scope_root)
    }

    /// Verifies this entry's installed tree: linked entries must point at an
    /// existing plain directory, and non-linked entries must have an installed
    /// directory whose content digest matches the recorded digest.
    pub fn verify_installed(&self, scope_root: &Path) -> PackageResult<()> {
        self.verify_installed_with_manifest(scope_root).map(|_| ())
    }

    /// Like [`Self::verify_installed`], also returning the verified single-pass
    /// per-file SHA-256 manifest (`Some(map)`) for non-linked packages and
    /// `None` for developer-mode linked packages.
    pub fn verify_installed_with_manifest(
        &self,
        scope_root: &Path,
    ) -> PackageResult<Option<BTreeMap<String, String>>> {
        if self.linked {
            let local_path = self.local_path.as_deref().ok_or_else(|| {
                config_error(format!(
                    "linked package `{}` is missing local_path in lockfile",
                    self.name
                ))
            })?;
            let path = Path::new(local_path);
            let meta = fs::symlink_metadata(path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    config_error(format!(
                        "linked package `{}` local path `{local_path}` does not exist",
                        self.name
                    ))
                } else {
                    io_error("inspect linked package path", path, error)
                }
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(config_error(format!(
                    "linked package `{}` local path `{local_path}` is not a plain directory",
                    self.name
                )));
            }
            return Ok(None);
        }
        if self.installed_path.is_none() {
            return Err(config_error(format!(
                "package `{}` is missing installed_path in lockfile",
                self.name
            )));
        }
        let expected = self.digest.as_deref().ok_or_else(|| {
            config_error(format!(
                "package `{}` is missing a digest in lockfile",
                self.name
            ))
        })?;
        let dir = self.installed_dir(scope_root);
        let meta = fs::symlink_metadata(&dir).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                config_error(format!(
                    "installed directory `{}` for package `{}` does not exist",
                    dir.display(),
                    self.name
                ))
            } else {
                io_error("inspect installed package directory", &dir, error)
            }
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(config_error(format!(
                "installed path `{}` for package `{}` is not a plain directory",
                dir.display(),
                self.name
            )));
        }
        let (actual, file_hashes) = package_tree_manifest(&dir)?;
        if actual != expected {
            return Err(config_error(format!(
                "digest mismatch for package `{}`: lockfile records {expected}, installed tree is {actual}",
                self.name
            )));
        }
        Ok(Some(file_hashes))
    }

    /// Checks that the installed package manifest declares the same identity
    /// (name and version) as this lockfile entry.
    pub fn verify_manifest_identity(&self, manifest: &AbiManifest) -> PackageResult<()> {
        if manifest.name != self.name || manifest.version != self.version {
            return Err(config_error(format!(
                "manifest identity mismatch for package `{}` {}: installed tree declares `{}` {}",
                self.name, self.version, manifest.name, manifest.version
            )));
        }
        Ok(())
    }
}

/// Lockfile document for one scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lockfile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub packages: Vec<LockedPackage>,
}

fn default_version() -> u32 {
    LOCKFILE_VERSION
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            version: LOCKFILE_VERSION,
            packages: Vec::new(),
        }
    }
}

impl Lockfile {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads a lockfile. A missing file yields an empty lockfile; malformed
    /// JSON, unsupported versions, and unsafe entries are structured errors.
    pub fn load(path: &Path) -> PackageResult<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(io_error("read package lockfile", path, error)),
        };
        Self::parse(&text)
            .map_err(|error| prefix_error(error, &format!("package lockfile `{}`", path.display())))
    }

    /// Parses and validates lockfile JSON text, returning canonical sorted
    /// order.
    pub fn parse(text: &str) -> PackageResult<Self> {
        let mut lockfile: Self = serde_json::from_str(text)
            .map_err(|error| config_error(format!("invalid package lockfile: {error}")))?;
        if lockfile.version != LOCKFILE_VERSION {
            return Err(config_error(format!(
                "unsupported package lockfile version {}; expected {LOCKFILE_VERSION}",
                lockfile.version
            )));
        }
        lockfile.sort();
        lockfile.validate()?;
        Ok(lockfile)
    }

    /// Deterministic JSON representation (trailing newline included).
    pub fn to_json_string(&self) -> PackageResult<String> {
        let mut canonical = self.clone();
        canonical.version = LOCKFILE_VERSION;
        canonical.sort();
        canonical.validate()?;
        let mut text = serde_json::to_string_pretty(&canonical).map_err(|error| {
            config_error(format!("failed to serialize package lockfile: {error}"))
        })?;
        text.push('\n');
        Ok(text)
    }

    /// Writes the lockfile atomically (sibling temp file plus rename).
    pub fn save(&self, path: &Path) -> PackageResult<()> {
        let text = self.to_json_string()?;
        write_atomic(path, text.as_bytes())
    }

    pub fn packages(&self) -> &[LockedPackage] {
        &self.packages
    }

    pub fn get(&self, name: &str) -> Option<&LockedPackage> {
        self.packages.iter().find(|package| package.name == name)
    }

    /// Inserts or replaces the entry for `package.name`, keeping sorted order.
    pub fn upsert(&mut self, package: LockedPackage) {
        self.packages
            .retain(|existing| existing.name != package.name);
        self.packages.push(package);
        self.sort();
    }

    /// Removes the entry for `name`, returning it when present.
    pub fn remove(&mut self, name: &str) -> Option<LockedPackage> {
        let index = self
            .packages
            .iter()
            .position(|package| package.name == name)?;
        Some(self.packages.remove(index))
    }

    /// Stable ordering: packages by name, capabilities and dependencies sorted
    /// and deduped.
    pub fn sort(&mut self) {
        self.packages.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.version.cmp(&right.version))
        });
        for package in &mut self.packages {
            package.capabilities.sort();
            package.capabilities.dedup();
            package.dependencies.sort();
            package.dependencies.dedup();
            if let Some(previous) = &mut package.previous {
                previous.capabilities.sort();
                previous.capabilities.dedup();
                previous.dependencies.sort();
                previous.dependencies.dedup();
            }
        }
    }

    /// Validates that every declared dependency exists in this lockfile and
    /// that the dependency graph is acyclic.
    pub fn validate_dependencies(&self) -> PackageResult<()> {
        self.validate_dependency_fields()?;
        order_dependency_graph(&self.dependency_edges(), true).map(|_| ())
    }

    /// Deterministic topological order: every dependency appears before its
    /// dependents, with independent packages ordered by name. Missing
    /// dependencies and cycles fail closed.
    pub fn resolve_dependency_order(&self) -> PackageResult<Vec<String>> {
        self.validate_dependency_fields()?;
        order_dependency_graph(&self.dependency_edges(), true)
    }

    /// Verifies installed package directories against lockfile entries and
    /// digests. Linked packages must point at an existing plain directory;
    /// non-linked packages must have an installed directory whose tree digest
    /// matches the recorded digest. Any mismatch fails closed.
    pub fn verify_installed(&self, scope_root: &Path) -> PackageResult<()> {
        self.validate()?;
        for package in &self.packages {
            package.verify_installed(scope_root)?;
        }
        Ok(())
    }

    fn dependency_edges(&self) -> BTreeMap<String, Vec<String>> {
        self.packages
            .iter()
            .map(|package| (package.name.clone(), package.dependencies.clone()))
            .collect()
    }

    fn validate_dependency_fields(&self) -> PackageResult<()> {
        for package in &self.packages {
            for dependency in &package.dependencies {
                if !valid_package_name(dependency) {
                    return Err(config_error(format!(
                        "invalid dependency name `{dependency}` for package `{}` in lockfile",
                        package.name
                    )));
                }
                if dependency == &package.name {
                    return Err(config_error(format!(
                        "package `{}` must not depend on itself in lockfile",
                        package.name
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> PackageResult<()> {
        let mut seen = BTreeSet::new();
        for package in &self.packages {
            if !valid_package_name(&package.name) {
                return Err(config_error(format!(
                    "invalid package name `{}` in lockfile",
                    package.name
                )));
            }
            if !seen.insert(package.name.as_str()) {
                return Err(config_error(format!(
                    "duplicate package `{}` in lockfile",
                    package.name
                )));
            }
            if !valid_version_segment(&package.version) {
                return Err(config_error(format!(
                    "invalid package version `{}` for `{}` in lockfile",
                    package.version, package.name
                )));
            }
            if package.source.trim().is_empty() {
                return Err(config_error(format!(
                    "empty source for package `{}` in lockfile",
                    package.name
                )));
            }
            for capability in &package.capabilities {
                validate_capability_token(capability).map_err(|error| {
                    config_error(format!(
                        "invalid capability for package `{}` in lockfile: {}",
                        package.name, error.message
                    ))
                })?;
            }
            if package.linked {
                validate_linked_package(package)?;
            } else {
                validate_installed_package(package)?;
            }
            if let Some(installed_path) = &package.installed_path {
                validate_installed_path(installed_path, &package.name, &package.version)?;
            }
            for dependency in &package.dependencies {
                if !valid_package_name(dependency) {
                    return Err(config_error(format!(
                        "invalid dependency name `{dependency}` for package `{}` in lockfile",
                        package.name
                    )));
                }
            }
            if let Some(provenance) = &package.provenance {
                let result = match &package.digest {
                    Some(digest) => validate_provenance(provenance, digest),
                    None => validate_provenance_structure(provenance),
                };
                result.map_err(|error| {
                    prefix_error(error, &format!("package `{}` provenance", package.name))
                })?;
            }
            if let Some(previous) = &package.previous {
                validate_generation(previous, &package.name)?;
            }
        }
        self.validate_dependency_fields()?;
        order_dependency_graph(&self.dependency_edges(), false).map(|_| ())
    }
}

fn validate_linked_package(package: &LockedPackage) -> PackageResult<()> {
    let local_path = package.local_path.as_deref().ok_or_else(|| {
        config_error(format!(
            "linked package `{}` requires local_path in lockfile",
            package.name
        ))
    })?;
    validate_local_path(local_path, &package.name)?;
    if package.installed_path.is_some() {
        return Err(config_error(format!(
            "linked package `{}` must not have installed_path in lockfile",
            package.name
        )));
    }
    if package.digest.is_some() {
        return Err(config_error(format!(
            "linked package `{}` must not have a digest in lockfile",
            package.name
        )));
    }
    let expected_source = format!("local:{local_path}");
    if package.source != expected_source {
        return Err(config_error(format!(
            "linked package `{}` source must be `{expected_source}` in lockfile",
            package.name
        )));
    }
    Ok(())
}

fn validate_installed_package(package: &LockedPackage) -> PackageResult<()> {
    if package.local_path.is_some() {
        return Err(config_error(format!(
            "non-linked package `{}` must not have local_path in lockfile",
            package.name
        )));
    }
    if package.installed_path.is_none() {
        return Err(config_error(format!(
            "missing installed_path for installed package `{}` in lockfile",
            package.name
        )));
    }
    let digest = package.digest.as_deref().ok_or_else(|| {
        config_error(format!(
            "missing digest for installed package `{}` in lockfile",
            package.name
        ))
    })?;
    validate_digest_format(digest)
        .map_err(|error| prefix_error(error, &format!("package `{}` digest", package.name)))?;
    Ok(())
}

fn validate_generation(generation: &PackageGeneration, package_name: &str) -> PackageResult<()> {
    if !valid_version_segment(&generation.version) {
        return Err(config_error(format!(
            "invalid previous version `{}` for package `{package_name}` in lockfile",
            generation.version
        )));
    }
    if generation.source.trim().is_empty() {
        return Err(config_error(format!(
            "empty previous source for package `{package_name}` in lockfile"
        )));
    }
    for capability in &generation.capabilities {
        validate_capability_token(capability).map_err(|error| {
            config_error(format!(
                "invalid previous capability for package `{package_name}` in lockfile: {}",
                error.message
            ))
        })?;
    }
    for dependency in &generation.dependencies {
        if !valid_package_name(dependency) {
            return Err(config_error(format!(
                "invalid previous dependency `{dependency}` for package `{package_name}` in lockfile"
            )));
        }
        if dependency == package_name {
            return Err(config_error(format!(
                "previous generation of package `{package_name}` must not depend on itself in lockfile"
            )));
        }
    }
    let digest = generation.digest.as_deref().ok_or_else(|| {
        config_error(format!(
            "previous generation of `{package_name}` is missing digest in lockfile"
        ))
    })?;
    validate_digest_format(digest).map_err(|error| {
        prefix_error(
            error,
            &format!("previous generation of `{package_name}` digest"),
        )
    })?;
    let installed_path = generation.installed_path.as_deref().ok_or_else(|| {
        config_error(format!(
            "previous generation of `{package_name}` is missing installed_path in lockfile"
        ))
    })?;
    validate_installed_path(installed_path, package_name, &generation.version)?;
    if let Some(provenance) = &generation.provenance {
        validate_provenance(provenance, digest).map_err(|error| {
            prefix_error(
                error,
                &format!("previous generation of `{package_name}` provenance"),
            )
        })?;
    }
    Ok(())
}

fn validate_local_path(path: &str, name: &str) -> PackageResult<()> {
    let local = Path::new(path);
    let invalid = path.is_empty()
        || path.contains('\0')
        || !local.is_absolute()
        || local
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir));
    if invalid {
        return Err(config_error(format!(
            "invalid local_path `{path}` for linked package `{name}` in lockfile"
        )));
    }
    Ok(())
}

fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_version_segment(version: &str) -> bool {
    !version.is_empty() && version != "." && version != ".." && !version.contains(['/', '\\', '\0'])
}

fn validate_installed_path(path: &str, name: &str, version: &str) -> PackageResult<()> {
    // The install layout is fixed at `<name>/<version>`; a lockfile entry
    // naming another path would silently disagree with `installed_dir`.
    let expected = format!("{name}/{version}");
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || path != expected
    {
        return Err(config_error(format!(
            "invalid installed_path `{path}` for package `{name}` in lockfile"
        )));
    }
    Ok(())
}

/// Deterministic topological ordering over a package dependency graph.
///
/// When `require_all` is true every dependency must name a node in `edges`;
/// when false, unknown targets are ignored (used during lockfile validation so
/// cross-scope dependencies can be resolved by the manager).
pub(crate) fn order_dependency_graph(
    edges: &BTreeMap<String, Vec<String>>,
    require_all: bool,
) -> PackageResult<Vec<String>> {
    let names: Vec<String> = edges.keys().cloned().collect();
    let index: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(position, name)| (name.as_str(), position))
        .collect();
    let mut indegree = vec![0usize; names.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); names.len()];
    for (position, name) in names.iter().enumerate() {
        let Some(dependencies) = edges.get(name) else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for dependency in dependencies {
            match index.get(dependency.as_str()) {
                Some(&target) => {
                    if seen.insert(target) {
                        indegree[position] += 1;
                        dependents[target].push(position);
                    }
                }
                None if require_all => {
                    return Err(PackageError::MissingDependency {
                        package: name.clone(),
                        dependency: dependency.clone(),
                    });
                }
                None => {}
            }
        }
    }
    let mut ready: BTreeSet<usize> = (0..names.len())
        .filter(|position| indegree[*position] == 0)
        .collect();
    let mut order = Vec::with_capacity(names.len());
    while let Some(current) = ready.pop_first() {
        order.push(names[current].clone());
        for &dependent in &dependents[current] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    if order.len() != names.len() {
        let packages: Vec<String> = (0..names.len())
            .filter(|position| indegree[*position] > 0)
            .map(|position| names[position].clone())
            .collect();
        return Err(PackageError::DependencyCycle { packages });
    }
    Ok(order)
}

/// Deterministic topological ordering keyed by `(PackageScope, name)` so
/// same-name packages in user and project scopes never collide.
///
/// Enforces the cross-scope boundary: user-scope packages may only depend on
/// user-scope packages (project-scope targets are rejected), while
/// project-scope packages resolve to project scope first and fall back to user
/// scope.
pub(crate) fn order_scoped_dependency_graph(
    edges: &BTreeMap<(PackageScope, String), Vec<String>>,
) -> PackageResult<Vec<(PackageScope, String)>> {
    let nodes: Vec<(PackageScope, String)> = edges.keys().cloned().collect();
    let index: BTreeMap<(&PackageScope, &str), usize> = nodes
        .iter()
        .enumerate()
        .map(|(position, (scope, name))| ((scope, name.as_str()), position))
        .collect();
    let mut indegree = vec![0usize; nodes.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (position, (scope, name)) in nodes.iter().enumerate() {
        let Some(dependencies) = edges.get(&(*scope, name.clone())) else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for dependency in dependencies {
            let target = match scope {
                PackageScope::User => {
                    if let Some(&idx) = index.get(&(&PackageScope::User, dependency.as_str())) {
                        idx
                    } else if index.contains_key(&(&PackageScope::Project, dependency.as_str())) {
                        return Err(config_error(format!(
                            "user-scope package `{name}` must not depend on project-scope package `{dependency}`"
                        )));
                    } else {
                        return Err(PackageError::MissingDependency {
                            package: name.clone(),
                            dependency: dependency.clone(),
                        });
                    }
                }
                PackageScope::Project => {
                    if let Some(&idx) = index.get(&(&PackageScope::Project, dependency.as_str())) {
                        idx
                    } else if let Some(&idx) =
                        index.get(&(&PackageScope::User, dependency.as_str()))
                    {
                        idx
                    } else {
                        return Err(PackageError::MissingDependency {
                            package: name.clone(),
                            dependency: dependency.clone(),
                        });
                    }
                }
            };
            if seen.insert(target) {
                indegree[position] += 1;
                dependents[target].push(position);
            }
        }
    }
    let mut ready: BTreeSet<usize> = (0..nodes.len())
        .filter(|position| indegree[*position] == 0)
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(current) = ready.pop_first() {
        order.push(nodes[current].clone());
        for &dependent in &dependents[current] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    if order.len() != nodes.len() {
        let mut packages: Vec<String> = (0..nodes.len())
            .filter(|position| indegree[*position] > 0)
            .map(|position| nodes[position].1.clone())
            .collect();
        packages.sort();
        packages.dedup();
        return Err(PackageError::DependencyCycle { packages });
    }
    Ok(order)
}
