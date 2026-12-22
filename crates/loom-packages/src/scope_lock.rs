//! Per-scope cross-process locking and consent-baseline discovery helpers.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use loom_ext::abi::HostCapabilities;
use semver::Version;

use crate::digest::package_tree_digest;
use crate::error::{PackageResult, invalid_request, io_error};
use crate::lockfile::LockedPackage;
use crate::manager::normalized_dependencies;
use crate::package::{
    PackageValidator, parse_package_manifest, read_regular_file_to_string, validate_package,
};
use crate::policy::granted_capabilities;
use crate::source::SourceOrigin;

const SCOPE_FLOCK_NAME: &str = ".packages.lock.flock";

/// Detects an existing installed version when the lockfile has no entry for
/// `name`, so overwriting or upgrading it still requires consent for added
/// capabilities. Unreadable installs fail closed to an empty grant while
/// recovering declared dependencies when `manifest.toml` is readable.
pub(crate) fn installed_previous_package(
    root: &Path,
    name: &str,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
) -> Option<LockedPackage> {
    let name_dir = root.join(name);
    let meta = fs::symlink_metadata(&name_dir).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let mut versions: Vec<String> = fs::read_dir(&name_dir)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_dir() && !kind.is_symlink())
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| !name.starts_with(".backup-") && !name.starts_with(".staging-"))
        .collect();
    versions.sort();
    let mut best: Option<(Version, String)> = None;
    let mut fallback: Option<String> = None;
    for version in versions {
        if let Ok(parsed) = Version::parse(&version) {
            if best
                .as_ref()
                .is_none_or(|(best_version, _)| parsed > *best_version)
            {
                best = Some((parsed, version));
            }
        } else {
            // Sorted ascending, so the last non-semver name is the
            // deterministic fallback independent of filesystem order.
            fallback = Some(version);
        }
    }
    let version = best.map(|(_, version)| version).or(fallback)?;
    let installed_dir = name_dir.join(&version);
    let (capabilities, dependencies) = match validate_package(&installed_dir, host, validator) {
        Ok(existing) => (
            granted_capabilities(&existing.grant),
            normalized_dependencies(&existing.manifest.depends_on),
        ),
        Err(_) => {
            // Broken/unreadable installs fail closed to an empty capability
            // grant while still recovering declared dependencies when readable.
            let deps = read_regular_file_to_string(
                &installed_dir.join("manifest.toml"),
                "read manifest.toml",
            )
            .ok()
            .and_then(|source| parse_package_manifest(&source).ok())
            .map(|manifest| normalized_dependencies(&manifest.depends_on))
            .unwrap_or_default();
            (Vec::new(), deps)
        }
    };
    let digest = package_tree_digest(&installed_dir).ok();
    Some(LockedPackage {
        name: name.to_string(),
        version: version.clone(),
        source: format!("local:{}", installed_dir.display()),
        source_origin: Some(SourceOrigin::LocalPath),
        resolved: crate::source::ResolvedSource::default(),
        capabilities,
        installed_path: Some(format!("{name}/{version}")),
        digest,
        dependencies,
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    })
}

/// Capabilities considered already granted before this install. Non-linked
/// entries re-validate their immutable digest-protected tree so an edited
/// lockfile cannot widen the baseline; linked entries use the recorded
/// lockfile capabilities so in-place edits cannot silently self-approve.
pub(crate) fn installed_consent_baseline(
    root: &Path,
    name: &str,
    locked_entry: &Option<LockedPackage>,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
) -> Option<Vec<String>> {
    match locked_entry {
        Some(entry) if entry.linked => Some(entry.capabilities.clone()),
        Some(entry) => {
            let installed_dir = entry.effective_dir(root);
            let capabilities = validate_package(&installed_dir, host, validator)
                .map(|existing| granted_capabilities(&existing.grant))
                .unwrap_or_default();
            Some(capabilities)
        }
        None => installed_previous_package(root, name, host, validator).map(|pkg| pkg.capabilities),
    }
}

/// Process-wide per-scope mutation locks, paired with an OS advisory file lock
/// on `<scope_root>/.packages.lock.flock` for cross-process exclusion.
static SCOPE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

pub(crate) fn with_scope_lock<T>(
    scope_root: &Path,
    lockfile_path: &Path,
    create_root: bool,
    f: impl FnOnce() -> PackageResult<T>,
) -> PackageResult<T> {
    let key = crate::fsutil::absolute_path(lockfile_path);
    let lock = SCOPE_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let flock_file = acquire_scope_flock(scope_root, lockfile_path, create_root)?;
    let result = f();
    if let Some(file) = flock_file {
        let _ = file.unlock();
    }
    result
}

fn acquire_scope_flock(
    scope_root: &Path,
    lockfile_path: &Path,
    create_root: bool,
) -> PackageResult<Option<fs::File>> {
    match fs::symlink_metadata(scope_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(invalid_request(format!(
                    "package scope root `{}` must be a plain directory",
                    scope_root.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !create_root && !lockfile_path.exists() {
                return Ok(None);
            }
            fs::create_dir_all(scope_root)
                .map_err(|error| io_error("create package scope root", scope_root, error))?;
        }
        Err(error) => return Err(io_error("inspect package scope root", scope_root, error)),
    }
    let flock_path = scope_root.join(SCOPE_FLOCK_NAME);
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(&flock_path)
        .map_err(|error| io_error("open package scope lock", &flock_path, error))?;
    file.lock()
        .map_err(|error| io_error("lock package scope", &flock_path, error))?;
    Ok(Some(file))
}
