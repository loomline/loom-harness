//! Legacy extension manifest parsing and validation.
//!
//! Shares pure compatibility, metadata, path, and config-schema contracts with
//! [`crate::abi::manifest`]. New code should use [`crate::abi::AbiManifest`].

use std::collections::{HashMap, HashSet};

use loom_core::LoomError;
use serde::{Deserialize, Serialize};

pub use crate::abi::manifest::{
    ApiVersionRange, HOST_VERSION, HostCompatibility, PackageMetadata, validate_config,
    validate_config_schema,
};
use crate::abi::manifest::{
    check_host_compatibility_for, validate_host_compatibility, validate_metadata,
    validate_relative_path, validate_relative_path_entries, validate_resource_filter,
    validate_sha256, validate_simple_identifier, validate_version,
};
use crate::capability::CapabilitySet;

/// Extension API version implemented by this host.
pub const EXTENSION_API_VERSION: u32 = 1;

/// Default entry script path when the manifest omits `entry`.
pub const DEFAULT_ENTRY: &str = "main.lua";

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
        validate_simple_identifier("name", &self.name)?;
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
            validate_simple_identifier("runtime", runtime)?;
        }
        CapabilitySet::from_tokens(self.requires.iter().map(String::as_str))
            .map_err(|error| manifest_error(format!("field `requires`: {}", error.message)))?;
        let mut seen_dependencies = HashSet::new();
        for dependency in &self.depends_on {
            validate_simple_identifier("depends_on", dependency)?;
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
        check_host_compatibility_for(&self.name, compat, host_version, EXTENSION_API_VERSION)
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

#[cfg(test)]
mod tests;
