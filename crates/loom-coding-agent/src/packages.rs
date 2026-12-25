//! Installed package discovery, bundled manifest resources, and package
//! manager configuration for the coding agent.
//!
//! The actual package validation, lockfile-driven discovery, capability fixed
//! point, and resource/subagent loading live in `loom-packages` and
//! `loom-runtime`; this module only supplies the coding agent's host
//! capabilities, bundled package materialization (`loom-goal`, `loom-boost`,
//! `loom-swarm`, `loom-teamwork`), and `LuaPackageValidator` injection when
//! scripting is enabled.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::{LoomError, PermissionMode};
use loom_ext::abi::HostCapabilities;
use loom_layout::WorkspaceLayout;
use loom_packages::{PackageManager, PackageValidator, RegistrySource};
use loom_resources::{ResourceError, ResourceSet, load_resources};
#[cfg(feature = "scripting")]
use loom_runtime::extensions::discover_installed_packages_with_diagnostics;
use loom_runtime::extensions::{
    PackageLayer as RuntimePackageLayer, PackageLayerOptions,
    build_package_manager as build_runtime_package_manager, discover_package_layer,
};
use loom_subagent::SubagentDefinition;

use crate::config::Config;
use crate::session::config_dir;

#[cfg(feature = "scripting")]
mod bundled;
#[cfg(feature = "scripting")]
mod bundled_boost;
#[cfg(feature = "scripting")]
mod bundled_goal;
#[cfg(feature = "scripting")]
mod bundled_swarm;
#[cfg(feature = "scripting")]
mod bundled_teamwork;

#[cfg(feature = "scripting")]
const BUNDLED_PACKAGES: &[&bundled::BundledPackageSpec] = &[
    &bundled_goal::SPEC,
    &bundled_boost::SPEC,
    &bundled_swarm::SPEC,
    &bundled_teamwork::SPEC,
];

#[cfg(feature = "scripting")]
const BUNDLED_PACKAGE_NAMES: &[&str] = &[
    bundled_goal::BUNDLED_GOAL_NAME,
    bundled_boost::BUNDLED_BOOST_NAME,
    bundled_swarm::BUNDLED_SWARM_NAME,
    bundled_teamwork::BUNDLED_TEAMWORK_NAME,
];

/// Installed package directories and the bundled resources they contribute.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackageLayer {
    pub(crate) dirs: Vec<PathBuf>,
    pub(crate) resources: ResourceSet,
    pub(crate) subagents: Vec<SubagentDefinition>,
}

/// Host capabilities shared by package validation and extension loading.
pub(crate) fn host_capabilities(resources: &ResourceSet) -> HostCapabilities {
    let tools = crate::builtins::capability_tool_names(resources);
    let modes = PermissionMode::BUILTIN_MODES
        .iter()
        .map(|mode| mode.to_string())
        .chain(std::iter::once("plan".to_string()));
    let capabilities = HostCapabilities::standard()
        .with_modes(modes)
        .with_skills(resources.skills.iter().map(|skill| skill.name.clone()))
        .with_tools(tools);
    #[cfg(feature = "scripting")]
    let capabilities = capabilities.with_features(["scripting"]);
    capabilities
}

/// Deterministic directories of embedded bundled packages materialized under
/// `config_dir`; empty without the `scripting` feature.
pub(crate) fn bundled_package_dirs(config_dir: &Path) -> Vec<PathBuf> {
    #[cfg(feature = "scripting")]
    {
        BUNDLED_PACKAGES
            .iter()
            .map(|spec| bundled::target_dir(config_dir, spec))
            .collect()
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = config_dir;
        Vec::new()
    }
}

/// Names of embedded bundled packages managed by `loom-coding-agent`.
pub(crate) fn bundled_package_names() -> &'static [&'static str] {
    #[cfg(feature = "scripting")]
    {
        BUNDLED_PACKAGE_NAMES
    }
    #[cfg(not(feature = "scripting"))]
    {
        &[]
    }
}

pub(crate) fn package_validator() -> Option<Arc<dyn PackageValidator>> {
    #[cfg(feature = "scripting")]
    {
        Some(Arc::new(loom_script::LuaPackageValidator::new()))
    }
    #[cfg(not(feature = "scripting"))]
    {
        None
    }
}

fn package_layer_options(
    config: &Config,
    base: &ResourceSet,
    extra_package_dirs: Vec<PathBuf>,
) -> PackageLayerOptions {
    let mut options = PackageLayerOptions::new(config.trust_project)
        .with_base_resources(base.clone())
        .with_host_capabilities(host_capabilities(base))
        .with_skills_enabled(config.resolved_skills_enabled())
        .with_extra_package_dirs(extra_package_dirs);
    if let Some(validator) = package_validator() {
        options = options.with_validator(validator);
    }
    options
}

fn convert_layer(layer: RuntimePackageLayer, errors: Vec<ResourceError>) -> PackageLayer {
    let RuntimePackageLayer {
        dirs,
        resource_only_packages: _,
        mut resources,
        raw_resources: _,
        subagents,
        diagnostics,
    } = layer;
    for diagnostic in diagnostics {
        resources
            .errors
            .push(ResourceError::new(diagnostic.path, diagnostic.message));
    }
    resources.errors.extend(errors);
    PackageLayer {
        dirs,
        resources,
        subagents,
    }
}

#[cfg(feature = "scripting")]
fn layer_contains_package(layer: &RuntimePackageLayer, name: &str) -> bool {
    layer.dirs.iter().any(|dir| {
        std::fs::read_to_string(dir.join("manifest.toml"))
            .ok()
            .and_then(|source| loom_ext::abi::parse_abi_manifest_toml(&source).ok())
            .is_some_and(|manifest| manifest.name == name)
    })
}

#[cfg(feature = "scripting")]
fn materialize_bundled_package_spec(
    layout: &WorkspaceLayout,
    spec: &bundled::BundledPackageSpec,
    extra_dirs: &mut Vec<PathBuf>,
    errors: &mut Vec<ResourceError>,
) {
    match layout.config_dir() {
        Some(config_dir) => match bundled::materialize(config_dir, spec) {
            Ok(dir) => extra_dirs.push(dir),
            Err(error) => errors.push(ResourceError::new(
                bundled::target_dir(config_dir, spec),
                format!(
                    "bundled package `{}` could not be materialized: {error}",
                    spec.name
                ),
            )),
        },
        None => errors.push(ResourceError::new(
            layout.state_dir(),
            format!(
                "bundled package `{}` could not be materialized: user config directory is unavailable",
                spec.name
            ),
        )),
    }
}

/// Discovers installed packages while validating required capabilities against
/// a caller-supplied base resource set (from an injected resource loader).
pub(crate) fn discover_package_layer_with_base(
    layout: &WorkspaceLayout,
    config: &Config,
    base: &ResourceSet,
) -> PackageLayer {
    discover_package_layer_with_base_and_bundled(
        layout,
        config,
        base,
        config.extensions_host_enabled(),
    )
}

/// Like [`discover_package_layer_with_base`], with control over whether
/// bundled packages (`loom-goal`, `loom-boost`, `loom-swarm`, `loom-teamwork`)
/// are included for hosts that do not enable the default Lua host.
pub(crate) fn discover_package_layer_with_base_and_bundled(
    layout: &WorkspaceLayout,
    config: &Config,
    base: &ResourceSet,
    include_bundled: bool,
) -> PackageLayer {
    #[cfg(feature = "scripting")]
    let mut extra_errors = Vec::new();
    #[cfg(not(feature = "scripting"))]
    let extra_errors = Vec::new();
    #[cfg(feature = "scripting")]
    let mut extra_dirs = Vec::new();
    #[cfg(not(feature = "scripting"))]
    let extra_dirs = Vec::new();
    #[cfg(feature = "scripting")]
    if include_bundled && config.extensions_host_enabled() {
        let enabled_specs: Vec<&bundled::BundledPackageSpec> = BUNDLED_PACKAGES
            .iter()
            .copied()
            .filter(|spec| config.extension_enabled(spec.name, spec.name))
            .collect();
        if !enabled_specs.is_empty() {
            let installed =
                discover_installed_packages_with_diagnostics(layout, config.trust_project).0;
            let has_override = enabled_specs
                .iter()
                .any(|spec| installed.iter().any(|pkg| pkg.manifest.name == spec.name));
            let accepted_overrides: Vec<&str> = if has_override {
                let first =
                    discover_package_layer(layout, package_layer_options(config, base, Vec::new()));
                let accepted: Vec<&str> = enabled_specs
                    .iter()
                    .copied()
                    .filter(|spec| layer_contains_package(&first, spec.name))
                    .map(|spec| spec.name)
                    .collect();
                if accepted.len() == enabled_specs.len() {
                    return convert_layer(first, extra_errors);
                }
                accepted
            } else {
                Vec::new()
            };
            for spec in enabled_specs {
                if !accepted_overrides.contains(&spec.name) {
                    materialize_bundled_package_spec(
                        layout,
                        spec,
                        &mut extra_dirs,
                        &mut extra_errors,
                    );
                }
            }
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = include_bundled;
    let layer = discover_package_layer(layout, package_layer_options(config, base, extra_dirs));
    convert_layer(layer, extra_errors)
}

/// Builds the package manager from the layered config and current resources.
pub(crate) fn build_package_manager(
    layout: &WorkspaceLayout,
    config: &Config,
    resources: &ResourceSet,
) -> Result<PackageManager, LoomError> {
    let registry = config
        .packages
        .registry
        .as_deref()
        .map(RegistrySource::parse)
        .transpose()?;
    build_runtime_package_manager(
        layout,
        config.trust_project,
        host_capabilities(resources),
        package_validator(),
        registry,
    )
}

/// Host-capability resources matching extension loading: disk resources plus
/// bundled skills from installed packages.
fn capability_resources_with_base(
    layout: &WorkspaceLayout,
    config: &Config,
    base: &ResourceSet,
) -> ResourceSet {
    let mut resources = base.clone();
    let layer = discover_package_layer_with_base(layout, config, base);
    for skill in layer.resources.skills {
        if let Some(existing) = resources
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill;
        } else {
            resources.skills.push(skill);
        }
    }
    resources.skills.sort_by(|a, b| a.name.cmp(&b.name));
    resources
}

/// Builds the package manager using the same host capabilities the extension
/// host receives.
pub(crate) fn build_package_manager_for_workspace(
    workspace: &Path,
    config: &Config,
) -> Result<PackageManager, LoomError> {
    build_package_manager_for_workspace_with_config_dir(workspace, config, &config_dir(workspace))
}

/// Builds the package manager rooted at an explicit user config directory.
pub(crate) fn build_package_manager_for_workspace_with_config_dir(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
) -> Result<PackageManager, LoomError> {
    let base = load_resources(
        &crate::config::workspace_layout_with_config_dir(workspace, config_dir),
        config.trust_project,
    );
    build_package_manager_for_workspace_with_base(workspace, config, config_dir, &base)
}

/// Builds the package manager with host capabilities computed from an
/// injected base resource set.
pub(crate) fn build_package_manager_for_workspace_with_base(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    base: &ResourceSet,
) -> Result<PackageManager, LoomError> {
    let layout = crate::config::workspace_layout_with_config_dir(workspace, config_dir);
    let resources = capability_resources_with_base(&layout, config, base);
    build_package_manager(&layout, config, &resources)
}

#[cfg(all(test, feature = "scripting"))]
mod tests {
    use super::*;

    #[test]
    fn bundled_goal_without_config_dir_fails_closed() {
        let layout = WorkspaceLayout::new("/nonexistent-workspace", ".loom");
        let layer = discover_package_layer_with_base_and_bundled(
            &layout,
            &Config::default(),
            &ResourceSet::default(),
            true,
        );
        assert!(layer.dirs.is_empty());
        assert!(
            layer.resources.errors.iter().any(|error| {
                let message = error.to_string();
                message.contains("loom-goal")
                    && message.contains("user config directory is unavailable")
            }),
            "{:?}",
            layer.resources.errors
        );
        assert!(
            layer.resources.errors.iter().any(|error| {
                let message = error.to_string();
                message.contains("loom-boost")
                    && message.contains("user config directory is unavailable")
            }),
            "{:?}",
            layer.resources.errors
        );
        assert!(
            layer.resources.errors.iter().any(|error| {
                let message = error.to_string();
                message.contains("loom-swarm")
                    && message.contains("user config directory is unavailable")
            }),
            "{:?}",
            layer.resources.errors
        );
        assert!(
            layer.resources.errors.iter().any(|error| {
                let message = error.to_string();
                message.contains("loom-teamwork")
                    && message.contains("user config directory is unavailable")
            }),
            "{:?}",
            layer.resources.errors
        );
    }

    #[test]
    fn host_capabilities_include_slice5_orchestrator_capabilities() {
        let caps = host_capabilities(&ResourceSet::default());
        for token in [
            "subagent:control",
            "board:read",
            "board:write",
            "timer:schedule",
            "artifacts:read",
            "artifacts:write",
            "session:handoff",
        ] {
            assert!(caps.supports(token), "missing capability `{token}`");
        }
    }

    #[test]
    fn package_layer_options_forwards_skills_enabled_setting() {
        let mut config = Config::default();
        let enabled_opts = package_layer_options(&config, &ResourceSet::default(), Vec::new());
        assert!(enabled_opts.skills_enabled);

        config.resources.skills_enabled = Some(false);
        let disabled_opts = package_layer_options(&config, &ResourceSet::default(), Vec::new());
        assert!(
            !disabled_opts.skills_enabled,
            "package_layer_options must forward resources.skills_enabled = false"
        );
    }
}
