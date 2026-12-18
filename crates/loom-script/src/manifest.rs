//! Extension package discovery and manifest validation.
//!
//! Packages are immediate subdirectories of an extension directory containing a
//! `manifest.toml`; loose top-level `*.lua` files are user-trusted single-file
//! extensions whose synthesized manifest name sanitizes disallowed filename
//! characters to `_`. Validation uses `loom_ext` manifest parsing, API-version range
//! checks, and fail-closed capability checks. Invalid entries and unsatisfied
//! requirements become load errors instead of failing the whole load.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use loom_ext::{
    CapabilityGrant, EXTENSION_API_VERSION, ExtensionManifest, HostCapabilities,
    parse_manifest_toml,
};

use crate::ExtensionError;
use crate::host::extension_dirs_with_trust;

pub(crate) struct PlannedExtension {
    pub(crate) id: String,
    pub(crate) manifest: ExtensionManifest,
    pub(crate) entry_path: PathBuf,
    pub(crate) source: String,
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum LoadPlanItem {
    Extension(PlannedExtension),
    Error(ExtensionError),
}

fn manifest_error(source: &Path, message: impl Into<String>) -> ExtensionError {
    ExtensionError {
        source: source.to_string_lossy().into_owned(),
        message: message.into(),
    }
}

fn unique_id(base: String, source: &Path, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut candidate = format!("{}@{}", base, source.display());
    let mut suffix = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!("{}@{}#{suffix}", base, source.display());
        suffix += 1;
    }
    candidate
}

fn resolve_entry_path(package_dir: &Path, entry: &str) -> Result<PathBuf, String> {
    if entry.is_empty() {
        return Err("invalid entry path: entry must not be empty".to_string());
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        return Err(format!("invalid entry path: `{entry}` must be relative"));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "invalid entry path: `{entry}` must not contain `..`"
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid entry path: `{entry}` must be relative"));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(format!(
            "invalid entry path: `{entry}` does not name a file"
        ));
    }
    let resolved = package_dir.join(&relative);
    if !resolved.starts_with(package_dir) {
        return Err(format!(
            "invalid entry path: `{entry}` escapes the package directory"
        ));
    }
    Ok(resolved)
}

fn load_package(
    package_dir: &Path,
    host_capabilities: &HostCapabilities,
) -> Result<PlannedExtension, ExtensionError> {
    let dir_meta = std::fs::symlink_metadata(package_dir).map_err(|e| {
        manifest_error(
            package_dir,
            format!("failed to read package directory: {e}"),
        )
    })?;
    if dir_meta.file_type().is_symlink() {
        return Err(manifest_error(
            package_dir,
            "invalid package directory: must not be a symbolic link",
        ));
    }
    if !dir_meta.is_dir() {
        return Err(manifest_error(
            package_dir,
            "invalid package directory: not a directory",
        ));
    }
    let manifest_path = package_dir.join("manifest.toml");
    let manifest_meta = std::fs::symlink_metadata(&manifest_path)
        .map_err(|e| manifest_error(&manifest_path, format!("failed to read manifest: {e}")))?;
    if manifest_meta.file_type().is_symlink() {
        return Err(manifest_error(
            &manifest_path,
            "invalid manifest: manifest.toml must not be a symbolic link",
        ));
    }
    if !manifest_meta.is_file() {
        return Err(manifest_error(
            &manifest_path,
            "failed to read manifest: manifest.toml is not a regular file",
        ));
    }
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| manifest_error(&manifest_path, format!("failed to read manifest: {e}")))?;
    let manifest =
        parse_manifest_toml(&text).map_err(|e| manifest_error(&manifest_path, e.message))?;
    manifest
        .check_api_version(EXTENSION_API_VERSION)
        .map_err(|e| manifest_error(&manifest_path, e.message))?;
    CapabilityGrant::from_requirements(
        manifest.requires.iter().map(String::as_str),
        host_capabilities,
    )
    .map_err(|e| manifest_error(&manifest_path, e.message))?;

    let entry_path = resolve_entry_path(package_dir, &manifest.entry)
        .map_err(|message| manifest_error(&manifest_path, message))?;
    let meta = std::fs::symlink_metadata(&entry_path).map_err(|_| {
        manifest_error(
            &entry_path,
            format!("missing entry script: {}", entry_path.display()),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(manifest_error(
            &manifest_path,
            format!(
                "invalid entry path: `{}` must not be a symbolic link",
                manifest.entry
            ),
        ));
    }
    if !meta.is_file() {
        return Err(manifest_error(
            &entry_path,
            format!("missing entry script: {}", entry_path.display()),
        ));
    }
    if let Some(expected) = &manifest.sha256 {
        let actual = sha256_file_hex(&entry_path)
            .map_err(|message| manifest_error(&manifest_path, message))?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(manifest_error(
                &manifest_path,
                format!(
                    "package `{}` entry `{}` sha256 mismatch: manifest declares {}, computed {actual}",
                    manifest.name,
                    manifest.entry,
                    expected.to_ascii_lowercase()
                ),
            ));
        }
    }
    let canonical_package = std::fs::canonicalize(package_dir)
        .map_err(|e| manifest_error(&manifest_path, format!("invalid package dir: {e}")))?;
    let canonical_entry = std::fs::canonicalize(&entry_path)
        .map_err(|e| manifest_error(&entry_path, format!("failed to resolve entry path: {e}")))?;
    if !canonical_entry.starts_with(&canonical_package) {
        return Err(manifest_error(
            &manifest_path,
            format!(
                "invalid entry path: `{}` escapes the package directory",
                manifest.entry
            ),
        ));
    }
    let source = entry_path.to_string_lossy().into_owned();
    Ok(PlannedExtension {
        id: manifest.name.clone(),
        manifest,
        entry_path,
        source,
    })
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("failed to read entry script `{}`: {error}", path.display()))?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            format!("failed to read entry script `{}`: {error}", path.display())
        })?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    let digest = context.finish();
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in digest.as_ref() {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn loose_script_name(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("script");
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "script".to_string()
    } else {
        sanitized
    }
}

fn loose_script(
    path: &Path,
    host_capabilities: &HostCapabilities,
) -> Result<PlannedExtension, ExtensionError> {
    let name = loose_script_name(path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("script.lua");
    // Loose scripts are user-trusted: they receive every capability the host
    // supports without writing a manifest.
    let manifest = ExtensionManifest {
        name: name.clone(),
        version: "0.0.0".to_string(),
        api_version: Some(EXTENSION_API_VERSION.to_string()),
        entry: file_name.to_string(),
        requires: host_capabilities.tokens().as_slice().to_vec(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        config_schema: None,
    };
    manifest
        .validate()
        .map_err(|e| manifest_error(path, e.message))?;
    manifest
        .check_api_version(EXTENSION_API_VERSION)
        .map_err(|e| manifest_error(path, e.message))?;
    Ok(PlannedExtension {
        id: name,
        manifest,
        entry_path: path.to_path_buf(),
        source: path.to_string_lossy().into_owned(),
    })
}

/// Builds the ordered load plan: per extension directory, top-level `*.lua`
/// files first (sorted by file name), then packages (sorted by directory name).
/// Explicit package directories load last in the order given, so installed
/// packages override loose scripts and project packages override user packages.
pub(crate) fn discover(
    workspace: &Path,
    config_dir: Option<&Path>,
    package_dirs: &[PathBuf],
    host_capabilities: &HostCapabilities,
    workspace_trusted: bool,
) -> Vec<LoadPlanItem> {
    let mut plan = Vec::new();
    let mut used_ids = HashSet::new();
    for dir in extension_dirs_with_trust(workspace, config_dir, workspace_trusted) {
        // Discovery and fingerprinting must agree: a symlinked root is never
        // followed, so edits behind it cannot silently reload code.
        let Ok(root_meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if root_meta.file_type().is_symlink() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut scripts = Vec::new();
        let mut packages = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = path.file_name().and_then(|name| name.to_str());
            if meta.is_file() && name.is_some_and(|name| name.ends_with(".lua")) {
                scripts.push(path);
            } else if meta.is_dir() && path.join("manifest.toml").is_file() {
                packages.push(path);
            }
        }
        scripts.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for path in scripts {
            match loose_script(&path, host_capabilities) {
                Ok(mut planned) => {
                    planned.id = unique_id(std::mem::take(&mut planned.id), &path, &mut used_ids);
                    plan.push(LoadPlanItem::Extension(planned));
                }
                Err(error) => plan.push(LoadPlanItem::Error(error)),
            }
        }
        packages.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for package_dir in packages {
            match load_package(&package_dir, host_capabilities) {
                Ok(mut planned) => {
                    planned.id =
                        unique_id(std::mem::take(&mut planned.id), &package_dir, &mut used_ids);
                    plan.push(LoadPlanItem::Extension(planned));
                }
                Err(error) => plan.push(LoadPlanItem::Error(error)),
            }
        }
    }
    for package_dir in package_dirs {
        match load_package(package_dir, host_capabilities) {
            Ok(mut planned) => {
                planned.id = unique_id(std::mem::take(&mut planned.id), package_dir, &mut used_ids);
                plan.push(LoadPlanItem::Extension(planned));
            }
            Err(error) => plan.push(LoadPlanItem::Error(error)),
        }
    }
    plan
}

fn collect_fingerprint_files(dir: &Path, out: &mut Vec<PathBuf>, visited: &mut HashSet<PathBuf>) {
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Never follow links while walking; a directory link could escape
            // the extension root or form a cycle.
            continue;
        }
        if meta.is_dir() {
            collect_fingerprint_files(&path, out, visited);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

/// Every regular file under the script and explicit package directories,
/// sorted by path per directory, so script, manifest, and resource edits
/// trigger reloads. Symbolic links are never followed, including roots.
pub(crate) fn fingerprint_files(
    workspace: &Path,
    config_dir: Option<&Path>,
    package_dirs: &[PathBuf],
    workspace_trusted: bool,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let roots = extension_dirs_with_trust(workspace, config_dir, workspace_trusted)
        .into_iter()
        .chain(package_dirs.iter().cloned());
    for dir in roots {
        if let Ok(meta) = std::fs::symlink_metadata(&dir)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        let mut in_dir = Vec::new();
        let mut visited = HashSet::new();
        collect_fingerprint_files(&dir, &mut in_dir, &mut visited);
        in_dir.sort();
        files.extend(in_dir);
    }
    files
}
