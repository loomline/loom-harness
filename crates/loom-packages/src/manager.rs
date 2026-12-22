//! Package manager: install, update, remove, list, and registry search.
//!
//! All mutations are scoped to a caller-supplied user or project layout.
//! Installs stage into a sibling directory on the same filesystem and swap it
//! into `<root>/<name>/<version>` atomically after validation, trust checks,
//! host capability checks, and update-consent checks have all passed.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use loom_ext::abi::{DependencySpec, HostCapabilities};
use loom_layout::WorkspaceLayout;

use crate::digest::package_tree_digest;
use crate::error::{
    PackageError, PackageResult, config_error, invalid_request, io_error, not_found, prefix_error,
};
use crate::fsutil::{StagingDir, remove_path, remove_path_best_effort, unique_sibling};
use crate::lockfile::{LockedPackage, Lockfile, PackageGeneration, order_scoped_dependency_graph};
use crate::package::{PackageValidator, validate_package};
use crate::policy::{
    Consent, added_capabilities, check_consent, ensure_scope_trusted, granted_capabilities,
};
use crate::provenance::{ProvenanceVerifier, StructuralProvenanceVerifier};
use crate::registry::{RegistryIndex, RegistryPackage, RegistrySource};
use crate::scope::PackageScope;
pub(crate) use crate::scope_lock::{
    installed_consent_baseline, installed_previous_package, with_scope_lock,
};
use crate::source::{MaterializedSource, SourceOrigin, SourceSpec, materialize};

/// Layout and policy for a [`PackageManager`].
#[derive(Debug, Clone)]
pub struct PackageConfig {
    pub user_root: Option<PathBuf>,
    pub user_lockfile: Option<PathBuf>,
    pub project_root: PathBuf,
    pub project_lockfile: PathBuf,
    pub project_trusted: bool,
    pub host_capabilities: HostCapabilities,
    pub registry: Option<RegistrySource>,
}

impl PackageConfig {
    /// Derive package roots from an application-supplied
    /// [`WorkspaceLayout`]: the layout's user package directory and lockfile
    /// for the user scope (when a user config directory is configured), and
    /// its project package directory and lockfile for the project scope.
    /// Project scope is untrusted by default.
    ///
    /// Layouts without a user config directory still support project-scope
    /// operations; attempting a user-scope operation fails closed with a
    /// configuration error.
    pub fn from_layout(layout: &WorkspaceLayout) -> PackageResult<Self> {
        let user_root = layout.user_packages_dir();
        let user_lockfile = layout.user_packages_lockfile();
        let (user_root, user_lockfile) = match (user_root, user_lockfile) {
            (Some(root), Some(lockfile)) => (Some(root), Some(lockfile)),
            _ => (None, None),
        };
        Ok(Self {
            user_root,
            user_lockfile,
            project_root: layout.packages_dir(),
            project_lockfile: layout.packages_lockfile(),
            project_trusted: false,
            host_capabilities: HostCapabilities::new(),
            registry: None,
        })
    }

    pub fn with_user_paths(
        mut self,
        root: impl Into<PathBuf>,
        lockfile: impl Into<PathBuf>,
    ) -> Self {
        self.user_root = Some(root.into());
        self.user_lockfile = Some(lockfile.into());
        self
    }

    pub fn with_project_paths(
        mut self,
        root: impl Into<PathBuf>,
        lockfile: impl Into<PathBuf>,
    ) -> Self {
        self.project_root = root.into();
        self.project_lockfile = lockfile.into();
        self
    }

    pub fn with_project_trusted(mut self, trusted: bool) -> Self {
        self.project_trusted = trusted;
        self
    }

    pub fn with_host_capabilities(mut self, host: HostCapabilities) -> Self {
        self.host_capabilities = host;
        self
    }

    pub fn with_registry(mut self, registry: RegistrySource) -> Self {
        self.registry = Some(registry);
        self
    }

    pub fn with_registry_url(mut self, url: impl Into<String>) -> Self {
        self.registry = Some(RegistrySource::Url(url.into()));
        self
    }

    pub fn with_registry_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.registry = Some(RegistrySource::Path(path.into()));
        self
    }
}

/// Options for [`PackageManager::install`].
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    consent: Consent,
    archive_sha256: Option<String>,
}

impl InstallOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_consent(mut self, consent: Consent) -> Self {
        self.consent = consent;
        self
    }

    /// Approves specific newly added capability tokens. Other added tokens
    /// still fail closed with [`PackageError::ConsentRequired`].
    pub fn approve_added_capabilities<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.consent = self.consent.approve(tokens);
        self
    }

    /// Expected archive SHA-256 for direct http(s) sources. Conflicts with a
    /// `#sha256=` fragment in the source spec.
    pub fn with_archive_sha256(mut self, sha256: impl Into<String>) -> Self {
        self.archive_sha256 = Some(sha256.into());
        self
    }

    pub fn consent(&self) -> &Consent {
        &self.consent
    }
}

struct ResolvedTarget {
    spec: SourceSpec,
    origin: SourceOrigin,
    expected_name: Option<String>,
    expected_version: Option<String>,
    archive_sha256: Option<String>,
}

struct PreparedInstall {
    name: String,
    version: String,
    materialized: MaterializedSource,
    source_origin: SourceOrigin,
    capabilities: Vec<String>,
    dependencies: Vec<String>,
    digest: String,
    /// Previously granted capabilities used for consent.
    consent_baseline: Option<Vec<String>>,
    staging: StagingDir,
}

struct RegistryReference {
    name: String,
    version: Option<String>,
}

/// Library entry point for managing extension packages.
pub struct PackageManager {
    pub(crate) config: PackageConfig,
    cached_registry: Mutex<Option<RegistryIndex>>,
    validator: Option<Arc<dyn PackageValidator>>,
    provenance_verifier: Arc<dyn ProvenanceVerifier>,
}

impl PackageManager {
    pub fn new(config: PackageConfig) -> Self {
        Self {
            config,
            cached_registry: Mutex::new(None),
            validator: None,
            provenance_verifier: Arc::new(StructuralProvenanceVerifier),
        }
    }

    /// Installs an optional runtime package validator used on install, update,
    /// inspect, and link validation. Without one, only structural checks run.
    pub fn with_validator<V: PackageValidator + 'static>(mut self, validator: V) -> Self {
        self.validator = Some(Arc::new(validator));
        self
    }

    /// Overrides the provenance verifier invoked whenever a lockfile entry
    /// carries provenance metadata (including linked entries).
    pub fn with_provenance_verifier(mut self, verifier: Arc<dyn ProvenanceVerifier>) -> Self {
        self.provenance_verifier = verifier;
        self
    }

    pub fn validator(&self) -> Option<&dyn PackageValidator> {
        self.validator.as_deref()
    }

    pub fn provenance_verifier(&self) -> &dyn ProvenanceVerifier {
        self.provenance_verifier.as_ref()
    }

    pub fn config(&self) -> &PackageConfig {
        &self.config
    }

    /// Root directory for user-scope installed packages. Returns an empty path
    /// when this manager was built from a project-only layout without a user
    /// config directory; prefer [`Self::try_user_package_dir`] for new callers.
    pub fn user_package_dir(&self) -> &Path {
        self.config
            .user_root
            .as_deref()
            .unwrap_or_else(|| Path::new(""))
    }

    /// Root directory for user-scope installed packages; fails closed when no
    /// user config directory was configured.
    pub fn try_user_package_dir(&self) -> PackageResult<&Path> {
        self.config.user_root.as_deref().ok_or_else(|| {
            config_error(
                "user-scope package operations require a user config directory in the layout",
            )
        })
    }

    /// Root directory for project-scope installed packages; fails closed when
    /// the project is not trusted.
    pub fn project_package_dir(&self) -> PackageResult<&Path> {
        ensure_scope_trusted(PackageScope::Project, self.config.project_trusted)?;
        Ok(&self.config.project_root)
    }

    /// Root directory for `scope`; project scope requires trust and user scope
    /// requires a configured user config directory.
    pub fn package_dir(&self, scope: PackageScope) -> PackageResult<&Path> {
        self.ensure_scope(scope)?;
        self.root_path(scope)
    }

    /// Absolute install directories (`<root>/<name>/<version>`) recorded in
    /// the lockfile for `scope`.
    pub fn installed_dirs(&self, scope: PackageScope) -> PackageResult<Vec<PathBuf>> {
        self.ensure_scope(scope)?;
        let root = self.root_path(scope)?.to_path_buf();
        let lockfile = Lockfile::load(self.lockfile_path(scope)?)?;
        Ok(lockfile
            .packages()
            .iter()
            .map(|package| package.effective_dir(&root))
            .collect())
    }

    /// Entries from the user lockfile (when configured) plus the project
    /// lockfile when the project is trusted. Use [`Self::list_scope`] for a
    /// fail-closed single-scope read.
    pub fn list(&self) -> PackageResult<Vec<LockedPackage>> {
        let mut packages = Vec::new();
        if self.config.user_lockfile.is_some() {
            packages.extend(self.list_scope(PackageScope::User)?);
        }
        if self.config.project_trusted {
            packages.extend(self.list_scope(PackageScope::Project)?);
        }
        Ok(packages)
    }

    /// Entries from the lockfile for one scope. Project scope fails closed
    /// without trust.
    pub fn list_scope(&self, scope: PackageScope) -> PackageResult<Vec<LockedPackage>> {
        self.ensure_scope(scope)?;
        let lockfile = Lockfile::load(self.lockfile_path(scope)?)?;
        Ok(lockfile.packages().to_vec())
    }

    /// Fetches the configured registry index and replaces the cached copy.
    pub async fn refresh_index(&self) -> PackageResult<RegistryIndex> {
        let source = self.registry_source()?;
        let index = RegistryIndex::load(source).await?;
        *self.registry_cache_guard() = Some(index.clone());
        Ok(index)
    }

    /// Alias for [`Self::refresh_index`].
    pub async fn fetch_registry(&self) -> PackageResult<RegistryIndex> {
        self.refresh_index().await
    }

    /// Searches the configured registry (fetching the index on first use).
    pub async fn search(&self, query: &str) -> PackageResult<Vec<RegistryPackage>> {
        let index = self.registry_index().await?;
        Ok(index.search(query))
    }

    /// Installs from a direct source spec (`local:...`, plain path,
    /// `git+...`, `http(s)://...`) or a registry reference (`name[@version]`
    /// or `registry:name[@version]`).
    pub async fn install(
        &self,
        scope: PackageScope,
        source: &str,
        options: &InstallOptions,
    ) -> PackageResult<LockedPackage> {
        self.ensure_scope(scope)?;
        // Surface malformed or inconsistent lockfile state before touching
        // the filesystem.
        let _ = self.load_verified_lockfile(scope)?;
        let target = self.resolve_target(source, options).await?;
        self.perform_install(scope, target, &options.consent).await
    }

    /// Removes a package directory and its lockfile entry.
    pub fn remove(&self, scope: PackageScope, name: &str) -> PackageResult<LockedPackage> {
        self.ensure_scope(scope)?;
        let root = self.root_path(scope)?.to_path_buf();
        let lockfile_path = self.lockfile_path(scope)?.to_path_buf();
        with_scope_lock(&root, &lockfile_path, false, || {
            let lockfile = self.load_verified_lockfile(scope)?;
            let entry = lockfile.get(name).cloned().ok_or_else(|| {
                not_found(format!(
                    "package `{name}` is not installed in the {} scope",
                    scope.as_str()
                ))
            })?;
            let mut projected = lockfile.clone();
            let removed = projected
                .remove(name)
                .expect("lockfile entry checked above");
            // Reject removal that leaves dependents pointing at a missing
            // package before moving any directory.
            self.validate_dependencies_across_scopes(scope, &projected)?;
            let name_dir = root.join(name);
            let backup = if entry.linked {
                None
            } else {
                match fs::symlink_metadata(&name_dir) {
                    Ok(_) => {
                        let backup_path = unique_sibling(&root, "backup")?;
                        fs::rename(&name_dir, &backup_path).map_err(|error| {
                            io_error("move package directory aside", &name_dir, error)
                        })?;
                        Some(backup_path)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(io_error("inspect package directory", &name_dir, error));
                    }
                }
            };
            if let Err(error) = projected.save(&lockfile_path) {
                if let Some(backup_path) = backup {
                    let _ = fs::rename(&backup_path, &name_dir);
                }
                return Err(error);
            }
            if let Some(backup_path) = backup {
                remove_path_best_effort(&backup_path);
            }
            Ok(removed)
        })
    }

    /// Updates one named package or every non-linked package in `scope`.
    /// Only entries whose origin is [`SourceOrigin::Registry`] re-resolve
    /// against the configured registry; local, git, and direct HTTP archive
    /// packages always re-resolve from their locked source.
    ///
    /// All targets are materialized, validated, and consent-checked before any
    /// package directory or lockfile entry is committed, and multi-package
    /// updates ask for consent to the sorted union of added capabilities while
    /// validating dependency edges against the merged pending state.
    pub async fn update(
        &self,
        scope: PackageScope,
        name: Option<&str>,
        consent: &Consent,
    ) -> PackageResult<Vec<LockedPackage>> {
        self.ensure_scope(scope)?;
        let lockfile = self.load_verified_lockfile(scope)?;
        let is_batch = name.is_none();
        let targets: Vec<LockedPackage> = match name {
            Some(name) => {
                let entry = lockfile.get(name).cloned().ok_or_else(|| {
                    not_found(format!(
                        "package `{name}` is not installed in the {} scope",
                        scope.as_str()
                    ))
                })?;
                if entry.linked {
                    return Err(config_error(format!(
                        "package `{}` is linked from `{}`; unlink it before updating",
                        entry.name,
                        entry.local_path.as_deref().unwrap_or("")
                    )));
                }
                vec![entry]
            }
            None => lockfile
                .packages()
                .iter()
                .filter(|entry| !entry.linked)
                .cloned()
                .collect(),
        };
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let mut prepared = Vec::with_capacity(targets.len());
        for entry in targets {
            let target = self.update_target(&entry).await?;
            prepared.push(self.prepare_install(scope, target, is_batch).await?);
        }
        if is_batch {
            let mut projected = lockfile.clone();
            for item in &prepared {
                if let Some(mut updated) = projected.get(&item.name).cloned() {
                    updated.version = item.version.clone();
                    updated.dependencies = item.dependencies.clone();
                    projected.upsert(updated);
                }
            }
            self.validate_dependencies_across_scopes(scope, &projected)?;
        }
        let mut added = std::collections::BTreeSet::new();
        for item in &prepared {
            if let Some(baseline) = &item.consent_baseline {
                added.extend(added_capabilities(Some(baseline), &item.capabilities));
            }
        }
        if !added.is_empty() {
            let added: Vec<String> = added.into_iter().collect();
            if !consent.approves(&added) {
                return Err(PackageError::ConsentRequired { added });
            }
        }
        self.commit_prepared(scope, prepared, consent)
    }

    pub(crate) fn ensure_scope(&self, scope: PackageScope) -> PackageResult<()> {
        ensure_scope_trusted(scope, self.config.project_trusted)?;
        if scope == PackageScope::User
            && (self.config.user_root.is_none() || self.config.user_lockfile.is_none())
        {
            return Err(config_error(
                "user-scope package operations require a user config directory in the layout",
            ));
        }
        Ok(())
    }

    pub(crate) fn root_path(&self, scope: PackageScope) -> PackageResult<&Path> {
        match scope {
            PackageScope::User => self.config.user_root.as_deref().ok_or_else(|| {
                config_error(
                    "user-scope package operations require a user config directory in the layout",
                )
            }),
            PackageScope::Project => Ok(&self.config.project_root),
        }
    }

    pub(crate) fn lockfile_path(&self, scope: PackageScope) -> PackageResult<&Path> {
        match scope {
            PackageScope::User => self.config.user_lockfile.as_deref().ok_or_else(|| {
                config_error(
                    "user-scope package operations require a user config directory in the layout",
                )
            }),
            PackageScope::Project => Ok(&self.config.project_lockfile),
        }
    }

    /// Loads the scope lockfile and verifies every recorded installed tree
    /// and provenance record. Mutation and rollback paths use this so
    /// inconsistent state fails before any filesystem or lockfile change.
    pub(crate) fn load_verified_lockfile(&self, scope: PackageScope) -> PackageResult<Lockfile> {
        let lockfile = Lockfile::load(self.lockfile_path(scope)?)?;
        lockfile.verify_installed(self.root_path(scope)?)?;
        self.verify_lockfile_provenance(&lockfile)?;
        Ok(lockfile)
    }

    pub(crate) fn verify_lockfile_provenance(&self, lockfile: &Lockfile) -> PackageResult<()> {
        for package in lockfile.packages() {
            if let Some(provenance) = &package.provenance {
                self.provenance_verifier
                    .verify(package, package.digest.as_deref(), provenance)
                    .map_err(|error| {
                        prefix_error(
                            PackageError::from(error),
                            &format!("package `{}` provenance", package.name),
                        )
                    })?;
            }
        }
        Ok(())
    }

    fn registry_source(&self) -> PackageResult<&RegistrySource> {
        self.config
            .registry
            .as_ref()
            .ok_or_else(|| config_error("no package registry is configured"))
    }

    fn registry_cache_guard(&self) -> MutexGuard<'_, Option<RegistryIndex>> {
        self.cached_registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    async fn registry_index(&self) -> PackageResult<RegistryIndex> {
        let cached = self.registry_cache_guard().clone();
        if let Some(index) = cached {
            return Ok(index);
        }
        self.refresh_index().await
    }

    async fn resolve_target(
        &self,
        input: &str,
        options: &InstallOptions,
    ) -> PackageResult<ResolvedTarget> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(invalid_request("package source must not be empty"));
        }
        if let Some(rest) = trimmed.strip_prefix("registry:") {
            let reference = parse_registry_reference(rest)?;
            return self.resolve_registry_target(reference).await;
        }
        let has_source_prefix = trimmed.starts_with("local:")
            || trimmed.starts_with("git+")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://");
        if !has_source_prefix && !looks_like_path(trimmed) {
            let reference = parse_registry_reference(trimmed)?;
            return self.resolve_registry_target(reference).await;
        }
        let spec = SourceSpec::parse(trimmed)?;
        let origin = spec.origin();
        let archive_sha256 = match &spec {
            SourceSpec::Http { .. } => options.archive_sha256.clone(),
            _ => None,
        };
        Ok(ResolvedTarget {
            spec,
            origin,
            expected_name: None,
            expected_version: None,
            archive_sha256,
        })
    }

    async fn resolve_registry_target(
        &self,
        reference: RegistryReference,
    ) -> PackageResult<ResolvedTarget> {
        let _ = self.registry_source()?;
        let index = self.registry_index().await?;
        let resolved = index.resolve(&reference.name, reference.version.as_deref())?;
        let spec = SourceSpec::parse(&resolved.source)?;
        let archive_sha256 = match &spec {
            SourceSpec::Http { sha256, .. } => {
                let effective = resolved
                    .sha256
                    .clone()
                    .or_else(|| sha256.clone())
                    .ok_or_else(|| {
                        invalid_request(format!(
                            "registry entry `{}@{}` uses an http source without an archive sha256",
                            reference.name, resolved.version
                        ))
                    })?;
                Some(effective)
            }
            _ => None,
        };
        Ok(ResolvedTarget {
            spec,
            origin: SourceOrigin::Registry,
            expected_name: Some(reference.name),
            expected_version: Some(resolved.version),
            archive_sha256,
        })
    }

    async fn update_target(&self, entry: &LockedPackage) -> PackageResult<ResolvedTarget> {
        let origin = entry.effective_source_origin();
        if origin == SourceOrigin::Registry && self.config.registry.is_some() {
            let index = self.registry_index().await?;
            if index
                .packages
                .iter()
                .any(|package| package.name == entry.name)
            {
                return self
                    .resolve_registry_target(RegistryReference {
                        name: entry.name.clone(),
                        version: None,
                    })
                    .await;
            }
        }
        let spec = SourceSpec::parse(&entry.source)?;
        let archive_sha256 = match &spec {
            SourceSpec::Http { .. } => {
                Some(entry.resolved.archive_sha256.clone().ok_or_else(|| {
                    invalid_request(format!(
                        "locked package `{}` has an http source without a resolved archive sha256",
                        entry.name
                    ))
                })?)
            }
            _ => None,
        };
        Ok(ResolvedTarget {
            spec,
            origin,
            expected_name: Some(entry.name.clone()),
            expected_version: None,
            archive_sha256,
        })
    }

    async fn perform_install(
        &self,
        scope: PackageScope,
        target: ResolvedTarget,
        consent: &Consent,
    ) -> PackageResult<LockedPackage> {
        self.ensure_scope(scope)?;
        let prepared = self.prepare_install(scope, target, false).await?;
        check_consent(
            prepared.consent_baseline.as_deref(),
            &prepared.capabilities,
            consent,
        )?;
        let mut committed = self.commit_prepared(scope, vec![prepared], consent)?;
        committed
            .pop()
            .ok_or_else(|| crate::error::internal_error("committed install produced no package"))
    }

    async fn prepare_install(
        &self,
        scope: PackageScope,
        target: ResolvedTarget,
        defer_dependency_check: bool,
    ) -> PackageResult<PreparedInstall> {
        let root = self.root_path(scope)?.to_path_buf();
        let lockfile = self.load_verified_lockfile(scope)?;
        fs::create_dir_all(&root).map_err(|error| io_error("create package root", &root, error))?;
        let staging = StagingDir::new_in(&root)?;
        let materialized = materialize(
            &target.spec,
            staging.path(),
            target.archive_sha256.as_deref(),
        )
        .await?;
        let validated = validate_package(
            staging.path(),
            &self.config.host_capabilities,
            self.validator(),
        )?;
        let manifest = validated.manifest;
        if let Some(expected_name) = &target.expected_name
            && expected_name != &manifest.name
        {
            return Err(invalid_request(format!(
                "expected package `{expected_name}`, source contains `{}`",
                manifest.name
            )));
        }
        if let Some(expected_version) = &target.expected_version
            && expected_version != &manifest.version
        {
            return Err(invalid_request(format!(
                "expected version `{expected_version}` for package `{}`, manifest declares `{}`",
                manifest.name, manifest.version
            )));
        }
        let capabilities = granted_capabilities(&validated.grant);
        let locked_entry = lockfile.get(&manifest.name).cloned();
        if let Some(existing) = &locked_entry
            && existing.linked
        {
            return Err(config_error(format!(
                "package `{}` is linked from `{}`; unlink it before installing or updating",
                existing.name,
                existing.local_path.as_deref().unwrap_or("")
            )));
        }
        let dependencies = normalized_dependencies(&manifest.depends_on);
        if !defer_dependency_check {
            self.validate_pending_dependencies(scope, &manifest.name, &dependencies)?;
        }
        let digest = package_tree_digest(staging.path())?;
        let consent_baseline = installed_consent_baseline(
            &root,
            &manifest.name,
            &locked_entry,
            &self.config.host_capabilities,
            self.validator(),
        );
        Ok(PreparedInstall {
            name: manifest.name,
            version: manifest.version,
            materialized,
            source_origin: target.origin,
            capabilities,
            dependencies,
            digest,
            consent_baseline,
            staging,
        })
    }

    /// Swaps all prepared installs into place, updates one lockfile, and rolls
    /// back every directory swap if a later step fails. The scope lock covers
    /// the lockfile read, consent revalidation against current disk state, and
    /// all swaps so concurrent operations cannot interleave or widen a grant
    /// between preparation and commit.
    fn commit_prepared(
        &self,
        scope: PackageScope,
        prepared: Vec<PreparedInstall>,
        consent: &Consent,
    ) -> PackageResult<Vec<LockedPackage>> {
        let root = self.root_path(scope)?.to_path_buf();
        let lockfile_path = self.lockfile_path(scope)?.to_path_buf();
        with_scope_lock(&root, &lockfile_path, true, || {
            let mut lockfile = self.load_verified_lockfile(scope)?;
            for item in &prepared {
                let locked_entry = lockfile.get(&item.name).cloned();
                if let Some(existing) = &locked_entry
                    && existing.linked
                {
                    return Err(config_error(format!(
                        "package `{}` is linked from `{}`; unlink it before installing or updating",
                        existing.name,
                        existing.local_path.as_deref().unwrap_or("")
                    )));
                }
                let baseline = installed_consent_baseline(
                    &root,
                    &item.name,
                    &locked_entry,
                    &self.config.host_capabilities,
                    self.validator(),
                );
                check_consent(baseline.as_deref(), &item.capabilities, consent)?;
            }
            let mut undo: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
            let mut created_dirs: Vec<PathBuf> = Vec::new();
            let mut stale_dirs: Vec<PathBuf> = Vec::new();
            let result = (|| -> PackageResult<Vec<LockedPackage>> {
                let mut committed = Vec::with_capacity(prepared.len());
                for item in prepared {
                    let PreparedInstall {
                        name,
                        version,
                        materialized,
                        source_origin,
                        capabilities,
                        dependencies,
                        digest,
                        consent_baseline: _,
                        staging,
                    } = item;
                    let fresh_previous = lockfile.get(&name).cloned().or_else(|| {
                        installed_previous_package(
                            &root,
                            &name,
                            &self.config.host_capabilities,
                            self.validator(),
                        )
                    });
                    let previous_generation = match &fresh_previous {
                        Some(previous) if previous.version != version => {
                            Some(Box::new(PackageGeneration::from_locked(previous)))
                        }
                        Some(previous) => previous.previous.clone(),
                        None => None,
                    };
                    let name_dir = root.join(&name);
                    match fs::symlink_metadata(&name_dir) {
                        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                            return Err(invalid_request(format!(
                                "package directory `{}` is not a plain directory",
                                name_dir.display()
                            )));
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            fs::create_dir(&name_dir).map_err(|error| {
                                io_error("create package directory", &name_dir, error)
                            })?;
                            created_dirs.push(name_dir.clone());
                        }
                        Err(error) => {
                            return Err(io_error("inspect package directory", &name_dir, error));
                        }
                    }

                    let target_dir = name_dir.join(&version);
                    let backup = if fs::symlink_metadata(&target_dir).is_ok() {
                        let backup_path = unique_sibling(&name_dir, "backup")?;
                        fs::rename(&target_dir, &backup_path).map_err(|error| {
                            io_error("move existing package version aside", &target_dir, error)
                        })?;
                        Some(backup_path)
                    } else {
                        None
                    };
                    let staged_path = staging.keep();
                    if let Err(error) = fs::rename(&staged_path, &target_dir) {
                        if let Some(backup_path) = backup {
                            let _ = fs::rename(&backup_path, &target_dir);
                        }
                        let _ = remove_path(&staged_path);
                        return Err(io_error("install package version", &target_dir, error));
                    }
                    undo.push((target_dir.clone(), backup));
                    let installed_digest = package_tree_digest(&target_dir)?;
                    if installed_digest != digest {
                        return Err(config_error(format!(
                            "installed digest mismatch for package `{name}`: expected {digest}, got {installed_digest}"
                        )));
                    }
                    let locked = LockedPackage {
                        name: name.clone(),
                        version: version.clone(),
                        source: materialized.source,
                        source_origin: Some(source_origin),
                        resolved: materialized.resolved,
                        capabilities,
                        installed_path: Some(format!("{name}/{version}")),
                        digest: Some(digest),
                        dependencies,
                        linked: false,
                        local_path: None,
                        provenance: None,
                        previous: previous_generation,
                    };
                    lockfile.upsert(locked.clone());
                    committed.push(locked);
                    if let Some(previous) = &fresh_previous
                        && previous.version != version
                        && let Some(old_previous) = &previous.previous
                    {
                        let stale = old_previous.installed_dir(&root, &previous.name);
                        if stale != target_dir
                            && stale != root.join(&previous.name).join(&previous.version)
                        {
                            stale_dirs.push(stale);
                        }
                    }
                }
                self.validate_dependencies_across_scopes(scope, &lockfile)?;
                lockfile.save(&lockfile_path)?;
                Ok(committed)
            })();
            match result {
                Ok(committed) => {
                    for (_, backup) in &undo {
                        if let Some(backup_path) = backup {
                            remove_path_best_effort(backup_path);
                        }
                    }
                    for stale_dir in stale_dirs {
                        remove_path_best_effort(&stale_dir);
                    }
                    Ok(committed)
                }
                Err(error) => {
                    for (target_dir, backup) in undo.into_iter().rev() {
                        let _ = remove_path(&target_dir);
                        if let Some(backup_path) = backup {
                            let _ = fs::rename(&backup_path, &target_dir);
                        }
                    }
                    for dir in created_dirs.into_iter().rev() {
                        let _ = fs::remove_dir(&dir);
                    }
                    Err(error)
                }
            }
        })
    }

    /// Checks that `dependencies` are available in the combined user/project
    /// lockfiles and keep the combined dependency graph acyclic, overlaying
    /// the package being prepared.
    pub(crate) fn validate_pending_dependencies(
        &self,
        scope: PackageScope,
        package: &str,
        dependencies: &[String],
    ) -> PackageResult<()> {
        let mut edges = self.combined_dependency_edges(scope, None)?;
        edges.insert((scope, package.to_string()), dependencies.to_vec());
        order_scoped_dependency_graph(&edges).map(|_| ())
    }

    /// Checks all entries in `scope_lockfile` against the combined
    /// user/project lockfiles: declared dependencies must exist, user-scope
    /// packages must not depend on project-scope packages, and the combined
    /// dependency graph must be acyclic.
    pub(crate) fn validate_dependencies_across_scopes(
        &self,
        scope: PackageScope,
        scope_lockfile: &Lockfile,
    ) -> PackageResult<()> {
        let edges = self.combined_dependency_edges(scope, Some(scope_lockfile))?;
        order_scoped_dependency_graph(&edges).map(|_| ())
    }

    fn combined_dependency_edges(
        &self,
        scope: PackageScope,
        scope_lockfile: Option<&Lockfile>,
    ) -> PackageResult<BTreeMap<(PackageScope, String), Vec<String>>> {
        let mut edges = BTreeMap::new();
        match scope {
            PackageScope::Project => {
                if let Some(user_lockfile) = &self.config.user_lockfile {
                    for package in Lockfile::load(user_lockfile)?.packages() {
                        edges.insert(
                            (PackageScope::User, package.name.clone()),
                            package.dependencies.clone(),
                        );
                    }
                }
            }
            PackageScope::User if self.config.project_trusted => {
                for package in Lockfile::load(&self.config.project_lockfile)?.packages() {
                    edges.insert(
                        (PackageScope::Project, package.name.clone()),
                        package.dependencies.clone(),
                    );
                }
            }
            PackageScope::User => {}
        }
        if let Some(lockfile) = scope_lockfile {
            for package in lockfile.packages() {
                edges.insert((scope, package.name.clone()), package.dependencies.clone());
            }
        } else {
            for package in Lockfile::load(self.lockfile_path(scope)?)?.packages() {
                edges.insert((scope, package.name.clone()), package.dependencies.clone());
            }
        }
        Ok(edges)
    }
}

pub(crate) fn normalized_dependencies(dependencies: &[DependencySpec]) -> Vec<String> {
    let mut normalized: Vec<String> = dependencies.iter().map(|dep| dep.name.clone()).collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Bare names are registry references even when a directory with that name
/// exists in the current working directory; local sources need explicit path
/// syntax (`local:`, `./`, `../`, an explicit separator, or a `.` prefix).
fn looks_like_path(spec: &str) -> bool {
    spec.contains('/') || spec.contains('\\') || spec.starts_with('.')
}

fn parse_registry_reference(input: &str) -> PackageResult<RegistryReference> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(invalid_request(
            "registry package reference must not be empty",
        ));
    }
    let (name, version) = match trimmed.split_once('@') {
        Some((name, version)) => {
            if version.is_empty() || version.contains('@') {
                return Err(invalid_request(format!(
                    "invalid registry reference `{trimmed}`: expected `name` or `name@version`"
                )));
            }
            (name, Some(version.to_string()))
        }
        None => (trimmed, None),
    };
    if !valid_package_name(name) {
        return Err(invalid_request(format!(
            "invalid registry package name `{name}`"
        )));
    }
    if let Some(version) = &version
        && !valid_version_token(version)
    {
        return Err(invalid_request(format!(
            "invalid registry package version `{version}`"
        )));
    }
    Ok(RegistryReference {
        name: name.to_string(),
        version,
    })
}

fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_version_token(version: &str) -> bool {
    !version.is_empty()
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '_'))
}
