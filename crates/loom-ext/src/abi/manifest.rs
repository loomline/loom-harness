//! Language-agnostic extension manifest parsing and validation.
//!
//! Parses TOML strictly from `&str` without performing any filesystem I/O.
//! Runtime kind and entry paths have no language-specific defaults; hosts
//! decide which adapter handles a manifest whose `runtime` is omitted.

use std::collections::HashSet;
use std::path::{Component, Path};

use loom_core::LoomError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::abi::origin::validate_extension_id;
use crate::abi::scope::validate_capability_token;

/// ABI manifest version implemented by this crate.
pub const ABI_API_VERSION: u32 = 1;

/// Dependency declaration supporting either bare name (`"foo"`) or table form
/// (`{ name = "foo", version = "^1.0" }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DependencySpec {
    pub name: String,
    #[serde(rename = "version", default, skip_serializing_if = "Option::is_none")]
    pub version_req: Option<String>,
}

impl DependencySpec {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version_req: None,
        }
    }

    pub fn with_version(name: impl Into<String>, version_req: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version_req: Some(version_req.into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawDependencySpec {
    Bare(String),
    Table {
        name: String,
        #[serde(alias = "version_req", default)]
        version: Option<String>,
    },
}

impl<'de> Deserialize<'de> for DependencySpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match RawDependencySpec::deserialize(deserializer)? {
            RawDependencySpec::Bare(name) => Ok(Self {
                name,
                version_req: None,
            }),
            RawDependencySpec::Table { name, version } => Ok(Self {
                name,
                version_req: version,
            }),
        }
    }
}

/// Declarative, runtime-neutral manifest for one extension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default = "empty_json_object")]
    pub runtime_config: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub optional_requires: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<DependencySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

fn default_api_version() -> u32 {
    ABI_API_VERSION
}

fn empty_json_object() -> Value {
    Value::Object(Map::new())
}

#[derive(Deserialize)]
struct RawAbiManifest {
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    api_version: Option<u32>,
    runtime: Option<toml::Value>,
    runtime_config: Option<toml::Value>,
    entry: Option<String>,
    description: Option<String>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    optional_requires: Vec<String>,
    #[serde(default)]
    depends_on: Vec<DependencySpec>,
    config_schema: Option<toml::Value>,
    sha256: Option<String>,
}

fn manifest_error(message: impl Into<String>) -> LoomError {
    LoomError::config(format!("invalid extension manifest: {}", message.into()))
}

/// Parses and validates a language-agnostic extension manifest from TOML.
///
/// Accepts `runtime` either as a string (`runtime = "rpc"`) paired with an
/// optional `runtime_config` table, or as a `[runtime]` table (optionally
/// containing `kind = "..."`). Providing both `[runtime]` and
/// `runtime_config` is rejected as ambiguous.
pub fn parse_abi_manifest_toml(raw: &str) -> Result<AbiManifest, LoomError> {
    let parsed: RawAbiManifest = toml::from_str(raw)
        .map_err(|error| manifest_error(format!("failed to parse TOML: {error}")))?;
    let name = parsed
        .name
        .ok_or_else(|| manifest_error("missing required field `name`"))?;
    let version = parsed
        .version
        .ok_or_else(|| manifest_error("missing required field `version`"))?;
    let id = parsed.id.unwrap_or_else(|| name.clone());
    let (runtime, runtime_config) = extract_runtime_fields(parsed.runtime, parsed.runtime_config)?;
    let config_schema = match parsed.config_schema {
        Some(value) => Some(toml_to_json(value, "config_schema")?),
        None => None,
    };
    let manifest = AbiManifest {
        id,
        name,
        version,
        api_version: parsed.api_version.unwrap_or(ABI_API_VERSION),
        runtime,
        runtime_config,
        entry: parsed.entry,
        description: parsed.description,
        requires: parsed.requires,
        optional_requires: parsed.optional_requires,
        depends_on: parsed.depends_on,
        config_schema,
        sha256: parsed.sha256,
    };
    manifest.validate()?;
    Ok(manifest)
}

fn extract_runtime_fields(
    runtime: Option<toml::Value>,
    runtime_config: Option<toml::Value>,
) -> Result<(Option<String>, Value), LoomError> {
    match (runtime, runtime_config) {
        (None, None) => Ok((None, empty_json_object())),
        (None, Some(cfg)) => Ok((None, toml_table_to_json(cfg, "runtime_config")?)),
        (Some(toml::Value::String(kind)), cfg) => {
            let json_cfg = match cfg {
                Some(cfg) => toml_table_to_json(cfg, "runtime_config")?,
                None => empty_json_object(),
            };
            Ok((Some(kind), json_cfg))
        }
        (Some(toml::Value::Table(mut table)), None) => {
            let kind = match table.remove("kind") {
                Some(toml::Value::String(kind)) => Some(kind),
                Some(_) => {
                    return Err(manifest_error("field `runtime.kind` must be a string"));
                }
                None => None,
            };
            let json_cfg = toml_to_json(toml::Value::Table(table), "runtime")?;
            Ok((kind, json_cfg))
        }
        (Some(toml::Value::Table(_)), Some(_)) => Err(manifest_error(
            "cannot specify both `[runtime]` table and `runtime_config`",
        )),
        (Some(_), _) => Err(manifest_error("field `runtime` must be a string or table")),
    }
}

fn toml_table_to_json(value: toml::Value, field: &str) -> Result<Value, LoomError> {
    if !matches!(value, toml::Value::Table(_)) {
        return Err(manifest_error(format!("field `{field}` must be a table")));
    }
    toml_to_json(value, field)
}

fn toml_to_json(value: toml::Value, field: &str) -> Result<Value, LoomError> {
    serde_json::to_value(value).map_err(|error| {
        manifest_error(format!(
            "failed to convert field `{field}` to JSON: {error}"
        ))
    })
}

impl AbiManifest {
    /// Validates all manifest invariants.
    pub fn validate(&self) -> Result<(), LoomError> {
        validate_simple_identifier("name", &self.name)?;
        validate_extension_id(&self.id)
            .map_err(|error| manifest_error(format!("field `id`: {}", error.message)))?;
        validate_version(&self.version)?;
        if self.api_version == 0 {
            return Err(manifest_error("field `api_version` must be >= 1"));
        }
        if let Some(runtime) = &self.runtime {
            validate_simple_identifier("runtime", runtime)?;
        }
        if !self.runtime_config.is_object() {
            return Err(manifest_error(
                "field `runtime_config` must be a JSON object",
            ));
        }
        if let Some(entry) = &self.entry {
            validate_relative_path("entry", entry)?;
        }
        for token in &self.requires {
            validate_capability_token(token)
                .map_err(|error| manifest_error(format!("field `requires`: {}", error.message)))?;
        }
        for token in &self.optional_requires {
            validate_capability_token(token).map_err(|error| {
                manifest_error(format!("field `optional_requires`: {}", error.message))
            })?;
        }
        let mut seen = HashSet::new();
        for dep in &self.depends_on {
            validate_extension_id(&dep.name).map_err(|error| {
                manifest_error(format!("field `depends_on`: {}", error.message))
            })?;
            if dep.name == self.name || dep.name == self.id {
                return Err(manifest_error(format!(
                    "field `depends_on` must not reference self (`{}`)",
                    dep.name
                )));
            }
            if let Some(version_req) = &dep.version_req
                && version_req.trim().is_empty()
            {
                return Err(manifest_error(format!(
                    "field `depends_on` entry `{}` has empty version requirement",
                    dep.name
                )));
            }
            if !seen.insert(dep.name.as_str()) {
                return Err(manifest_error(format!(
                    "field `depends_on` contains duplicate dependency `{}`",
                    dep.name
                )));
            }
        }
        if let Some(schema) = &self.config_schema
            && !schema.is_object()
        {
            return Err(manifest_error(
                "field `config_schema` must be a JSON object",
            ));
        }
        if let Some(sha256) = &self.sha256 {
            validate_sha256(sha256)?;
        }
        Ok(())
    }
}

fn validate_simple_identifier(field: &str, value: &str) -> Result<(), LoomError> {
    if value.is_empty() {
        return Err(manifest_error(format!("field `{field}` must not be empty")));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(manifest_error(format!(
            "field `{field}` `{value}` contains unsupported characters; allowed characters are ASCII letters, digits, `-`, and `_`"
        )));
    }
    Ok(())
}

fn validate_relative_path(field: &str, value: &str) -> Result<(), LoomError> {
    if value.is_empty() {
        return Err(manifest_error(format!("field `{field}` must not be empty")));
    }
    if value.chars().any(char::is_control) {
        return Err(manifest_error(format!(
            "field `{field}` must not contain control characters"
        )));
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return Err(manifest_error(format!(
            "field `{field}` `{value}` must be a relative path"
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(manifest_error(format!(
                    "field `{field}` `{value}` must not escape the extension root"
                )));
            }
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
        && !valid_version_identifiers(build)
    {
        return Err(invalid());
    }
    let core = match without_build.split_once('-') {
        Some((core, prerelease)) => {
            if !valid_version_identifiers(prerelease) {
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
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn valid_version_identifiers(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn validate_sha256(value: &str) -> Result<(), LoomError> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(manifest_error(format!(
            "field `sha256` must be a 64-character hexadecimal string, got `{value}`"
        )));
    }
    Ok(())
}
