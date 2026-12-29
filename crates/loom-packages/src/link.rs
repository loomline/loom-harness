//! Developer-mode local linked packages.
//!
//! Linking records a local package directory in the lockfile without copying
//! files. It is a visible developer-mode trust state: callers must set
//! [`LinkOptions::developer_mode`], project scope still requires project trust,
//! and capability changes over an existing entry still go through the exact
//! capability-diff consent check.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError};
use loom_ext::abi::AbiManifest;

use crate::error::{PackageResult, invalid_request, io_error, permission_error};
use crate::fsutil::remove_path_best_effort;
use crate::lockfile::LockedPackage;
use crate::manager::{PackageManager, installed_consent_baseline, with_scope_lock};
use crate::package::validate_package;
use crate::policy::{Consent, check_consent, granted_capabilities};
use crate::scope::PackageScope;
use crate::source::SourceOrigin;

/// Verifies that `manifest` does not request capabilities absent from the
/// locked `entry.capabilities` baseline, returning the intersected set of
/// permitted capabilities. Fails closed with [`ErrorKind::Permission`] when
/// any required capability was not previously consented.
pub fn verify_and_intersect_capabilities(
    entry: &LockedPackage,
    manifest: &AbiManifest,
) -> Result<BTreeSet<String>, LoomError> {
    let locked: BTreeSet<&str> = entry.capabilities.iter().map(String::as_str).collect();
    let mut unconsented: Vec<String> = manifest
        .requires
        .iter()
        .filter(|cap| !locked.contains(cap.as_str()))
        .cloned()
        .collect();
    if !unconsented.is_empty() {
        unconsented.sort();
        unconsented.dedup();
        return Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "linked package `{}` manifest requests unconsented capabilities: {}",
                entry.name,
                unconsented.join(", ")
            ),
        )
        .with_details(serde_json::json!({ "added_capabilities": unconsented })));
    }
    let mut granted: BTreeSet<String> = manifest.requires.iter().cloned().collect();
    for opt in &manifest.optional_requires {
        if locked.contains(opt.as_str()) {
            granted.insert(opt.clone());
        }
    }
    Ok(granted)
}

/// Options for [`PackageManager::link_local`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkOptions {
    /// Explicit opt-in to the developer-mode linked package trust state.
    pub developer_mode: bool,
}

impl LinkOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_developer_mode(mut self, developer_mode: bool) -> Self {
        self.developer_mode = developer_mode;
        self
    }
}

impl PackageManager {
    /// Links a local package directory in place (no file copy). Requires
    /// developer mode and scope trust; validates the package tree and
    /// manifest, records `linked = true` with a canonical `local_path` and
    /// `local:<canonical>` source, and checks capability-diff consent against
    /// an existing lock entry (or all requested capabilities on a fresh link).
    pub fn link_local(
        &self,
        scope: PackageScope,
        name_or_path: &str,
        path: &Path,
        options: &LinkOptions,
        consent: &Consent,
    ) -> PackageResult<LockedPackage> {
        self.ensure_scope(scope)?;
        if !options.developer_mode {
            return Err(permission_error(
                "linked local packages require developer mode (`LinkOptions { developer_mode: true }`)",
            ));
        }
        let validated = validate_package(path, &self.config.host_capabilities, self.validator())?;
        let canonical = fs::canonicalize(path)
            .map_err(|error| io_error("resolve local package path", path, error))?;
        let canonical_str = canonical
            .to_str()
            .ok_or_else(|| {
                invalid_request(format!(
                    "local package path `{}` is not valid UTF-8",
                    canonical.display()
                ))
            })?
            .to_string();
        let manifest = validated.manifest;
        check_expected_name(name_or_path, &manifest.name, path, &canonical)?;
        let capabilities = granted_capabilities(&validated.grant);
        let mut dependencies: Vec<String> = manifest
            .depends_on
            .iter()
            .map(|dep| dep.name.clone())
            .collect();
        dependencies.sort();
        dependencies.dedup();
        let entry = LockedPackage {
            name: manifest.name.clone(),
            version: manifest.version,
            source: format!("local:{canonical_str}"),
            source_origin: Some(SourceOrigin::LocalPath),
            resolved: Default::default(),
            capabilities,
            installed_path: None,
            digest: None,
            dependencies,
            linked: true,
            local_path: Some(canonical_str),
            provenance: None,
            previous: None,
        };
        let root = self.root_path(scope)?.to_path_buf();
        let lockfile_path = self.lockfile_path(scope)?.to_path_buf();
        with_scope_lock(&root, &lockfile_path, true, || {
            let lockfile = self.load_verified_lockfile(scope)?;
            let existing = lockfile.get(&entry.name).cloned();
            let baseline = match &existing {
                // Linked directories are mutable in place; never re-read the
                // live manifest as the consent baseline or edits silently
                // self-approve new capabilities on re-link.
                Some(old) if old.linked => Some(old.capabilities.clone()),
                _ => installed_consent_baseline(
                    &root,
                    &entry.name,
                    &existing,
                    &self.config.host_capabilities,
                    self.validator(),
                ),
            };
            check_consent(baseline.as_deref(), &entry.capabilities, consent)?;
            let mut projected = lockfile.clone();
            projected.upsert(entry.clone());
            self.validate_dependencies_across_scopes(scope, &projected)?;
            projected.save(&lockfile_path)?;
            if let Some(old) = &existing
                && !old.linked
            {
                remove_path_best_effort(&root.join(&entry.name));
            }
            Ok(entry.clone())
        })
    }

    /// Removes a linked lockfile entry without deleting the user's local
    /// package directory. Returns `true` when a linked entry was removed.
    pub fn unlink_local(&self, scope: PackageScope, name: &str) -> PackageResult<bool> {
        self.ensure_scope(scope)?;
        let root = self.root_path(scope)?.to_path_buf();
        let lockfile_path = self.lockfile_path(scope)?.to_path_buf();
        with_scope_lock(&root, &lockfile_path, false, || {
            let lockfile = self.load_verified_lockfile(scope)?;
            let Some(entry) = lockfile.get(name) else {
                return Ok(false);
            };
            if !entry.linked {
                return Ok(false);
            }
            let mut projected = lockfile.clone();
            projected.remove(name);
            // Reject unlinking that leaves other packages with a missing
            // dependency before saving the lockfile.
            self.validate_dependencies_across_scopes(scope, &projected)?;
            projected.save(&lockfile_path)?;
            Ok(true)
        })
    }

    /// Directory to load for `entry`: its linked `local_path` for linked
    /// entries, otherwise the installed `<scope_root>/<name>/<version>` path.
    pub fn installed_dir_for(&self, entry: &LockedPackage, scope_root: &Path) -> PathBuf {
        entry.effective_dir(scope_root)
    }
}

fn check_expected_name(
    name_or_path: &str,
    manifest_name: &str,
    path: &Path,
    canonical: &Path,
) -> PackageResult<()> {
    let expected = name_or_path.trim();
    if expected.is_empty() || expected == manifest_name {
        return Ok(());
    }
    let candidate = expected.strip_prefix("local:").unwrap_or(expected);
    let expected_path = Path::new(candidate);
    let same_path =
        expected_path == path || fs::canonicalize(expected_path).ok().as_deref() == Some(canonical);
    if same_path {
        return Ok(());
    }
    Err(invalid_request(format!(
        "expected package `{expected}`, local directory contains `{manifest_name}`"
    )))
}
