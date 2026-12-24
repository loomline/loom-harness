//! Language-agnostic extension manifest parsing and validation.
//!
//! Parses TOML strictly from `&str` without performing any filesystem I/O.
//! Runtime kind and entry paths have no language-specific defaults; hosts
//! decide which adapter handles a manifest whose `runtime` is omitted.

mod validate;
mod version;

use std::collections::{HashMap, HashSet};

use loom_core::LoomError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::abi::origin::validate_extension_id;
use crate::abi::scope::validate_capability_token;

pub use validate::{PackageMetadata, validate_config, validate_config_schema};
pub(crate) use validate::{
    validate_metadata, validate_relative_path, validate_relative_path_entries,
    validate_resource_filter, validate_sha256, validate_simple_identifier,
};
pub use version::{ApiVersionRange, HOST_VERSION, HostCompatibility};
pub(crate) use version::{
    check_host_compatibility_for, validate_host_compatibility, validate_version,
};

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
    pub api_version_range: Option<String>,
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
    pub config_schema_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflows: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_filters: Vec<String>,
    #[serde(default, skip_serializing_if = "PackageMetadata::is_empty")]
    pub metadata: PackageMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_compat: Option<HostCompatibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
}

fn default_api_version() -> u32 {
    ABI_API_VERSION
}

fn empty_json_object() -> Value {
    Value::Object(Map::new())
}

impl Default for AbiManifest {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            version: "0.0.0".to_string(),
            api_version: ABI_API_VERSION,
            api_version_range: None,
            runtime: None,
            runtime_config: empty_json_object(),
            entry: None,
            description: None,
            requires: Vec::new(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            config_schema_path: None,
            sha256: None,
            skills: Vec::new(),
            prompts: Vec::new(),
            themes: Vec::new(),
            subagents: Vec::new(),
            workflows: Vec::new(),
            resource_filters: Vec::new(),
            metadata: PackageMetadata::default(),
            host_compat: None,
            order: None,
        }
    }
}

#[derive(Deserialize)]
struct RawAbiManifest {
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    api_version: Option<toml::Value>,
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
    config_schema_path: Option<String>,
    sha256: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    prompts: Vec<String>,
    #[serde(default)]
    themes: Vec<String>,
    #[serde(default)]
    subagents: Vec<String>,
    #[serde(default)]
    workflows: Vec<String>,
    #[serde(default)]
    resource_filters: Vec<String>,
    #[serde(default)]
    metadata: PackageMetadata,
    host_compat: Option<HostCompatibility>,
    order: Option<i64>,
}

pub(crate) fn manifest_error(message: impl Into<String>) -> LoomError {
    LoomError::config(format!("invalid extension manifest: {}", message.into()))
}

/// Parses and validates a language-agnostic extension manifest from TOML.
///
/// Accepts `runtime` either as a string (`runtime = "rpc"`) paired with an
/// optional `runtime_config` table, or as a `[runtime]` table (optionally
/// containing `kind = "..."`). Providing both `[runtime]` and
/// `runtime_config` is rejected as ambiguous.
///
/// Accepts `api_version` either as an integer (`api_version = 1`) or as a
/// range string (`api_version = "1"`, `"^1"`, `">=1, <=2"`).
///
/// Accepts `config_schema` either as a relative path string
/// (`config_schema = "config.schema.json"`) or as an inline `[config_schema]`
/// table.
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
    let (api_version, api_version_range) = extract_api_version(parsed.api_version)?;
    let (runtime, runtime_config) = extract_runtime_fields(parsed.runtime, parsed.runtime_config)?;
    let (config_schema, config_schema_path) =
        extract_config_schema(parsed.config_schema, parsed.config_schema_path)?;
    let manifest = AbiManifest {
        id,
        name,
        version,
        api_version,
        api_version_range,
        runtime,
        runtime_config,
        entry: parsed.entry,
        description: parsed.description,
        requires: parsed.requires,
        optional_requires: parsed.optional_requires,
        depends_on: parsed.depends_on,
        config_schema,
        config_schema_path,
        sha256: parsed.sha256,
        skills: parsed.skills,
        prompts: parsed.prompts,
        themes: parsed.themes,
        subagents: parsed.subagents,
        workflows: parsed.workflows,
        resource_filters: parsed.resource_filters,
        metadata: parsed.metadata,
        host_compat: parsed.host_compat,
        order: parsed.order,
    };
    manifest.validate()?;
    Ok(manifest)
}

fn extract_api_version(value: Option<toml::Value>) -> Result<(u32, Option<String>), LoomError> {
    match value {
        None => Ok((ABI_API_VERSION, None)),
        Some(toml::Value::Integer(num)) => {
            if num < 1 || num > i64::from(u32::MAX) {
                return Err(manifest_error("field `api_version` must be >= 1"));
            }
            Ok((num as u32, None))
        }
        Some(toml::Value::String(range_str)) => {
            let range = ApiVersionRange::parse(&range_str).map_err(|error| {
                manifest_error(format!("field `api_version`: {}", error.message))
            })?;
            let api_version = range
                .representative_version()
                .filter(|&v| v >= 1)
                .unwrap_or(ABI_API_VERSION);
            Ok((api_version, Some(range_str)))
        }
        Some(_) => Err(manifest_error(
            "field `api_version` must be an integer or version range string",
        )),
    }
}

fn extract_config_schema(
    config_schema: Option<toml::Value>,
    config_schema_path: Option<String>,
) -> Result<(Option<Value>, Option<String>), LoomError> {
    match (config_schema, config_schema_path) {
        (None, path) => Ok((None, path)),
        (Some(toml::Value::String(path)), None) => Ok((None, Some(path))),
        (Some(toml::Value::String(_)), Some(_)) => Err(manifest_error(
            "cannot specify both string `config_schema` and `config_schema_path`",
        )),
        (Some(toml::Value::Table(table)), None) => {
            let json = toml_to_json(toml::Value::Table(table), "config_schema")?;
            Ok((Some(json), None))
        }
        (Some(toml::Value::Table(_)), Some(_)) => Err(manifest_error(
            "cannot specify both `[config_schema]` table and `config_schema_path`",
        )),
        (Some(_), _) => Err(manifest_error(
            "field `config_schema` must be a relative path string or table",
        )),
    }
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
    /// Constructs a minimal manifest with `id` and `name` set to `id`.
    pub fn minimal(id: impl Into<String>, version: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            version: version.into(),
            ..Self::default()
        }
    }

    /// Validates all manifest invariants.
    pub fn validate(&self) -> Result<(), LoomError> {
        validate_simple_identifier("name", &self.name)?;
        validate_extension_id(&self.id)
            .map_err(|error| manifest_error(format!("field `id`: {}", error.message)))?;
        validate_version(&self.version)?;
        if self.api_version == 0 {
            return Err(manifest_error("field `api_version` must be >= 1"));
        }
        if let Some(range) = &self.api_version_range {
            ApiVersionRange::parse(range).map_err(|error| {
                manifest_error(format!("field `api_version`: {}", error.message))
            })?;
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
        if let Some(schema_path) = &self.config_schema_path {
            validate_relative_path("config_schema", schema_path)?;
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
            Some(("`.md`, `.json`, or `.toml`", &["md", "json", "toml"])),
        )?;
        validate_relative_path_entries(
            "workflows",
            &self.workflows,
            Some(("`.lua` or `.json`", &["lua", "json"])),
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
        Ok(())
    }

    /// Fails closed when this manifest declares host/API compatibility bounds
    /// that exclude `host_version` or the compiled host extension API.
    pub fn check_host_compatibility(&self, host_version: &str) -> Result<(), LoomError> {
        let Some(compat) = &self.host_compat else {
            return Ok(());
        };
        check_host_compatibility_for(&self.name, compat, host_version, ABI_API_VERSION)
    }

    /// Effective API version range. When `api_version_range` is absent, returns
    /// an exact match on `self.api_version`.
    pub fn api_version_range(&self) -> Result<ApiVersionRange, LoomError> {
        match &self.api_version_range {
            Some(range) => ApiVersionRange::parse(range),
            None => Ok(ApiVersionRange::exact(self.api_version)),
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

/// Orders ABI extensions so every `depends_on` target appears before its
/// dependents. Independent extensions are chosen by `(order.unwrap_or(0),
/// manifest name, id)` for deterministic output; ids are returned as given.
/// Missing dependencies and cycles fail closed with a config error.
pub fn topological_abi_extension_order(
    manifests: &[(String, AbiManifest)],
) -> Result<Vec<String>, LoomError> {
    let count = manifests.len();
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    let mut by_manifest_id: HashMap<&str, usize> = HashMap::new();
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
        by_manifest_id.entry(manifest.id.as_str()).or_insert(index);
    }
    let mut indegree = vec![0usize; count];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (index, (id, manifest)) in manifests.iter().enumerate() {
        let mut seen = HashSet::new();
        for dependency in &manifest.depends_on {
            let target = by_name
                .get(dependency.name.as_str())
                .or_else(|| by_id.get(dependency.name.as_str()))
                .or_else(|| by_manifest_id.get(dependency.name.as_str()))
                .copied()
                .ok_or_else(|| {
                    LoomError::config(format!(
                        "extension `{id}` has missing dependency `{}`",
                        dependency.name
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
