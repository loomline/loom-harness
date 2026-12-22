//! Rollback to the bounded previous package generation.
//!
//! Installing or updating records at most one replaced generation in the
//! lockfile and keeps that generation's directory installed. Rollback verifies
//! the previous directory digest and manifest facts (identity, declared
//! capabilities, dependencies), restores the previous entry including
//! dependencies and provenance, and swaps the replaced current generation into
//! `previous`, so a second rollback toggles between the two generations.
//! Restoring an already-pinned generation needs no new capability consent.

use crate::digest::package_tree_digest;
use crate::error::{PackageResult, config_error, not_found};
use crate::lockfile::{LockedPackage, PackageGeneration};
use crate::manager::{PackageManager, normalized_dependencies, with_scope_lock};
use crate::package::validate_package;
use crate::policy::granted_capabilities;
use crate::scope::PackageScope;

impl PackageManager {
    /// Rolls back `name` in `scope` to its recorded previous generation and
    /// returns the restored active entry.
    pub fn rollback(&self, scope: PackageScope, name: &str) -> PackageResult<LockedPackage> {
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
            if entry.linked {
                return Err(config_error(format!(
                    "linked package `{name}` cannot be rolled back; unlink it instead"
                )));
            }
            let previous = entry.previous.clone().ok_or_else(|| {
                not_found(format!(
                    "package `{name}` has no previous generation to roll back to"
                ))
            })?;
            let expected = previous.digest.clone().ok_or_else(|| {
                config_error(format!(
                    "previous generation of package `{name}` has no digest"
                ))
            })?;
            let previous_dir = previous.installed_dir(&root, &entry.name);
            let actual = package_tree_digest(&previous_dir).map_err(|error| {
                crate::error::prefix_error(
                    error,
                    &format!(
                        "previous generation directory `{}` for package `{name}`",
                        previous_dir.display()
                    ),
                )
            })?;
            if actual != expected {
                return Err(config_error(format!(
                    "digest mismatch for previous generation of package `{name}`: lockfile records {expected}, installed tree is {actual}"
                )));
            }
            let restored_generation = *previous;
            let validated = validate_package(
                &previous_dir,
                &self.config.host_capabilities,
                self.validator(),
            )
            .map_err(|error| {
                crate::error::prefix_error(
                    error,
                    &format!(
                        "previous generation of package `{name}` at `{}`",
                        previous_dir.display()
                    ),
                )
            })?;
            let manifest = &validated.manifest;
            if manifest.name != entry.name || manifest.version != restored_generation.version {
                return Err(config_error(format!(
                    "manifest identity mismatch for previous generation of package `{}`: lockfile records `{} {}`, installed tree declares `{} {}`",
                    entry.name,
                    entry.name,
                    restored_generation.version,
                    manifest.name,
                    manifest.version
                )));
            }
            let installed_capabilities = granted_capabilities(&validated.grant);
            if installed_capabilities != restored_generation.capabilities {
                return Err(config_error(format!(
                    "capability mismatch for previous generation of package `{name}`: lockfile records {:?}, installed manifest grants {:?}",
                    restored_generation.capabilities, installed_capabilities
                )));
            }
            let installed_dependencies = normalized_dependencies(&manifest.depends_on);
            if installed_dependencies != restored_generation.dependencies {
                return Err(config_error(format!(
                    "dependency mismatch for previous generation of package `{name}`: lockfile records {:?}, installed manifest declares {:?}",
                    restored_generation.dependencies, installed_dependencies
                )));
            }
            let current = PackageGeneration::from_locked(&entry);
            let installed_path = restored_generation
                .installed_path
                .clone()
                .unwrap_or_else(|| format!("{}/{}", entry.name, restored_generation.version));
            let restored = LockedPackage {
                name: entry.name.clone(),
                version: restored_generation.version,
                source: restored_generation.source,
                source_origin: restored_generation.source_origin,
                resolved: restored_generation.resolved,
                capabilities: installed_capabilities,
                installed_path: Some(installed_path),
                digest: Some(expected),
                dependencies: installed_dependencies,
                linked: false,
                local_path: None,
                provenance: restored_generation.provenance,
                previous: Some(Box::new(current)),
            };
            let mut projected = lockfile.clone();
            projected.upsert(restored.clone());
            self.validate_dependencies_across_scopes(scope, &projected)?;
            projected.save(&lockfile_path)?;
            Ok(restored)
        })
    }
}
