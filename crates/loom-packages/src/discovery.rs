//! Lockfile-driven package discovery implementing [`loom_ext_host::ExtensionSource`].
//!
//! Verifies every installed tree digest, manifest identity, provenance record,
//! and linked-package capability intersection before emitting
//! [`ExtensionLoadSpec`] values in deterministic topological dependency order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{AbiManifest, ExtensionLoadSpec, ExtensionOrigin};
use loom_ext_host::ExtensionSource;
use serde_json::{Map, Value};

use crate::error::{PackageError, PackageResult, config_error};
use crate::link::verify_and_intersect_capabilities;
use crate::lockfile::{LockedPackage, Lockfile};
use crate::manager::PackageManager;
use crate::package::{is_resource_only_package, read_regular_file_to_string, validate_package};
use crate::scope::PackageScope;

/// Diagnostic recorded when an individual lockfile entry fails verification
/// during discovery and is skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryDiagnostic {
    pub scope: PackageScope,
    pub package: String,
    pub message: String,
}

/// Verified package discovered from the user and/or trusted project lockfiles.
#[derive(Debug, Clone)]
pub struct DiscoveredPackage {
    pub scope: PackageScope,
    pub entry: LockedPackage,
    pub root_dir: PathBuf,
    pub manifest: AbiManifest,
    pub spec: ExtensionLoadSpec,
    pub skills: Vec<PathBuf>,
    pub prompts: Vec<PathBuf>,
    pub themes: Vec<PathBuf>,
    pub subagents: Vec<PathBuf>,
    pub workflows: Vec<PathBuf>,
}

/// Output of [`PackageExtensionSource::discover_report`].
#[derive(Debug, Clone, Default)]
pub struct PackageDiscoveryReport {
    pub packages: Vec<DiscoveredPackage>,
    pub diagnostics: Vec<DiscoveryDiagnostic>,
}

impl PackageDiscoveryReport {
    /// Skill directories/files exposed by all verified discovered packages.
    pub fn skills(&self) -> Vec<PathBuf> {
        self.packages
            .iter()
            .flat_map(|pkg| pkg.skills.iter().cloned())
            .collect()
    }

    /// Prompt files exposed by all verified discovered packages.
    pub fn prompts(&self) -> Vec<PathBuf> {
        self.packages
            .iter()
            .flat_map(|pkg| pkg.prompts.iter().cloned())
            .collect()
    }

    /// Theme files exposed by all verified discovered packages.
    pub fn themes(&self) -> Vec<PathBuf> {
        self.packages
            .iter()
            .flat_map(|pkg| pkg.themes.iter().cloned())
            .collect()
    }

    /// Subagent definition files exposed by all verified discovered packages.
    pub fn subagents(&self) -> Vec<PathBuf> {
        self.packages
            .iter()
            .flat_map(|pkg| pkg.subagents.iter().cloned())
            .collect()
    }

    /// Workflow files exposed by all verified discovered packages.
    pub fn workflows(&self) -> Vec<PathBuf> {
        self.packages
            .iter()
            .flat_map(|pkg| pkg.workflows.iter().cloned())
            .collect()
    }
}

type ConfigProvider = Arc<dyn Fn(&str) -> Value + Send + Sync>;

/// Discovers lockfile-verified packages across user and trusted project scopes
/// in topological dependency order for [`loom_ext_host::CompositeExtensionHost`].
pub struct PackageExtensionSource {
    manager: Arc<PackageManager>,
    config_provider: Option<ConfigProvider>,
}

impl PackageExtensionSource {
    pub fn new(manager: Arc<PackageManager>) -> Self {
        Self {
            manager,
            config_provider: None,
        }
    }

    /// Attaches a callback supplying per-extension configuration JSON keyed by
    /// package name.
    pub fn with_config_provider(
        mut self,
        provider: impl Fn(&str) -> Value + Send + Sync + 'static,
    ) -> Self {
        self.config_provider = Some(Arc::new(provider));
        self
    }

    /// Performs discovery and returns both verified packages (including their
    /// resource/subagent paths) and per-package failure diagnostics. Malformed
    /// lockfiles and cross-scope dependency violations fail closed.
    pub fn discover_report(&self) -> PackageResult<PackageDiscoveryReport> {
        let config = self.manager.config();
        let user_lockfile = match &config.user_lockfile {
            Some(path) => Lockfile::load(path)?,
            None => Lockfile::new(),
        };
        let project_lockfile = if config.project_trusted {
            Lockfile::load(&config.project_lockfile)?
        } else {
            Lockfile::new()
        };

        // Enforce that user-scope packages never reference project-only deps
        // before merging scopes into one topological order.
        let user_names: BTreeSet<&str> = user_lockfile
            .packages()
            .iter()
            .map(|pkg| pkg.name.as_str())
            .collect();
        let project_names: BTreeSet<&str> = project_lockfile
            .packages()
            .iter()
            .map(|pkg| pkg.name.as_str())
            .collect();
        for pkg in user_lockfile.packages() {
            for dep in &pkg.dependencies {
                if !user_names.contains(dep.as_str()) && project_names.contains(dep.as_str()) {
                    return Err(config_error(format!(
                        "user-scope package `{}` must not depend on project-scope package `{dep}`",
                        pkg.name
                    )));
                }
            }
        }

        // Build a merged view where project entries shadow same-name user
        // entries, then order via `Lockfile::resolve_dependency_order()`.
        let mut merged = Lockfile::new();
        let mut origin_map: BTreeMap<String, (PackageScope, PathBuf, LockedPackage)> =
            BTreeMap::new();
        if let Some(user_root) = &config.user_root {
            for entry in user_lockfile.packages() {
                merged.upsert(entry.clone());
                origin_map.insert(
                    entry.name.clone(),
                    (PackageScope::User, user_root.clone(), entry.clone()),
                );
            }
        }
        if config.project_trusted {
            for entry in project_lockfile.packages() {
                merged.upsert(entry.clone());
                origin_map.insert(
                    entry.name.clone(),
                    (
                        PackageScope::Project,
                        config.project_root.clone(),
                        entry.clone(),
                    ),
                );
            }
        }

        let ordered_names = merged.resolve_dependency_order()?;
        let mut report = PackageDiscoveryReport::default();

        for name in ordered_names {
            let Some((scope, scope_root, entry)) = origin_map.remove(&name) else {
                continue;
            };
            match self.verify_and_build(scope, &scope_root, entry) {
                Ok(discovered) => report.packages.push(discovered),
                Err(error) => report.diagnostics.push(DiscoveryDiagnostic {
                    scope,
                    package: name,
                    message: error.to_string(),
                }),
            }
        }

        Ok(report)
    }

    fn verify_and_build(
        &self,
        scope: PackageScope,
        scope_root: &Path,
        entry: LockedPackage,
    ) -> PackageResult<DiscoveredPackage> {
        entry.verify_installed(scope_root)?;
        if let Some(provenance) = &entry.provenance {
            self.manager
                .provenance_verifier()
                .verify(&entry, entry.digest.as_deref(), provenance)
                .map_err(PackageError::from)?;
        }
        let root_dir = entry.effective_dir(scope_root);
        let validated = validate_package(
            &root_dir,
            &self.manager.config().host_capabilities,
            self.manager.validator(),
        )?;
        entry.verify_manifest_identity(&validated.manifest)?;
        let consented_capabilities = if entry.linked {
            verify_and_intersect_capabilities(&entry, &validated.manifest)
                .map_err(PackageError::from)?
        } else {
            entry.capabilities.iter().cloned().collect()
        };

        let mut abi_manifest = validated.manifest.clone();
        if abi_manifest.config_schema.is_none()
            && let Some(relative) = &abi_manifest.config_schema_path
        {
            let text = read_regular_file_to_string(&root_dir.join(relative), "read config schema")?;
            let value: Value = serde_json::from_str(&text).map_err(|error| {
                config_error(format!(
                    "package `{}` config schema `{relative}` is not valid JSON: {error}",
                    abi_manifest.name
                ))
            })?;
            abi_manifest.config_schema = Some(value);
        }
        abi_manifest.validate().map_err(PackageError::from)?;
        let ext_config = self
            .config_provider
            .as_ref()
            .map(|provider| provider(&validated.manifest.name))
            .unwrap_or_else(|| Value::Object(Map::new()));
        let ext_id = if validated.manifest.id.trim().is_empty() {
            validated.manifest.name.clone()
        } else {
            validated.manifest.id.clone()
        };
        let origin = match scope {
            PackageScope::User => ExtensionOrigin::package(ext_id.clone()),
            PackageScope::Project => ExtensionOrigin::project_package(ext_id.clone()),
        };
        let spec = ExtensionLoadSpec {
            id: ext_id,
            origin,
            manifest: abi_manifest,
            root_dir: Some(root_dir.clone()),
            config: ext_config,
            consented_capabilities: Some(consented_capabilities),
        };

        let resolve_paths = |items: &[String]| -> Vec<PathBuf> {
            items.iter().map(|rel| root_dir.join(rel)).collect()
        };
        let skills = resolve_paths(&validated.manifest.skills);
        let prompts = resolve_paths(&validated.manifest.prompts);
        let themes = resolve_paths(&validated.manifest.themes);
        let subagents = resolve_paths(&validated.manifest.subagents);
        let workflows = resolve_paths(&validated.manifest.workflows);

        Ok(DiscoveredPackage {
            scope,
            entry,
            root_dir,
            manifest: validated.manifest,
            spec,
            skills,
            prompts,
            themes,
            subagents,
            workflows,
        })
    }
}

#[async_trait]
impl ExtensionSource for PackageExtensionSource {
    async fn discover(&self) -> Result<Vec<ExtensionLoadSpec>, LoomError> {
        let report = self
            .discover_report()
            .map_err(PackageError::into_loom_error)?;
        let mut resource_only_names = BTreeSet::new();
        let mut specs = Vec::new();
        for pkg in report.packages {
            if is_resource_only_package(&pkg.manifest, &pkg.root_dir) {
                resource_only_names.insert(pkg.manifest.name);
            } else {
                specs.push(pkg.spec);
            }
        }
        if !resource_only_names.is_empty() {
            for spec in &mut specs {
                spec.manifest
                    .depends_on
                    .retain(|dep| !resource_only_names.contains(&dep.name));
            }
        }
        Ok(specs)
    }
}
