//! Static validation for package trees.
//!
//! Validates manifest shape, host/API compatibility, the declared runtime,
//! entry file path, checksum, config schema, bundled resource paths, and
//! subagent definition files without executing package code. Unknown runtimes
//! are refused before delegating language-specific entry validation to an
//! optionally injected [`PackageValidator`]. All checks fail closed.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, CapabilityGrant, HOST_VERSION, HostCapabilities,
    parse_abi_manifest_toml, validate_config_schema,
};
use loom_subagent::{
    DiagnosticSeverity, ParseOptions, SubagentDefinition, parse_subagent_markdown,
};
use serde_json::Value;

use crate::error::{PackageResult, config_error, invalid_request, io_error, not_found};
use crate::fsutil::sha256_file_hex;

/// Optional host-supplied validation run after structural package checks.
///
/// `loom-packages` owns manifest shape, path, digest, capability, and consent
/// policy and forwards any valid runtime identifier to injected validators.
/// Hosts that load a specific runtime (for example Lua in `loom-script` or
/// RPC in `loom-ext-rpc`) inject a validator to reject invalid packages;
/// without one, only structural checks run.
pub trait PackageValidator: Send + Sync {
    fn validate(&self, manifest: &AbiManifest, package_dir: &Path) -> PackageResult<()>;
}

impl<T: PackageValidator + ?Sized> PackageValidator for Arc<T> {
    fn validate(&self, manifest: &AbiManifest, package_dir: &Path) -> PackageResult<()> {
        (**self).validate(manifest, package_dir)
    }
}

/// Options controlling static package validation checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackageValidationOptions {
    /// Whether declared `manifest.skills` paths are stat'd and validated on disk.
    /// Set to `false` when skills are disabled so package validation performs
    /// zero skill filesystem I/O.
    pub check_skills: bool,
}

impl Default for PackageValidationOptions {
    fn default() -> Self {
        Self { check_skills: true }
    }
}

impl PackageValidationOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_check_skills(mut self, check_skills: bool) -> Self {
        self.check_skills = check_skills;
        self
    }
}

/// Returns whether a package tree is a pure declarative resource package with
/// no executable extension entry.
///
/// A package is classified as resource-only when:
/// - `manifest.runtime`, `manifest.entry`, and `manifest.sha256` are omitted,
/// - `manifest.runtime_config` is empty,
/// - `manifest.workflows` is empty,
/// - at least one declarative resource (`skills`, `prompts`, `themes`, or
///   `subagents`) is declared, and
/// - `package_dir` does not contain a top-level `.lua` script file (preserving
///   compatibility with legacy script packages that omit `runtime`/`entry`).
pub fn is_resource_only_package(manifest: &AbiManifest, package_dir: &Path) -> bool {
    let has_runtime_config = !manifest
        .runtime_config
        .as_object()
        .is_none_or(|map| map.is_empty());
    if manifest.runtime.is_some()
        || manifest.entry.is_some()
        || manifest.sha256.is_some()
        || has_runtime_config
        || !manifest.workflows.is_empty()
        || (manifest.skills.is_empty()
            && manifest.prompts.is_empty()
            && manifest.themes.is_empty()
            && manifest.subagents.is_empty())
    {
        return false;
    }
    !has_top_level_script_file(package_dir)
}

fn has_top_level_script_file(package_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(package_dir) else {
        // Fail closed on unreadable package directories so callers do not
        // silently skip broken directories as resource-only.
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let path = entry.path();
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
        {
            return true;
        }
    }
    false
}

/// A package tree that passed manifest, entry, checksum, static resource, and
/// capability validation.
#[derive(Debug, Clone)]
pub struct ValidatedPackage {
    pub manifest: AbiManifest,
    pub grant: CapabilityGrant,
}

pub(crate) fn read_regular_file_to_string(path: &Path, context: &str) -> PackageResult<String> {
    let meta = fs::symlink_metadata(path).map_err(|error| io_error(context, path, error))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(invalid_request(format!(
            "package file `{}` must be a regular file",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .map_err(|error| io_error(context, path, error))?;
    if !file
        .metadata()
        .map_err(|error| io_error(context, path, error))?
        .is_file()
    {
        return Err(invalid_request(format!(
            "package file `{}` must be a regular file",
            path.display()
        )));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|error| io_error(context, path, error))?;
    Ok(content)
}

/// Parses a package manifest using the pure ABI manifest parser.
pub(crate) fn parse_package_manifest(source: &str) -> PackageResult<AbiManifest> {
    Ok(parse_abi_manifest_toml(source)?)
}

pub(crate) fn validate_package(
    root: &Path,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
) -> PackageResult<ValidatedPackage> {
    validate_package_with_options(root, host, validator, PackageValidationOptions::default())
}

pub(crate) fn validate_package_with_options(
    root: &Path,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
    options: PackageValidationOptions,
) -> PackageResult<ValidatedPackage> {
    let root_meta = fs::symlink_metadata(root)
        .map_err(|error| io_error("inspect package root", root, error))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(invalid_request(format!(
            "package root `{}` must be a plain directory",
            root.display()
        )));
    }
    let manifest_path = root.join("manifest.toml");
    let manifest_meta = match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_found(format!(
                "package at `{}` is missing manifest.toml at its root",
                root.display()
            )));
        }
        Err(error) => return Err(io_error("inspect manifest.toml", &manifest_path, error)),
    };
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() {
        return Err(invalid_request(format!(
            "package manifest `{}` must be a regular file",
            manifest_path.display()
        )));
    }
    let mut entry_count = 0usize;
    walk_package(root, root, 0, &mut entry_count)?;
    let source = read_regular_file_to_string(&manifest_path, "read manifest.toml")?;
    let manifest = parse_package_manifest(&source)?;
    manifest.check_api_version(ABI_API_VERSION)?;
    manifest.check_host_compatibility(HOST_VERSION)?;
    let entry_path = manifest
        .entry
        .as_deref()
        .map(|entry| (entry, root.join(entry)));
    if let Some((entry, ref path)) = entry_path {
        require_regular_file(root, path, "entry file", &manifest.name, entry)?;
    }
    if let Some(validator) = validator {
        validator.validate(&manifest, root)?;
    }
    if let Some(expected) = &manifest.sha256 {
        let Some((entry, ref path)) = entry_path else {
            return Err(config_error(format!(
                "package `{}` declares sha256 without an explicit entry file",
                manifest.name
            )));
        };
        let expected = expected.to_ascii_lowercase();
        let actual = sha256_file_hex(path)?;
        if actual != expected {
            return Err(config_error(format!(
                "package `{}` entry `{entry}` sha256 mismatch: manifest declares {expected}, computed {actual}",
                manifest.name
            )));
        }
    }
    validate_config_schema_file(root, &manifest)?;
    validate_declared_resources_with_options(root, &manifest, options.check_skills)?;
    let _ = CapabilityGrant::from_abi_manifest(&manifest, host)?;
    let mut effective_tokens: Vec<&str> = manifest.requires.iter().map(String::as_str).collect();
    for cap in &manifest.optional_requires {
        loom_ext::abi::validate_capability_token(cap)?;
        if host.supports(cap) {
            effective_tokens.push(cap.as_str());
        }
    }
    let grant = CapabilityGrant::from_requirements(effective_tokens, host)?;
    Ok(ValidatedPackage { manifest, grant })
}

fn validate_config_schema_file(root: &Path, manifest: &AbiManifest) -> PackageResult<()> {
    if let Some(inline) = &manifest.config_schema {
        validate_config_schema(inline).map_err(|error| {
            config_error(format!(
                "package `{}` inline config schema is invalid: {}",
                manifest.name, error.message
            ))
        })?;
    }
    let Some(relative) = &manifest.config_schema_path else {
        return Ok(());
    };
    let path = root.join(relative);
    require_regular_file(root, &path, "config schema", &manifest.name, relative)?;
    let source = read_regular_file_to_string(&path, "read config schema")?;
    let schema: Value = serde_json::from_str(&source).map_err(|error| {
        config_error(format!(
            "package `{}` config schema `{relative}` is not valid JSON: {error}",
            manifest.name
        ))
    })?;
    validate_config_schema(&schema).map_err(|error| {
        config_error(format!(
            "package `{}` config schema `{relative}` is invalid: {}",
            manifest.name, error.message
        ))
    })
}

/// Validates all manifest-declared resource paths (skills, prompts, themes,
/// subagents, and workflows) under `root`.
pub fn validate_declared_resources(root: &Path, manifest: &AbiManifest) -> PackageResult<()> {
    validate_declared_resources_with_options(root, manifest, true)
}

/// Validates manifest-declared resource paths under `root`. When `check_skills`
/// is `false`, `manifest.skills` is skipped entirely without touching disk.
pub fn validate_declared_resources_with_options(
    root: &Path,
    manifest: &AbiManifest,
    check_skills: bool,
) -> PackageResult<()> {
    if check_skills {
        for relative in &manifest.skills {
            let path = root.join(relative);
            let meta = symlink_metadata_checked(root, &path, "skill", &manifest.name, relative)?;
            if meta.is_dir() {
                let skill_file = path.join("SKILL.md");
                match fs::symlink_metadata(&skill_file) {
                    Ok(_) => {
                        require_regular_file(
                            root,
                            &skill_file,
                            "skill",
                            &manifest.name,
                            &format!("{relative}/SKILL.md"),
                        )?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        validate_skill_root(root, &path, &manifest.name, relative)?;
                    }
                    Err(error) => {
                        return Err(io_error("inspect declared resource", &skill_file, error));
                    }
                }
            } else if meta.is_file() {
                require_markdown(&path, "skill", &manifest.name, relative)?;
            } else {
                return Err(invalid_request(format!(
                    "package `{}` skill `{relative}` must be a directory or markdown file",
                    manifest.name
                )));
            }
        }
    }
    for relative in &manifest.prompts {
        let path = root.join(relative);
        require_regular_file(root, &path, "prompt", &manifest.name, relative)?;
        require_markdown(&path, "prompt", &manifest.name, relative)?;
    }
    for relative in &manifest.themes {
        let path = root.join(relative);
        require_regular_file(root, &path, "theme", &manifest.name, relative)?;
        require_extension(&path, "theme", &manifest.name, relative, &["json", "toml"])?;
    }
    for relative in &manifest.subagents {
        let path = root.join(relative);
        require_regular_file(root, &path, "subagent definition", &manifest.name, relative)?;
        validate_subagent_definition(&path, &manifest.name, relative)?;
    }
    for relative in &manifest.workflows {
        let path = root.join(relative);
        require_regular_file(root, &path, "workflow", &manifest.name, relative)?;
        require_extension(
            &path,
            "workflow",
            &manifest.name,
            relative,
            &["lua", "json"],
        )?;
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            let source = read_regular_file_to_string(&path, "workflow")?;
            serde_json::from_str::<serde_json::Value>(&source).map_err(|error| {
                config_error(format!(
                    "package `{}` workflow `{relative}` is invalid JSON: {error}",
                    manifest.name
                ))
            })?;
        }
    }
    Ok(())
}

fn validate_skill_root(
    root: &Path,
    dir: &Path,
    package: &str,
    relative: &str,
) -> PackageResult<()> {
    let canonical_root =
        fs::canonicalize(root).map_err(|error| io_error("resolve package root", root, error))?;
    let canonical_dir =
        fs::canonicalize(dir).map_err(|error| io_error("resolve skill root", dir, error))?;
    if !canonical_dir.starts_with(&canonical_root) {
        return Err(invalid_request(format!(
            "package `{package}` skill root `{relative}` escapes the package directory"
        )));
    }
    let read_dir =
        fs::read_dir(dir).map_err(|error| io_error("read skill root directory", dir, error))?;
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry =
            entry.map_err(|error| io_error("read skill root directory entry", dir, error))?;
        entries.push((entry.file_name(), entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut valid_skills = 0usize;
    for (name, entry_path) in entries {
        if name
            .to_str()
            .is_some_and(|text| text.starts_with('.') || text.starts_with('_'))
        {
            continue;
        }
        let meta = fs::symlink_metadata(&entry_path)
            .map_err(|error| io_error("inspect skill root entry", &entry_path, error))?;
        let entry_rel = format!("{relative}/{}", name.to_string_lossy());
        if meta.file_type().is_symlink() {
            return Err(invalid_request(format!(
                "package `{package}` skill `{entry_rel}` must not be a symbolic link"
            )));
        }
        if !meta.is_dir() {
            continue;
        }
        let skill_file = entry_path.join("SKILL.md");
        match fs::symlink_metadata(&skill_file) {
            Ok(_) => {
                require_regular_file(
                    root,
                    &skill_file,
                    "skill",
                    package,
                    &format!("{entry_rel}/SKILL.md"),
                )?;
                valid_skills += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error("inspect declared resource", &skill_file, error)),
        }
    }
    if valid_skills == 0 {
        return Err(invalid_request(format!(
            "package `{package}` skill root `{relative}` contains no valid skills"
        )));
    }
    Ok(())
}

fn validate_subagent_definition(path: &Path, package: &str, relative: &str) -> PackageResult<()> {
    parse_subagent_definition(path)
        .map(|_| ())
        .map_err(|error| {
            crate::error::prefix_error(
                error,
                &format!("package `{package}` subagent definition `{relative}`"),
            )
        })
}

/// Parses and validates one package subagent definition file without
/// executing package code. The file may be a `.md` file with YAML frontmatter,
/// a `.json` object, or a `.toml` table matching [`SubagentDefinition`] and
/// passing structural definition validation.
pub fn parse_subagent_definition(path: &Path) -> PackageResult<SubagentDefinition> {
    let source = read_regular_file_to_string(path, "read subagent definition")?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("md") => {
            let fallback_name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| {
                    if stem.eq_ignore_ascii_case("agent") {
                        path.parent()
                            .and_then(|parent| parent.file_name())
                            .and_then(|name| name.to_str())
                    } else {
                        Some(stem)
                    }
                });
            let parsed = parse_subagent_markdown(
                &source,
                Some(path),
                fallback_name,
                &ParseOptions::default(),
            );
            match parsed.definition {
                Some(definition) => Ok(definition),
                None => {
                    let message = parsed
                        .diagnostics
                        .into_iter()
                        .filter(|diag| diag.severity == DiagnosticSeverity::Error)
                        .map(|diag| diag.message)
                        .collect::<Vec<_>>()
                        .join("; ");
                    Err(config_error(format!(
                        "invalid subagent definition: {message}"
                    )))
                }
            }
        }
        Some("json") => {
            let value: Value = serde_json::from_str(&source).map_err(|error| {
                config_error(format!("subagent definition is not valid JSON: {error}"))
            })?;
            if !value.is_object() {
                return Err(config_error("subagent definition must be a JSON object"));
            }
            let definition: SubagentDefinition = serde_json::from_value(value)
                .map_err(|error| config_error(format!("invalid subagent definition: {error}")))?;
            definition.validate().map_err(|error| {
                config_error(format!("invalid subagent definition: {}", error.message))
            })?;
            Ok(definition)
        }
        Some("toml") => {
            let value: toml::Value = toml::from_str(&source).map_err(|error| {
                config_error(format!("subagent definition is not valid TOML: {error}"))
            })?;
            if !value.is_table() {
                return Err(config_error("subagent definition must be a TOML table"));
            }
            let definition: SubagentDefinition = toml::from_str(&source)
                .map_err(|error| config_error(format!("invalid subagent definition: {error}")))?;
            definition.validate().map_err(|error| {
                config_error(format!("invalid subagent definition: {}", error.message))
            })?;
            Ok(definition)
        }
        _ => Err(config_error(
            "subagent definition must be a .md, .json, or .toml file",
        )),
    }
}

fn symlink_metadata_checked(
    root: &Path,
    path: &PathBuf,
    kind: &str,
    package: &str,
    relative: &str,
) -> PackageResult<fs::Metadata> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_found(format!(
                "package `{package}` {kind} `{relative}` not found"
            )));
        }
        Err(error) => return Err(io_error("inspect declared resource", path, error)),
    };
    if meta.file_type().is_symlink() {
        return Err(invalid_request(format!(
            "package `{package}` {kind} `{relative}` must not be a symbolic link"
        )));
    }
    let _ = root;
    Ok(meta)
}

fn require_regular_file(
    root: &Path,
    path: &Path,
    kind: &str,
    package: &str,
    relative: &str,
) -> PackageResult<()> {
    let meta = symlink_metadata_checked(root, &path.to_path_buf(), kind, package, relative)?;
    if !meta.is_file() {
        return Err(invalid_request(format!(
            "package `{package}` {kind} `{relative}` must be a regular file"
        )));
    }
    let canonical_root =
        fs::canonicalize(root).map_err(|error| io_error("resolve package root", root, error))?;
    let canonical = fs::canonicalize(path)
        .map_err(|error| io_error("resolve declared resource", path, error))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(invalid_request(format!(
            "package `{package}` {kind} `{relative}` escapes the package directory"
        )));
    }
    Ok(())
}

fn require_markdown(path: &Path, kind: &str, package: &str, relative: &str) -> PackageResult<()> {
    require_extension(path, kind, package, relative, &["md"])
}

fn require_extension(
    path: &Path,
    kind: &str,
    package: &str,
    relative: &str,
    allowed: &[&str],
) -> PackageResult<()> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    if !extension
        .as_deref()
        .is_some_and(|extension| allowed.contains(&extension))
    {
        let expected = allowed.join(" or .");
        return Err(invalid_request(format!(
            "package `{package}` {kind} `{relative}` must be a .{expected} file"
        )));
    }
    Ok(())
}

const MAX_PACKAGE_WALK_DEPTH: usize = 32;
const MAX_PACKAGE_WALK_ENTRIES: usize = 4_096;

fn walk_package(
    root: &Path,
    directory: &Path,
    depth: usize,
    entry_count: &mut usize,
) -> PackageResult<()> {
    if depth > MAX_PACKAGE_WALK_DEPTH {
        return Err(invalid_request(format!(
            "package directory depth exceeds maximum of {MAX_PACKAGE_WALK_DEPTH} at `{}`",
            directory.strip_prefix(root).unwrap_or(directory).display()
        )));
    }
    let entries = fs::read_dir(directory)
        .map_err(|error| io_error("read package directory", directory, error))?;
    for entry in entries {
        *entry_count += 1;
        if *entry_count > MAX_PACKAGE_WALK_ENTRIES {
            return Err(invalid_request(format!(
                "package exceeds maximum entry count of {MAX_PACKAGE_WALK_ENTRIES}"
            )));
        }
        let entry =
            entry.map_err(|error| io_error("read package directory entry", directory, error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| io_error("inspect package entry", &path, error))?;
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if meta.file_type().is_symlink() {
            return Err(invalid_request(format!(
                "package contains a symlink at `{}`",
                relative.display()
            )));
        }
        if meta.is_dir() {
            walk_package(root, &path, depth + 1, entry_count)?;
        } else if !meta.is_file() {
            return Err(invalid_request(format!(
                "package contains an unsupported file type at `{}`",
                relative.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_package_rejects_excessive_depth() {
        let dir = tempfile::tempdir().unwrap();
        let mut cursor = dir.path().to_path_buf();
        for i in 0..=(MAX_PACKAGE_WALK_DEPTH + 1) {
            cursor = cursor.join(format!("d{i}"));
        }
        fs::create_dir_all(&cursor).unwrap();
        let mut count = 0;
        let err = walk_package(dir.path(), dir.path(), 0, &mut count).unwrap_err();
        assert!(
            err.to_string().contains("depth exceeds maximum"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn walk_package_rejects_excessive_entry_count() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..=MAX_PACKAGE_WALK_ENTRIES {
            fs::write(dir.path().join(format!("f{i}")), b"").unwrap();
        }
        let mut count = 0;
        let err = walk_package(dir.path(), dir.path(), 0, &mut count).unwrap_err();
        assert!(
            err.to_string().contains("maximum entry count"),
            "unexpected error: {err}"
        );
    }
}
