//! Static package inspection report.

use std::fs;
use std::path::{Path, PathBuf};

use loom_ext::abi::{AbiManifest, HostCapabilities, HostCompatibility, PackageMetadata};
use serde::Serialize;

use crate::digest::package_tree_digest;
use crate::error::{PackageResult, invalid_request, io_error, not_found};
use crate::package::{PackageValidationOptions, PackageValidator, validate_package_with_options};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub manifest: AbiManifest,
    pub requires: Vec<String>,
    pub capabilities: Vec<String>,
    pub skills: Vec<String>,
    pub prompts: Vec<String>,
    pub themes: Vec<String>,
    pub subagents: Vec<String>,
    pub workflows: Vec<String>,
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
    inspect_package_with_options(root, host, validator, PackageValidationOptions::default())
}

/// Validates `root` as a package tree with an optional injected runtime
/// validator and explicit [`PackageValidationOptions`] and returns its static
/// inspection report.
pub fn inspect_package_with_options(
    root: &Path,
    host: &HostCapabilities,
    validator: Option<&dyn PackageValidator>,
    options: PackageValidationOptions,
) -> PackageResult<PackageInspection> {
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
    let validated = validate_package_with_options(root, host, validator, options)?;
    let manifest = validated.manifest;
    let digest = package_tree_digest(root)?;
    Ok(PackageInspection {
        root: root.to_path_buf(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        api_version: manifest.api_version_range.clone(),
        entry: manifest.entry.clone(),
        requires: manifest.requires.clone(),
        capabilities: granted_capabilities(&validated.grant),
        skills: manifest.skills.clone(),
        prompts: manifest.prompts.clone(),
        themes: manifest.themes.clone(),
        subagents: manifest.subagents.clone(),
        workflows: manifest.workflows.clone(),
        resource_filters: manifest.resource_filters.clone(),
        depends_on: manifest
            .depends_on
            .iter()
            .map(|dep| dep.name.clone())
            .collect(),
        metadata: manifest.metadata.clone(),
        host_compat: manifest.host_compat.clone(),
        config_schema: manifest.config_schema_path.clone(),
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
