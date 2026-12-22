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

use loom_ext::{
    CapabilityGrant, EXTENSION_API_VERSION, ExtensionManifest, HOST_VERSION, HostCapabilities,
    parse_manifest_toml, validate_config_schema,
};
use loom_subagent::SubagentDefinition;
use serde_json::{Map, Value};

use crate::error::{PackageResult, config_error, invalid_request, io_error, not_found};
use crate::fsutil::sha256_file_hex;

/// Runtime identifier that keeps legacy implicit entry file requirements.
const LEGACY_SCRIPT_RUNTIME: &str = "lua";

/// Optional host-supplied validation run after structural package checks.
///
/// `loom-packages` owns manifest shape, path, digest, capability, and consent
/// policy and forwards any valid runtime identifier to injected validators.
/// Hosts that load a specific runtime (for example Lua in `loom-script` or
/// RPC in `loom-ext-rpc`) inject a validator to reject invalid packages;
/// without one, only structural checks run.
pub trait PackageValidator: Send + Sync {
    fn validate(&self, manifest: &ExtensionManifest, package_dir: &Path) -> PackageResult<()>;
}

impl<T: PackageValidator + ?Sized> PackageValidator for Arc<T> {
    fn validate(&self, manifest: &ExtensionManifest, package_dir: &Path) -> PackageResult<()> {
        (**self).validate(manifest, package_dir)
    }
}

/// Parsed manifest plus runtime-neutral metadata preserved from raw TOML.
#[derive(Debug, Clone)]
pub(crate) struct ParsedManifest {
    pub(crate) manifest: ExtensionManifest,
    pub(crate) runtime_config: Value,
    pub(crate) has_explicit_entry: bool,
}

/// A package tree that passed manifest, entry, checksum, static resource, and
/// capability validation.
#[derive(Debug, Clone)]
pub struct ValidatedPackage {
    pub manifest: ExtensionManifest,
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

/// Parses a package manifest while supporting both `runtime = "<kind>"` plus
/// `[runtime_config]` and `[runtime]` tables with `kind = "<kind>"`.
pub(crate) fn parse_package_manifest(source: &str) -> PackageResult<ParsedManifest> {
    let mut raw: toml::Value = toml::from_str(source).map_err(|error| {
        config_error(format!(
            "invalid extension manifest: failed to parse TOML: {error}"
        ))
    })?;
    let Some(table) = raw.as_table_mut() else {
        return Err(config_error(
            "invalid extension manifest: expected a TOML table",
        ));
    };
    let has_explicit_entry = table.contains_key("entry");
    let mut runtime_config = Value::Object(Map::new());
    let mut normalized_source: Option<String> = None;
    let has_runtime_config = table.contains_key("runtime_config");
    match table.get("runtime").cloned() {
        Some(toml::Value::Table(mut runtime_table)) => {
            if has_runtime_config {
                return Err(config_error(
                    "invalid extension manifest: cannot specify both `[runtime]` table and `runtime_config`",
                ));
            }
            let kind = match runtime_table.remove("kind") {
                Some(toml::Value::String(kind)) => Some(kind),
                Some(_) => {
                    return Err(config_error(
                        "invalid extension manifest: field `runtime.kind` must be a string",
                    ));
                }
                None => None,
            };
            runtime_config =
                serde_json::to_value(toml::Value::Table(runtime_table)).map_err(|error| {
                    config_error(format!(
                        "invalid extension manifest: failed to convert `[runtime]` to JSON: {error}"
                    ))
                })?;
            match kind {
                Some(kind) => {
                    table.insert("runtime".to_string(), toml::Value::String(kind));
                }
                None => {
                    table.remove("runtime");
                }
            }
            normalized_source = Some(toml::to_string(&raw).map_err(|error| {
                config_error(format!(
                    "invalid extension manifest: failed to normalize manifest: {error}"
                ))
            })?);
        }
        Some(toml::Value::String(_)) | None => {
            if let Some(cfg) = table.get("runtime_config") {
                if !cfg.is_table() {
                    return Err(config_error(
                        "invalid extension manifest: field `runtime_config` must be a table",
                    ));
                }
                runtime_config = serde_json::to_value(cfg).map_err(|error| {
                    config_error(format!(
                        "invalid extension manifest: failed to convert `runtime_config` to JSON: {error}"
                    ))
                })?;
            }
        }
        Some(_) => {
            return Err(config_error(
                "invalid extension manifest: field `runtime` must be a string or table",
            ));
        }
    }
    let parse_input = normalized_source.as_deref().unwrap_or(source);
    let manifest = parse_manifest_toml(parse_input)?;
    if let Some(runtime) = manifest.runtime.as_deref() {
        validate_runtime_identifier(&manifest.name, runtime)?;
    }
    Ok(ParsedManifest {
        manifest,
        runtime_config,
        has_explicit_entry,
    })
}

fn validate_runtime_identifier(package: &str, runtime: &str) -> PackageResult<()> {
    if runtime.is_empty()
        || !runtime
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(config_error(format!(
            "package `{package}` uses invalid runtime identifier `{runtime}`"
        )));
    }
    Ok(())
}

pub(crate) fn validate_package(
    root: &Path,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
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
    walk_package(root, root)?;
    let source = read_regular_file_to_string(&manifest_path, "read manifest.toml")?;
    let parsed = parse_package_manifest(&source)?;
    let manifest = parsed.manifest;
    manifest.check_api_version(EXTENSION_API_VERSION)?;
    manifest.check_host_compatibility(HOST_VERSION)?;
    let is_non_lua_runtime = manifest
        .runtime
        .as_deref()
        .is_some_and(|runtime| runtime != LEGACY_SCRIPT_RUNTIME);
    let requires_entry = !is_non_lua_runtime || parsed.has_explicit_entry;
    let entry_path = root.join(&manifest.entry);
    if requires_entry {
        require_regular_file(
            root,
            &entry_path,
            "entry file",
            &manifest.name,
            &manifest.entry,
        )?;
    }
    if let Some(validator) = validator {
        validator.validate(&manifest, root)?;
    }
    if let Some(expected) = &manifest.sha256 {
        if !requires_entry {
            return Err(config_error(format!(
                "package `{}` declares sha256 without an explicit entry file",
                manifest.name
            )));
        }
        let expected = expected.to_ascii_lowercase();
        let actual = sha256_file_hex(&entry_path)?;
        if actual != expected {
            return Err(config_error(format!(
                "package `{}` entry `{}` sha256 mismatch: manifest declares {expected}, computed {actual}",
                manifest.name, manifest.entry
            )));
        }
    }
    validate_config_schema_file(root, &manifest)?;
    validate_declared_resources(root, &manifest)?;
    let grant = CapabilityGrant::from_manifest(&manifest, host)?;
    Ok(ValidatedPackage { manifest, grant })
}

fn validate_config_schema_file(root: &Path, manifest: &ExtensionManifest) -> PackageResult<()> {
    let Some(relative) = &manifest.config_schema else {
        return Ok(());
    };
    let path = root.join(relative);
    require_regular_file(root, &path, "config schema", &manifest.name, relative)?;
    let source =
        fs::read_to_string(&path).map_err(|error| io_error("read config schema", &path, error))?;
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

fn validate_declared_resources(root: &Path, manifest: &ExtensionManifest) -> PackageResult<()> {
    for relative in &manifest.skills {
        let path = root.join(relative);
        let meta = symlink_metadata_checked(root, &path, "skill", &manifest.name, relative)?;
        if meta.is_dir() {
            let skill_file = path.join("SKILL.md");
            require_regular_file(
                root,
                &skill_file,
                "skill",
                &manifest.name,
                &format!("{relative}/SKILL.md"),
            )?;
        } else if meta.is_file() {
            require_markdown(&path, "skill", &manifest.name, relative)?;
        } else {
            return Err(invalid_request(format!(
                "package `{}` skill `{relative}` must be a directory or markdown file",
                manifest.name
            )));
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
/// executing package code. The file must be a `.json` object or `.toml` table
/// matching [`SubagentDefinition`] and pass structural definition validation.
pub fn parse_subagent_definition(path: &Path) -> PackageResult<SubagentDefinition> {
    let source = fs::read_to_string(path)
        .map_err(|error| io_error("read subagent definition", path, error))?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    match extension.as_deref() {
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
            "subagent definition must be a .json or .toml file",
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

fn walk_package(root: &Path, directory: &Path) -> PackageResult<()> {
    let entries = fs::read_dir(directory)
        .map_err(|error| io_error("read package directory", directory, error))?;
    for entry in entries {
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
            walk_package(root, &path)?;
        } else if !meta.is_file() {
            return Err(invalid_request(format!(
                "package contains an unsupported file type at `{}`",
                relative.display()
            )));
        }
    }
    Ok(())
}
