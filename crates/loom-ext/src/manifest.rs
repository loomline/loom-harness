//! Extension manifest parsing and validation.
//!
//! Manifests are TOML documents parsed from strings; this crate performs no
//! file I/O. Unknown top-level keys are tolerated so manifests written for a
//! newer host still parse on an older one, while malformed types, missing
//! required fields, and invalid values are errors.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::panic::AssertUnwindSafe;

use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::capability::CapabilitySet;

/// Extension API version implemented by this host.
pub const EXTENSION_API_VERSION: u32 = 1;

/// Default entry script path when the manifest omits `entry`.
pub const DEFAULT_ENTRY: &str = "main.lua";

/// Host version reported by this crate for manifest compatibility checks.
pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Publisher-supplied package metadata. Every field is optional and bounded so
/// manifests cannot smuggle unbounded or control-character data into hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
}

impl PackageMetadata {
    pub fn is_empty(&self) -> bool {
        self.homepage.is_none()
            && self.repository.is_none()
            && self.license.is_none()
            && self.changelog.is_none()
    }
}

/// Optional host-version and API compatibility constraints declared by a
/// package. Missing version bounds are unconstrained; `max_api_version` caps
/// the extension API version the package accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCompatibility {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_api_version: Option<String>,
}

/// Declarative metadata for one extension package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    #[serde(default = "default_entry")]
    pub entry: String,
    /// Entry runtime identifier (for example `lua`). Package management stays
    /// language-agnostic and only forwards this to injected validators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub themes: Vec<String>,
    #[serde(default)]
    pub subagents: Vec<String>,
    #[serde(default)]
    pub resource_filters: Vec<String>,
    #[serde(default, skip_serializing_if = "PackageMetadata::is_empty")]
    pub metadata: PackageMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_compat: Option<HostCompatibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
}

fn default_entry() -> String {
    DEFAULT_ENTRY.to_string()
}

#[derive(Deserialize)]
struct RawManifest {
    name: Option<String>,
    version: Option<String>,
    api_version: Option<String>,
    entry: Option<String>,
    runtime: Option<String>,
    #[serde(default)]
    requires: Vec<String>,
    sha256: Option<String>,
    description: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    prompts: Vec<String>,
    #[serde(default)]
    themes: Vec<String>,
    #[serde(default)]
    subagents: Vec<String>,
    #[serde(default)]
    resource_filters: Vec<String>,
    #[serde(default)]
    metadata: PackageMetadata,
    host_compat: Option<HostCompatibility>,
    config_schema: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    order: Option<i64>,
}

fn manifest_error(message: impl Into<String>) -> LoomError {
    LoomError::config(format!("invalid extension manifest: {}", message.into()))
}

/// Parses and validates a TOML manifest string.
pub fn parse_manifest_toml(source: &str) -> Result<ExtensionManifest, LoomError> {
    let raw: RawManifest = toml::from_str(source)
        .map_err(|error| manifest_error(format!("failed to parse TOML: {error}")))?;
    let name = raw
        .name
        .ok_or_else(|| manifest_error("missing required field `name`"))?;
    let version = raw
        .version
        .ok_or_else(|| manifest_error("missing required field `version`"))?;
    let manifest = ExtensionManifest {
        name,
        version,
        api_version: raw.api_version,
        entry: raw.entry.unwrap_or_else(default_entry),
        runtime: raw.runtime,
        requires: raw.requires,
        sha256: raw.sha256,
        description: raw.description,
        skills: raw.skills,
        prompts: raw.prompts,
        themes: raw.themes,
        subagents: raw.subagents,
        resource_filters: raw.resource_filters,
        metadata: raw.metadata,
        host_compat: raw.host_compat,
        config_schema: raw.config_schema,
        depends_on: raw.depends_on,
        order: raw.order,
    };
    manifest.validate()?;
    Ok(manifest)
}

impl ExtensionManifest {
    /// Validates all fields. Parsed manifests are already validated; this is
    /// also called when a manifest is constructed programmatically.
    pub fn validate(&self) -> Result<(), LoomError> {
        validate_name(&self.name)?;
        validate_version(&self.version)?;
        if let Some(api_version) = &self.api_version {
            ApiVersionRange::parse(api_version).map_err(|error| {
                manifest_error(format!("field `api_version`: {}", error.message))
            })?;
        }
        if self.entry.is_empty() {
            return Err(manifest_error("field `entry` must not be empty"));
        }
        validate_relative_path("entry", &self.entry)?;
        if let Some(runtime) = &self.runtime {
            validate_identifier("runtime", runtime)?;
        }
        CapabilitySet::from_tokens(self.requires.iter().map(String::as_str))
            .map_err(|error| manifest_error(format!("field `requires`: {}", error.message)))?;
        let mut seen_dependencies = HashSet::new();
        for dependency in &self.depends_on {
            validate_identifier("depends_on", dependency)?;
            if dependency == &self.name {
                return Err(manifest_error(format!(
                    "field `depends_on` must not contain the extension's own name `{dependency}`"
                )));
            }
            if !seen_dependencies.insert(dependency.as_str()) {
                return Err(manifest_error(format!(
                    "field `depends_on` contains duplicate extension name `{dependency}`"
                )));
            }
        }
        if let Some(sha256) = &self.sha256 {
            validate_sha256(sha256)?;
        }
        validate_relative_path_entries("skills", &self.skills, None)?;
        validate_relative_path_entries("prompts", &self.prompts, None)?;
        validate_relative_path_entries("themes", &self.themes, None)?;
        validate_relative_path_entries(
            "subagents",
            &self.subagents,
            Some(("`.json` or `.toml`", &["json", "toml"])),
        )?;
        let mut seen_filters = HashSet::new();
        for filter in &self.resource_filters {
            validate_resource_filter(filter)?;
            let normalized = filter.trim();
            if !seen_filters.insert(normalized) {
                return Err(manifest_error(format!(
                    "field `resource_filters` contains duplicate rule `{normalized}`"
                )));
            }
        }
        validate_metadata(&self.metadata)?;
        if let Some(host_compat) = &self.host_compat {
            validate_host_compatibility(host_compat)?;
            self.check_host_compatibility(HOST_VERSION)?;
        }
        if let Some(config_schema) = &self.config_schema {
            validate_relative_path("config_schema", config_schema)?;
        }
        Ok(())
    }

    /// Fails closed when this manifest declares host/API compatibility bounds
    /// that exclude `host_version` or the compiled host extension API.
    pub fn check_host_compatibility(&self, host_version: &str) -> Result<(), LoomError> {
        let Some(compat) = &self.host_compat else {
            return Ok(());
        };
        let host = parse_numeric_version(host_version).ok_or_else(|| {
            manifest_error(format!(
                "invalid host version `{host_version}` for compatibility check"
            ))
        })?;
        if let Some(min) = &compat.min_host_version {
            let min_version = parse_numeric_version(min).ok_or_else(|| {
                manifest_error(format!(
                    "field `host_compat.min_host_version` must be MAJOR.MINOR.PATCH, got `{min}`"
                ))
            })?;
            if host < min_version {
                return Err(LoomError::config(format!(
                    "extension `{}` requires host version >= {min}, got {host_version}",
                    self.name
                )));
            }
        }
        if let Some(max) = &compat.max_host_version {
            let max_version = parse_numeric_version(max).ok_or_else(|| {
                manifest_error(format!(
                    "field `host_compat.max_host_version` must be MAJOR.MINOR.PATCH, got `{max}`"
                ))
            })?;
            if host > max_version {
                return Err(LoomError::config(format!(
                    "extension `{}` requires host version <= {max}, got {host_version}",
                    self.name
                )));
            }
        }
        if let Some(max_api) = &compat.max_api_version {
            let max_api = parse_api_number(max_api).ok_or_else(|| {
                manifest_error(format!(
                    "field `host_compat.max_api_version` must be a non-negative integer, got `{max_api}`"
                ))
            })?;
            if EXTENSION_API_VERSION > max_api {
                return Err(LoomError::config(format!(
                    "extension `{}` supports extension API <= {max_api}, host provides {EXTENSION_API_VERSION}",
                    self.name
                )));
            }
        }
        Ok(())
    }

    /// Effective API version range. An omitted `api_version` means exactly the
    /// host API version compiled into this crate.
    pub fn api_version_range(&self) -> Result<ApiVersionRange, LoomError> {
        match &self.api_version {
            Some(range) => ApiVersionRange::parse(range),
            None => Ok(ApiVersionRange::exact(EXTENSION_API_VERSION)),
        }
    }

    /// Fails closed when the manifest's API range does not include `host`.
    pub fn check_api_version(&self, host: u32) -> Result<(), LoomError> {
        let range = self.api_version_range()?;
        if range.is_compatible(host) {
            Ok(())
        } else {
            Err(LoomError::config(format!(
                "extension `{}` requires extension API {range}, host provides {host}",
                self.name
            )))
        }
    }
}

fn validate_relative_path_entries(
    field: &str,
    paths: &[String],
    extension: Option<(&str, &[&str])>,
) -> Result<(), LoomError> {
    let mut seen = HashSet::new();
    for path in paths {
        validate_relative_path(field, path)?;
        if let Some((expected, allowed)) = extension {
            let actual = std::path::Path::new(path)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_lowercase());
            if !actual.as_deref().is_some_and(|ext| allowed.contains(&ext)) {
                return Err(manifest_error(format!(
                    "field `{field}` path `{path}` must end with {expected}"
                )));
            }
        }
        if !seen.insert(path.as_str()) {
            return Err(manifest_error(format!(
                "field `{field}` contains duplicate path `{path}`"
            )));
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), LoomError> {
    validate_identifier("name", name)
}

fn validate_identifier(field: &str, value: &str) -> Result<(), LoomError> {
    if value.is_empty() {
        return Err(manifest_error(format!("field `{field}` must not be empty")));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(manifest_error(format!(
            "field `{field}` `{value}` contains unsupported characters; allowed characters are ASCII letters, digits, `-`, and `_`"
        )));
    }
    Ok(())
}

/// Orders extensions so every `depends_on` target appears before its
/// dependents. Independent extensions are chosen by `(order.unwrap_or(0),
/// manifest name)` for deterministic output; ids are returned as given.
/// Missing dependencies and cycles fail closed with a config error.
pub fn topological_extension_order(
    manifests: &[(String, ExtensionManifest)],
) -> Result<Vec<String>, LoomError> {
    let count = manifests.len();
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    for (index, (id, manifest)) in manifests.iter().enumerate() {
        manifest.validate()?;
        if by_name.insert(manifest.name.as_str(), index).is_some() {
            return Err(LoomError::config(format!(
                "duplicate extension name `{}` in dependency ordering",
                manifest.name
            )));
        }
        if by_id.insert(id.as_str(), index).is_some() {
            return Err(LoomError::config(format!(
                "duplicate extension id `{id}` in dependency ordering"
            )));
        }
    }
    let mut indegree = vec![0usize; count];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (index, (id, manifest)) in manifests.iter().enumerate() {
        let mut seen = HashSet::new();
        for dependency in &manifest.depends_on {
            let target = by_name
                .get(dependency.as_str())
                .or_else(|| by_id.get(dependency.as_str()))
                .copied()
                .ok_or_else(|| {
                    LoomError::config(format!(
                        "extension `{id}` has missing dependency `{dependency}`"
                    ))
                })?;
            if target == index {
                return Err(LoomError::config(format!(
                    "extension `{id}` has a dependency cycle: depends on itself"
                )));
            }
            if seen.insert(target) {
                indegree[index] += 1;
                dependents[target].push(index);
            }
        }
    }
    let sort_key = |index: usize| {
        let (id, manifest) = &manifests[index];
        (
            manifest.order.unwrap_or(0),
            manifest.name.clone(),
            id.clone(),
        )
    };
    let mut ready: Vec<usize> = (0..count).filter(|index| indegree[*index] == 0).collect();
    let mut order = Vec::with_capacity(count);
    while !ready.is_empty() {
        let best = ready
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| sort_key(**left).cmp(&sort_key(**right)))
            .map(|(position, _)| position)
            .expect("ready list is non-empty");
        let current = ready.swap_remove(best);
        order.push(manifests[current].0.clone());
        for &dependent in &dependents[current] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.push(dependent);
            }
        }
    }
    if order.len() != count {
        let remaining: Vec<String> = (0..count)
            .filter(|index| indegree[*index] > 0)
            .map(|index| manifests[index].0.clone())
            .collect();
        return Err(LoomError::config(format!(
            "extension dependency cycle detected involving: {}",
            remaining.join(", ")
        )));
    }
    Ok(order)
}

fn validate_metadata(metadata: &PackageMetadata) -> Result<(), LoomError> {
    for (field, value) in [
        ("homepage", &metadata.homepage),
        ("repository", &metadata.repository),
        ("license", &metadata.license),
        ("changelog", &metadata.changelog),
    ] {
        if let Some(value) = value {
            if value.is_empty() {
                return Err(manifest_error(format!(
                    "field `metadata.{field}` must not be empty"
                )));
            }
            if value.chars().count() > 4096 {
                return Err(manifest_error(format!(
                    "field `metadata.{field}` must be at most 4096 characters"
                )));
            }
            if value.chars().any(char::is_control) {
                return Err(manifest_error(format!(
                    "field `metadata.{field}` must not contain control characters"
                )));
            }
        }
    }
    Ok(())
}

fn parse_numeric_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let parse = |part: &str| {
        let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| part.parse::<u64>().ok()).flatten()
    };
    Some((parse(major)?, parse(minor)?, parse(patch)?))
}

fn parse_api_number(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u32>().ok()
}

fn validate_host_compatibility(compat: &HostCompatibility) -> Result<(), LoomError> {
    let mut min = None;
    if let Some(value) = &compat.min_host_version {
        min = Some(parse_numeric_version(value).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.min_host_version` must be MAJOR.MINOR.PATCH, got `{value}`"
            ))
        })?);
    }
    let mut max = None;
    if let Some(value) = &compat.max_host_version {
        max = Some(parse_numeric_version(value).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.max_host_version` must be MAJOR.MINOR.PATCH, got `{value}`"
            ))
        })?);
    }
    if let (Some(min), Some(max)) = (min, max)
        && min > max
    {
        return Err(manifest_error(format!(
            "field `host_compat` has min_host_version greater than max_host_version: {min:?} > {max:?}"
        )));
    }
    if let Some(value) = &compat.max_api_version
        && parse_api_number(value).is_none()
    {
        return Err(manifest_error(format!(
            "field `host_compat.max_api_version` must be a non-negative integer, got `{value}`"
        )));
    }
    Ok(())
}

fn validate_resource_filter(rule: &str) -> Result<(), LoomError> {
    let invalid = |reason: String| manifest_error(format!("field `resource_filters` {reason}"));
    let line = rule.trim();
    if line.is_empty() {
        return Err(invalid("rule must not be empty".to_string()));
    }
    let mut chars = line.chars();
    let leader = chars.next();
    let rest = chars.as_str().trim();
    match leader {
        Some('!') => validate_filter_pattern(rest)?,
        Some(leader @ ('+' | '-')) => {
            let colon = rest.find(':');
            let slash = rest.find('/');
            let at = match (colon, slash) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(at), None) | (None, Some(at)) => Some(at),
                (None, None) => None,
            };
            let Some(at) = at else {
                return Err(invalid(format!(
                    "rule `{line}` must be `{leader}<scope>:<pattern>` or `{leader}<scope>/<pattern>`"
                )));
            };
            let scope = rest[..at].trim();
            if !matches!(
                scope,
                "user" | "project" | "package" | "bundled" | "extension" | "all"
            ) {
                return Err(invalid(format!(
                    "rule `{line}` has unknown scope `{scope}`: expected user, project, package, bundled, extension, or all"
                )));
            }
            validate_filter_pattern(rest[at + 1..].trim())?;
        }
        _ => {
            return Err(invalid(format!(
                "rule `{line}` must start with `!`, `+`, or `-`"
            )));
        }
    }
    Ok(())
}

fn validate_filter_pattern(pattern: &str) -> Result<(), LoomError> {
    let invalid = |reason: String| manifest_error(format!("field `resource_filters` {reason}"));
    if pattern.is_empty() {
        return Err(invalid("pattern must not be empty".to_string()));
    }
    if let Some((prefix, rest)) = pattern.split_once('/') {
        if prefix.is_empty() {
            return Err(invalid(format!(
                "pattern `{pattern}` has an empty resource kind prefix"
            )));
        }
        if !matches!(
            prefix,
            "skills" | "prompts" | "themes" | "skill" | "prompt" | "theme" | "*" | "**"
        ) {
            return Err(invalid(format!(
                "pattern `{pattern}` has unknown resource kind `{prefix}`"
            )));
        }
        if rest.is_empty() {
            return Err(invalid(format!(
                "pattern `{pattern}` has an empty resource name pattern"
            )));
        }
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<(), LoomError> {
    let invalid = || {
        manifest_error(format!(
            "field `version` must be semver-like MAJOR.MINOR.PATCH with optional -prerelease/+build, got `{version}`"
        ))
    };
    if version.is_empty() {
        return Err(invalid());
    }
    let (without_build, build) = match version.split_once('+') {
        Some((core, build)) => (core, Some(build)),
        None => (version, None),
    };
    if let Some(build) = build
        && !valid_identifiers(build)
    {
        return Err(invalid());
    }
    let core = match without_build.split_once('-') {
        Some((core, prerelease)) => {
            if !valid_identifiers(prerelease) {
                return Err(invalid());
            }
            core
        }
        None => without_build,
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid());
    };
    for part in [major, minor, patch] {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn valid_identifiers(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn validate_sha256(value: &str) -> Result<(), LoomError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(manifest_error(format!(
            "field `sha256` must be a 64-character hexadecimal string, got `{value}`"
        )));
    }
    Ok(())
}

/// Compiles and structurally validates a JSON Schema for extension config
/// without validating any config value. Used by static package inspection.
pub fn validate_config_schema(schema: &Value) -> Result<(), LoomError> {
    if !schema.is_object() {
        return Err(LoomError::config(
            "invalid extension config schema: schema must be a JSON object schema",
        ));
    }
    if !schema_declares_object(schema) {
        return Err(LoomError::config(
            "invalid extension config schema: schema must describe a JSON object",
        ));
    }
    let closed = close_object_schemas(schema);
    let compiled =
        std::panic::catch_unwind(AssertUnwindSafe(|| jsonschema::validator_for(&closed)));
    match compiled {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(LoomError::config(format!(
            "invalid extension config schema: {error}"
        ))),
        Err(_) => Err(LoomError::config(
            "invalid extension config schema: validator panicked",
        )),
    }
}

/// Validates a merged, non-`enabled` extension config object against an
/// optional JSON Schema (draft 2020-12).
///
/// Null or empty configs are always valid. Without a schema only the empty
/// object is accepted, so unknown keys fail closed. Object schemas default
/// missing `additionalProperties` to `false` recursively, unless the schema
/// object is a `$ref` or sets `additionalProperties` explicitly.
pub fn validate_config(schema: Option<&Value>, config: &Value) -> Result<(), LoomError> {
    if config.is_null() {
        return Ok(());
    }
    let Some(object) = config.as_object() else {
        return Err(LoomError::config(
            "invalid extension config: config must be a JSON object",
        ));
    };
    if object.is_empty() {
        return Ok(());
    }
    let Some(schema) = schema else {
        let keys: Vec<&str> = object.keys().map(String::as_str).collect();
        return Err(LoomError::config(format!(
            "invalid extension config: unknown config keys without a config schema: {}",
            keys.join(", ")
        )));
    };
    if !schema.is_object() {
        return Err(LoomError::config(
            "invalid extension config schema: schema must be a JSON object schema",
        ));
    }
    if !schema_declares_object(schema) {
        return Err(LoomError::config(
            "invalid extension config schema: schema must describe a JSON object",
        ));
    }
    let closed = close_object_schemas(schema);
    let compiled =
        std::panic::catch_unwind(AssertUnwindSafe(|| jsonschema::validator_for(&closed)));
    let validator = match compiled {
        Ok(Ok(validator)) => validator,
        Ok(Err(error)) => {
            return Err(LoomError::config(format!(
                "invalid extension config schema: {error}"
            )));
        }
        Err(_) => {
            return Err(LoomError::config(
                "invalid extension config schema: validator panicked",
            ));
        }
    };
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| validator.validate(config)));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(LoomError::config(format!(
            "invalid extension config: {error}"
        ))),
        Err(_) => Err(LoomError::config(
            "invalid extension config: validation panicked",
        )),
    }
}

fn schema_declares_object(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some("object")),
        _ => false,
    }
}

fn is_object_schema_node(map: &Map<String, Value>) -> bool {
    map.contains_key("properties")
        || match map.get("type") {
            Some(Value::String(kind)) => kind == "object",
            Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some("object")),
            _ => false,
        }
}

fn close_object_schemas(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, child) in map {
                let child = match key.as_str() {
                    // Literal instance data, not subschemas.
                    "default" | "const" | "enum" | "examples" => child.clone(),
                    "properties" | "$defs" | "definitions" | "patternProperties"
                    | "dependentSchemas" => match child.as_object() {
                        Some(entries) => Value::Object(
                            entries
                                .iter()
                                .map(|(name, value)| (name.clone(), close_object_schemas(value)))
                                .collect(),
                        ),
                        None => child.clone(),
                    },
                    "dependencies" => match child.as_object() {
                        Some(entries) => Value::Object(
                            entries
                                .iter()
                                .map(|(name, value)| {
                                    let value = if value.is_object() {
                                        close_object_schemas(value)
                                    } else {
                                        value.clone()
                                    };
                                    (name.clone(), value)
                                })
                                .collect(),
                        ),
                        None => child.clone(),
                    },
                    "items" => match child {
                        Value::Array(items) => {
                            Value::Array(items.iter().map(close_object_schemas).collect())
                        }
                        _ => close_object_schemas(child),
                    },
                    _ => close_object_schemas(child),
                };
                out.insert(key.clone(), child);
            }
            if !map.contains_key("$ref")
                && is_object_schema_node(&out)
                && !out.contains_key("additionalProperties")
            {
                out.insert("additionalProperties".to_string(), Value::Bool(false));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(close_object_schemas).collect()),
        other => other.clone(),
    }
}

/// Lexical relative-path guard used for package-relative file references.
/// Rejects absolute paths, Windows drive prefixes, empty segments, and `..`.
fn validate_relative_path(field: &str, value: &str) -> Result<(), LoomError> {
    let fail = |reason: &str| {
        manifest_error(format!(
            "field `{field}` has invalid relative path `{value}`: {reason}"
        ))
    };
    if value.is_empty() {
        return Err(fail("path must not be empty"));
    }
    if value.contains('\0') {
        return Err(fail("path must not contain NUL"));
    }
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(fail("path must be relative"));
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(fail("path must be relative"));
    }
    let mut has_normal = false;
    for part in value.split(['/', '\\']) {
        match part {
            "" => return Err(fail("path must not contain empty segments")),
            "." => {}
            ".." => return Err(fail("path must not contain `..`")),
            _ => has_normal = true,
        }
    }
    if !has_normal {
        return Err(fail("path must name a file"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionOp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

impl VersionOp {
    fn symbol(self) -> &'static str {
        match self {
            Self::Ge => ">=",
            Self::Gt => ">",
            Self::Le => "<=",
            Self::Lt => "<",
            Self::Eq => "=",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Comparator {
    op: VersionOp,
    version: u32,
}

impl Comparator {
    fn matches(&self, host: u32) -> bool {
        match self.op {
            VersionOp::Ge => host >= self.version,
            VersionOp::Gt => host > self.version,
            VersionOp::Le => host <= self.version,
            VersionOp::Lt => host < self.version,
            VersionOp::Eq => host == self.version,
        }
    }
}

impl fmt::Display for Comparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.op.symbol(), self.version)
    }
}

/// Integer host API version range: an exact version (`"1"` or `"=1"`) or
/// comma-separated comparators (`">=1,<2"`) with optional whitespace. All
/// comparators must match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiVersionRange {
    comparators: Vec<Comparator>,
}

impl ApiVersionRange {
    pub fn exact(version: u32) -> Self {
        Self {
            comparators: vec![Comparator {
                op: VersionOp::Eq,
                version,
            }],
        }
    }

    pub fn parse(input: &str) -> Result<Self, LoomError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(api_version_error(input, "range must not be empty"));
        }
        let mut comparators = Vec::new();
        for part in trimmed.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(api_version_error(input, "empty comparator"));
            }
            let (op, operand) = if let Some(rest) = part.strip_prefix(">=") {
                (VersionOp::Ge, rest)
            } else if let Some(rest) = part.strip_prefix("<=") {
                (VersionOp::Le, rest)
            } else if let Some(rest) = part.strip_prefix('>') {
                (VersionOp::Gt, rest)
            } else if let Some(rest) = part.strip_prefix('<') {
                (VersionOp::Lt, rest)
            } else if let Some(rest) = part.strip_prefix('=') {
                (VersionOp::Eq, rest)
            } else {
                (VersionOp::Eq, part)
            };
            let operand = operand.trim();
            if operand.is_empty() || !operand.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(api_version_error(
                    input,
                    format!("invalid version operand in `{part}`"),
                ));
            }
            let version = operand.parse::<u32>().map_err(|_| {
                api_version_error(input, format!("version operand out of range in `{part}`"))
            })?;
            comparators.push(Comparator { op, version });
        }
        Ok(Self { comparators })
    }

    pub fn is_compatible(&self, host: u32) -> bool {
        self.comparators.iter().all(|item| item.matches(host))
    }
}

fn api_version_error(input: &str, reason: impl Into<String>) -> LoomError {
    LoomError::config(format!(
        "invalid api_version range `{input}`: {}",
        reason.into()
    ))
}

impl fmt::Display for ApiVersionRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, comparator) in self.comparators.iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            write!(f, "{comparator}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::ErrorKind;

    #[test]
    fn parses_extended_manifest_fields_and_roundtrips() {
        let source = r#"
name = "ext"
version = "1.2.3"
description = "demo"
skills = ["skills/a"]
prompts = ["prompts/a.md"]
themes = ["themes/dark.json"]
subagents = ["agents/reviewer.json", "agents/planner.toml"]
resource_filters = ["!skills/secret", "+package:themes/*", "-all:prompts/legacy*"]
depends_on = ["base"]

[metadata]
homepage = "https://example.test/ext"
repository = "https://example.test/repo"
license = "MIT"
changelog = "CHANGELOG.md"

[host_compat]
min_host_version = "0.1.0"
max_host_version = "1.0.0"
max_api_version = "1"
"#;
        let manifest = parse_manifest_toml(source).unwrap();
        assert_eq!(manifest.themes, vec!["themes/dark.json"]);
        assert_eq!(manifest.subagents.len(), 2);
        assert_eq!(manifest.resource_filters.len(), 3);
        assert_eq!(manifest.metadata.license.as_deref(), Some("MIT"));
        let compat = manifest.host_compat.as_ref().unwrap();
        assert_eq!(compat.min_host_version.as_deref(), Some("0.1.0"));
        assert!(manifest.check_host_compatibility("0.5.0").is_ok());
        manifest.check_host_compatibility("0.1.0").unwrap();
        manifest.check_host_compatibility("1.0.0").unwrap();
        assert_eq!(
            manifest.check_host_compatibility("0.0.9").unwrap_err().kind,
            ErrorKind::Config
        );
        assert_eq!(
            manifest.check_host_compatibility("1.0.1").unwrap_err().kind,
            ErrorKind::Config
        );
        assert!(manifest.check_host_compatibility("bogus").is_err());

        let serialized = toml::to_string(&manifest).unwrap();
        let again: ExtensionManifest = toml::from_str(&serialized).unwrap();
        assert_eq!(again, manifest);
    }

    #[test]
    fn host_compatibility_fails_closed_on_invalid_bounds_and_api() {
        let invalid = parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"9.0.0\"",
        )
        .unwrap_err();
        assert_eq!(invalid.kind, ErrorKind::Config);

        let max_too_low = parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmax_host_version = \"0.0.1\"",
        )
        .unwrap_err();
        assert_eq!(max_too_low.kind, ErrorKind::Config);

        let bad_version = parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"v1\"",
        )
        .unwrap_err();
        assert_eq!(bad_version.kind, ErrorKind::Config);

        parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"0.1.0\"\nmax_host_version = \"0.1.0\"",
        )
        .unwrap();
    }

    #[test]
    fn extended_lists_reject_bad_paths_duplicates_and_invalid_rules() {
        for source in [
            "name = \"ext\"\nversion = \"1.0.0\"\nthemes = [\"../x\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nthemes = [\"/abs.json\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nthemes = [\"a.json\", \"a.json\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nsubagents = [\"a.txt\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nsubagents = [\"a.json\", \"a.json\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"skills/a\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"+weird:skills/*\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!foo/bar\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!skills/\"]",
            "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!a\", \"!a\"]",
        ] {
            assert!(parse_manifest_toml(source).is_err(), "{source}");
        }
    }

    #[test]
    fn metadata_is_bounded_and_rejects_control_characters() {
        let long = "a".repeat(4097);
        let source =
            format!("name = \"ext\"\nversion = \"1.0.0\"\n[metadata]\nhomepage = \"{long}\"");
        assert!(parse_manifest_toml(&source).is_err());

        let control = parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[metadata]\nlicense = \"MIT\\n\"",
        );
        assert!(control.is_err());

        let empty = parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[metadata]\nrepository = \"\"",
        );
        assert!(empty.is_err());
    }
}
