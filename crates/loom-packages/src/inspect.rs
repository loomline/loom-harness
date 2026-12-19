//! Static package inspection report.

use std::fs;
use std::path::{Path, PathBuf};

use loom_ext::{
    ExtensionManifest, HostCapabilities, HostCompatibility, PackageMetadata, parse_manifest_toml,
};
use serde::Serialize;

use crate::digest::package_tree_digest;
use crate::error::{PackageResult, io_error, not_found};
use crate::package::{PackageValidator, validate_package};
use crate::policy::granted_capabilities;
use crate::provenance::PackageProvenance;

/// Static report for a package directory. Building it performs full validation
/// (manifest, compatibility, optional runtime validator, checksum, schema,
/// resources, grants) and computes the content-addressed tree digest without
/// executing any package code.
#[derive(Debug, Clone, Serialize)]
pub struct PackageInspection {
    pub root: PathBuf,
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    pub entry: String,
    pub manifest: ExtensionManifest,
    pub requires: Vec<String>,
    pub capabilities: Vec<String>,
    pub skills: Vec<String>,
    pub prompts: Vec<String>,
    pub themes: Vec<String>,
    pub subagents: Vec<String>,
    pub resource_filters: Vec<String>,
    pub depends_on: Vec<String>,
    pub metadata: PackageMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_compat: Option<HostCompatibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<String>,
    pub digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PackageProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked: Option<bool>,
}

/// Validates `root` as a package tree and returns its static inspection report.
pub fn inspect_package(root: &Path, host: &HostCapabilities) -> PackageResult<PackageInspection> {
    inspect_package_with_validator(root, host, None)
}

/// Validates `root` as a package tree with an optional injected runtime
/// validator and returns its static inspection report.
pub fn inspect_package_with_validator(
    root: &Path,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
) -> PackageResult<PackageInspection> {
    let root_meta = fs::symlink_metadata(root)
        .map_err(|error| io_error("inspect package root", root, error))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(crate::error::invalid_request(format!(
            "package root `{}` must be a plain directory",
            root.display()
        )));
    }
    if !root.join("manifest.toml").is_file() {
        return Err(not_found(format!(
            "package at `{}` is missing manifest.toml at its root",
            root.display()
        )));
    }
    let manifest_source = fs::read_to_string(root.join("manifest.toml"))
        .map_err(|error| io_error("read manifest.toml", &root.join("manifest.toml"), error))?;
    let manifest = parse_manifest_toml(&manifest_source)?;
    let validated = validate_package(root, host, validator)?;
    let digest = package_tree_digest(root)?;
    Ok(PackageInspection {
        root: root.to_path_buf(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        api_version: manifest.api_version.clone(),
        entry: manifest.entry.clone(),
        requires: manifest.requires.clone(),
        capabilities: granted_capabilities(&validated.grant),
        skills: manifest.skills.clone(),
        prompts: manifest.prompts.clone(),
        themes: manifest.themes.clone(),
        subagents: manifest.subagents.clone(),
        resource_filters: manifest.resource_filters.clone(),
        depends_on: manifest.depends_on.clone(),
        metadata: manifest.metadata.clone(),
        host_compat: manifest.host_compat.clone(),
        config_schema: manifest.config_schema.clone(),
        digest,
        provenance: None,
        source: None,
        linked: None,
        manifest,
    })
}

impl PackageInspection {
    /// Attaches lockfile provenance/source metadata to a report for an
    /// installed or linked package.
    pub fn with_lock_metadata(
        mut self,
        source: Option<String>,
        provenance: Option<PackageProvenance>,
        linked: bool,
    ) -> Self {
        self.source = source;
        self.provenance = provenance;
        self.linked = Some(linked);
        self
    }
}
