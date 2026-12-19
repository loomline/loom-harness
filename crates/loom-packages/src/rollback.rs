//! Rollback to the bounded previous package generation.
//!
//! Installing or updating records at most one replaced generation in the
//! lockfile and keeps that generation's directory installed. Rollback verifies
//! the previous directory digest, restores the previous entry, and swaps the
//! replaced current generation into `previous`, so a second rollback toggles
//! between the two generations. Restoring an already-pinned generation needs
//! no new capability consent.

use crate::digest::package_tree_digest;
use crate::error::{PackageResult, config_error, not_found};
use crate::lockfile::{LockedPackage, Lockfile, PackageGeneration};
use crate::manager::{PackageManager, with_scope_lock};
use crate::scope::PackageScope;

impl PackageManager {
    /// Rolls back `name` in `scope` to its recorded previous generation and
    /// returns the restored active entry.
    pub fn rollback(&self, scope: PackageScope, name: &str) -> PackageResult<LockedPackage> {
        self.ensure_scope(scope)?;
        let root = self.root_path(scope).to_path_buf();
        let lockfile_path = self.lockfile_path(scope).to_path_buf();
        with_scope_lock(&lockfile_path, || {
            let mut lockfile = Lockfile::load(&lockfile_path)?;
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
            let current = PackageGeneration::from_locked(&entry);
            let mut restored_generation = *previous;
            let installed_path = restored_generation
                .installed_path
                .take()
                .unwrap_or_else(|| format!("{}/{}", entry.name, restored_generation.version));
            let restored = LockedPackage {
                name: entry.name.clone(),
                version: restored_generation.version,
                source: restored_generation.source,
                resolved: restored_generation.resolved,
                capabilities: restored_generation.capabilities,
                installed_path: Some(installed_path),
                digest: Some(expected),
                dependencies: Vec::new(),
                linked: false,
                local_path: None,
                provenance: None,
                previous: Some(Box::new(current)),
            };
            lockfile.upsert(restored.clone());
            lockfile.save(&lockfile_path)?;
            Ok(restored)
        })
    }
}
