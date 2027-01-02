//! Extension host loading, capability advertising, and package-layer
//! assembly for [`RuntimeSession`](super::RuntimeSession).

#[cfg(feature = "extensions")]
use std::collections::BTreeMap;
use std::path::Path;
#[cfg(any(feature = "extensions", feature = "packages"))]
use std::path::PathBuf;
use std::sync::Arc;

use loom_core::LoomError;
#[cfg(any(feature = "extensions", feature = "packages"))]
use loom_core::PermissionMode;
#[cfg(any(feature = "extensions", feature = "packages"))]
use loom_ext::abi::HostCapabilities;
use loom_ext::abi::{AbiExecutionScope, ExtensionContributionSet};
use loom_resources::{ResourceDiscoveryContext, ResourceSet};
use loom_subagent::SubagentDefinition;

#[cfg(feature = "app-server")]
use crate::extension_ui::ExtensionUiSlot;
use crate::extensions::ResourceMergeOptions;
#[cfg(feature = "packages")]
use crate::extensions::packages::is_resource_only_package_dir;
#[cfg(feature = "extensions")]
use crate::extensions::{
    ExtensionHostSpec, ExtensionSourceContext, RuntimeExtensionController,
    default_host_capabilities, recover_abandoned_jobs, spec::StaticExtensionSource,
    spec::block_on_runtime,
};
#[cfg(feature = "packages")]
use crate::extensions::{PackageLayer, PackageLayerOptions, discover_package_layer};
#[cfg(feature = "packages")]
use loom_layout::WorkspaceLayout;
#[cfg(feature = "packages")]
use loom_packages::PackageValidator;
#[cfg(feature = "packages")]
use loom_resources::ResourceError;

pub(crate) struct LoadedSessionExtensions {
    #[cfg(feature = "extensions")]
    pub(crate) controller: Option<Arc<RuntimeExtensionController>>,
    #[cfg(feature = "extensions")]
    pub(crate) composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    #[cfg(feature = "extensions")]
    pub(crate) spec: Option<ExtensionHostSpec>,
    #[cfg(feature = "extensions")]
    pub(crate) owns_extension_host: bool,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) subagents: Vec<SubagentDefinition>,
    pub(crate) extension_errors: Vec<String>,
}

#[cfg(feature = "extensions")]
pub(crate) fn model_catalog_json(catalog: &loom_providers::ModelCatalog) -> serde_json::Value {
    let models: Vec<_> = catalog.iter().cloned().collect();
    serde_json::to_value(models).unwrap_or(serde_json::Value::Null)
}

#[cfg(any(feature = "extensions", feature = "packages"))]
pub(crate) fn host_capabilities(
    config: &crate::config::RuntimeConfig,
    resources: &ResourceSet,
    hooks: &super::RuntimeHooks,
    features: &[String],
    custom_modes: &[String],
    extra_capabilities: &[String],
) -> HostCapabilities {
    let modes = PermissionMode::BUILTIN_MODES
        .iter()
        .copied()
        .map(String::from)
        .chain(custom_modes.iter().cloned());
    #[cfg(feature = "extensions")]
    let base = default_host_capabilities();
    #[cfg(not(feature = "extensions"))]
    let base = HostCapabilities::standard();
    let skills_enabled = hooks.prompt.skills_config.enabled;
    let auto_skill_tool = skills_enabled
        && hooks.prompt.skills_config.auto_register_tool
        && resources.has_model_invocable_skills()
        && !config.is_tool_disabled("skill")
        && !hooks.tools.policy.is_disabled("skill");
    base.with_modes(modes)
        .with_skills(
            resources
                .skills
                .iter()
                .filter(|_| skills_enabled)
                .map(|skill| skill.name.clone()),
        )
        .with_tools(
            hooks
                .tools
                .base_tools
                .iter()
                .map(|tool| tool.name().to_string())
                .chain(hooks.tools.capability_tools.iter().cloned())
                .chain(auto_skill_tool.then(|| "skill".to_string()))
                .filter(|name| skills_enabled || name != "skill"),
        )
        .with_features(features.iter().cloned())
        .with_capabilities(extra_capabilities.iter().cloned())
}

/// Host-supplied extra package roots from runtime hooks and the active
/// extension load policy, preserving discovery order without duplicates.
#[cfg(all(feature = "extensions", feature = "packages"))]
pub(crate) fn extra_package_dirs(hooks: &super::RuntimeHooks) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let policy_dirs = hooks
        .lifecycle
        .extension_load_policy
        .as_ref()
        .map(|policy| policy.package_dirs())
        .unwrap_or_default();
    for dir in hooks
        .lifecycle
        .package_dirs
        .iter()
        .cloned()
        .chain(policy_dirs)
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Host-supplied pure resource package roots when extensions are disabled.
/// Never invokes `extension_load_policy` (which may materialize bundled code
/// extensions) and excludes code packages from `hooks.lifecycle.package_dirs`.
#[cfg(feature = "packages")]
fn extra_resource_package_dirs(hooks: &super::RuntimeHooks) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in &hooks.lifecycle.package_dirs {
        if is_resource_only_package_dir(dir) && !dirs.contains(dir) {
            dirs.push(dir.clone());
        }
    }
    dirs
}

#[cfg(feature = "packages")]
pub(crate) struct PackageLayerDiscovery<'a> {
    pub(crate) layout: &'a WorkspaceLayout,
    pub(crate) config: &'a crate::config::RuntimeConfig,
    pub(crate) base: &'a ResourceSet,
    pub(crate) capabilities: HostCapabilities,
    pub(crate) validator: Option<Arc<dyn PackageValidator>>,
    pub(crate) extra_dirs: Vec<PathBuf>,
    pub(crate) filters: &'a loom_resources::ResourceFilterSet,
    pub(crate) skills_enabled: bool,
    pub(crate) declarative_resources_only: bool,
}

#[cfg(feature = "packages")]
pub(crate) fn discover_package_layer_for(req: PackageLayerDiscovery<'_>) -> PackageLayer {
    let PackageLayerDiscovery {
        layout,
        config,
        base,
        capabilities,
        validator,
        extra_dirs,
        filters,
        skills_enabled,
        declarative_resources_only,
    } = req;
    // Pure in-memory sessions have an empty workspace root and must not treat
    // CWD-relative paths as a trusted project package root.
    let project_trusted = config.trust_project && !layout.workspace_root().as_os_str().is_empty();
    let mut options = PackageLayerOptions::new(project_trusted)
        .with_base_resources(base.clone())
        .with_host_capabilities(capabilities)
        .with_filters(filters.clone())
        .with_skills_enabled(skills_enabled)
        .with_declarative_resources_only(declarative_resources_only);
    if !extra_dirs.is_empty() {
        options = options.with_extra_package_dirs(extra_dirs);
    }
    if let Some(validator) = validator {
        options = options.with_validator(validator);
    }
    let mut layer = discover_package_layer(layout, options);
    for diagnostic in layer.diagnostics.drain(..) {
        let error = ResourceError::new(diagnostic.path, diagnostic.message);
        layer.resources.errors.push(error.clone());
        layer.raw_resources.errors.push(error);
    }
    layer
}

#[cfg(feature = "extensions")]
pub(crate) fn append_policy_diagnostics(resources: &mut ResourceSet, hooks: &super::RuntimeHooks) {
    let Some(policy) = hooks.lifecycle.extension_load_policy.as_ref() else {
        return;
    };
    for error in policy.package_diagnostics() {
        if !resources
            .errors
            .iter()
            .any(|existing| existing.path == error.path && existing.message == error.message)
        {
            resources.errors.push(error);
        }
    }
}

fn resource_discovery_context(
    workspace: &Path,
    config: &crate::config::RuntimeConfig,
    config_dir: Option<&Path>,
) -> ResourceDiscoveryContext {
    // Pass an empty config_dir when no user root was configured so discovery
    // hooks still run without promoting the workspace into the user layer.
    ResourceDiscoveryContext {
        workspace: workspace.to_path_buf(),
        config_dir: config_dir.map(Path::to_path_buf).unwrap_or_default(),
        project_trusted: config.trust_project,
    }
}

pub(crate) struct ResourceMergeInputs<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) config: &'a crate::config::RuntimeConfig,
    pub(crate) config_dir: Option<&'a Path>,
    pub(crate) contributions: Option<&'a ExtensionContributionSet>,
    #[cfg(feature = "extensions")]
    pub(crate) extension_grants: Option<&'a BTreeMap<String, loom_ext_host::GrantedCapabilities>>,
    pub(crate) scope: &'a AbiExecutionScope,
    pub(crate) base: ResourceSet,
    pub(crate) package_resources: ResourceSet,
    pub(crate) hooks: &'a super::RuntimeHooks,
}

pub(crate) fn merge_session_resources(inputs: ResourceMergeInputs<'_>) -> ResourceSet {
    merge_session_resources_inner(inputs, false)
        .expect("non-strict session resource merge never returns Err")
}

pub(crate) fn try_merge_session_resources(
    inputs: ResourceMergeInputs<'_>,
) -> Result<ResourceSet, LoomError> {
    merge_session_resources_inner(inputs, true)
}

fn merge_session_resources_inner(
    inputs: ResourceMergeInputs<'_>,
    strict_hooks: bool,
) -> Result<ResourceSet, LoomError> {
    let ResourceMergeInputs {
        workspace,
        config,
        config_dir,
        contributions,
        #[cfg(feature = "extensions")]
        extension_grants,
        scope,
        base,
        package_resources,
        hooks,
    } = inputs;
    let layer_empty = package_resources.is_empty()
        && package_resources.errors.is_empty()
        && package_resources.diagnostics.is_empty();
    let has_post_processing = !hooks.prompt.resource_filters.is_empty()
        || hooks.prompt.resource_policy.is_some()
        || !hooks.prompt.skills_config.enabled;
    if contributions.is_none() && layer_empty && !has_post_processing {
        return Ok(base);
    }
    let mut options = ResourceMergeOptions::new(base)
        .with_package_resources(package_resources)
        .with_discovery_context(resource_discovery_context(workspace, config, config_dir))
        .with_skills_enabled(hooks.prompt.skills_config.enabled)
        .with_project_trusted(config.trust_project);
    #[cfg(feature = "extensions")]
    if let Some(grants) = extension_grants {
        options = options.with_extension_grants(grants.clone());
    }
    options.filters = hooks.prompt.resource_filters.clone();
    options.policy = hooks.prompt.resource_policy.clone();
    #[cfg(feature = "extensions")]
    {
        if strict_hooks {
            crate::extensions::resources::try_merge_resources_with_scope_blocking(
                contributions,
                options,
                scope.clone(),
            )
        } else {
            Ok(
                crate::extensions::resources::merge_resources_with_scope_blocking(
                    contributions,
                    options,
                    scope.clone(),
                ),
            )
        }
    }
    #[cfg(not(feature = "extensions"))]
    {
        let _ = (contributions, scope, strict_hooks);
        crate::extensions::resources::try_merge_resources_blocking(None, options)
    }
}

/// Discover lockfile-verified package resources for standalone resource
/// reloads, respecting `extensions_disabled` and `extensions_host_enabled`.
pub(crate) fn discover_session_package_resources(
    services: &crate::services::SessionServices,
    config: &crate::config::RuntimeConfig,
    base: &ResourceSet,
    hooks: &super::RuntimeHooks,
    extra_capabilities: &[String],
) -> ResourceSet {
    #[cfg(not(feature = "packages"))]
    {
        let _ = (services, config, base, hooks, extra_capabilities);
        ResourceSet::default()
    }
    #[cfg(feature = "packages")]
    {
        #[cfg(not(feature = "extensions"))]
        let extensions_disabled = true;
        #[cfg(feature = "extensions")]
        let extensions_disabled =
            services.extensions_disabled() || !config.extensions_host_enabled();
        let capabilities = host_capabilities(
            config,
            base,
            hooks,
            services.extension_features(),
            services.custom_permission_modes(),
            extra_capabilities,
        );
        let extra_dirs = if extensions_disabled {
            extra_resource_package_dirs(hooks)
        } else {
            #[cfg(feature = "extensions")]
            {
                extra_package_dirs(hooks)
            }
            #[cfg(not(feature = "extensions"))]
            {
                extra_resource_package_dirs(hooks)
            }
        };
        let layer = discover_package_layer_for(PackageLayerDiscovery {
            layout: services.layout(),
            config,
            base,
            capabilities,
            validator: services.package_validator(),
            extra_dirs,
            filters: &hooks.prompt.resource_filters,
            skills_enabled: hooks.prompt.skills_config.enabled,
            declarative_resources_only: extensions_disabled,
        });
        layer.raw_resources
    }
}

#[cfg_attr(not(feature = "extensions"), allow(dead_code))]
pub(crate) struct ExtensionLoadInputs<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) config: &'a crate::config::RuntimeConfig,
    pub(crate) catalog: &'a loom_providers::ModelCatalog,
    pub(crate) services: &'a crate::services::SessionServices,
    pub(crate) store: Arc<dyn loom_session::SessionStore>,
    pub(crate) session_id: String,
    #[cfg(feature = "app-server")]
    pub(crate) extension_ui_slot: &'a ExtensionUiSlot,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) scope: AbiExecutionScope,
    #[cfg(feature = "extensions")]
    pub(crate) start_reason: loom_ext::abi::SessionStartReason,
    pub(crate) hooks: &'a super::RuntimeHooks,
}

#[cfg(feature = "extensions")]
struct DiscoveredPackages {
    dirs: Vec<PathBuf>,
    satisfied_dependencies: Vec<String>,
    resources: ResourceSet,
    resolved_skills: Vec<String>,
    subagents: Vec<SubagentDefinition>,
}

#[cfg(feature = "extensions")]
fn discover_packages(
    inputs: &ExtensionLoadInputs<'_>,
    capabilities: &HostCapabilities,
) -> DiscoveredPackages {
    #[cfg(feature = "packages")]
    {
        let layer = discover_package_layer_for(PackageLayerDiscovery {
            layout: inputs.services.layout(),
            config: inputs.config,
            base: &inputs.resources,
            capabilities: capabilities.clone(),
            validator: inputs.services.package_validator(),
            extra_dirs: extra_package_dirs(inputs.hooks),
            filters: &inputs.hooks.prompt.resource_filters,
            skills_enabled: inputs.hooks.prompt.skills_config.enabled,
            declarative_resources_only: false,
        });
        let resolved_skills = if inputs.hooks.prompt.skills_config.enabled {
            layer
                .resources
                .skills
                .iter()
                .map(|skill| skill.name.clone())
                .collect()
        } else {
            Vec::new()
        };
        DiscoveredPackages {
            dirs: layer.dirs,
            satisfied_dependencies: layer.resource_only_packages,
            resources: layer.raw_resources,
            resolved_skills,
            subagents: layer.subagents,
        }
    }
    #[cfg(not(feature = "packages"))]
    {
        let _ = (inputs, capabilities);
        DiscoveredPackages {
            dirs: Vec::new(),
            satisfied_dependencies: Vec::new(),
            resources: ResourceSet::default(),
            resolved_skills: Vec::new(),
            subagents: Vec::new(),
        }
    }
}

#[cfg(feature = "packages")]
fn discover_packages_without_extensions(
    inputs: &ExtensionLoadInputs<'_>,
) -> (ResourceSet, Vec<SubagentDefinition>) {
    let capabilities = host_capabilities(
        inputs.config,
        &inputs.resources,
        inputs.hooks,
        inputs.services.extension_features(),
        inputs.services.custom_permission_modes(),
        &[],
    );
    let layer = discover_package_layer_for(PackageLayerDiscovery {
        layout: inputs.services.layout(),
        config: inputs.config,
        base: &inputs.resources,
        capabilities,
        validator: inputs.services.package_validator(),
        extra_dirs: extra_resource_package_dirs(inputs.hooks),
        filters: &inputs.hooks.prompt.resource_filters,
        skills_enabled: inputs.hooks.prompt.skills_config.enabled,
        declarative_resources_only: true,
    });
    (layer.raw_resources, layer.subagents)
}

#[cfg(not(feature = "packages"))]
fn discover_packages_without_extensions(
    _inputs: &ExtensionLoadInputs<'_>,
) -> (ResourceSet, Vec<SubagentDefinition>) {
    (ResourceSet::default(), Vec::new())
}

/// Loads extensions through [`ExtensionHostSpec`] onto a
/// [`RuntimeExtensionController`] + [`loom_ext_host::CompositeExtensionHost`],
/// merging package and extension resources.
///
/// When extensions are disabled, no extension host or controller is created,
/// zero extension code executes, zero abandoned-job scans run, and bundled
/// extension policies are skipped, while lockfile-verified package resources
/// still load.
pub(crate) fn load_session_extensions(
    inputs: ExtensionLoadInputs<'_>,
) -> Result<LoadedSessionExtensions, LoomError> {
    #[cfg(not(feature = "extensions"))]
    let disabled = true;
    #[cfg(feature = "extensions")]
    let disabled =
        inputs.services.extensions_disabled() || !inputs.config.extensions_host_enabled();

    if disabled {
        let (package_resources, package_subagents) = discover_packages_without_extensions(&inputs);
        let resources = merge_session_resources(ResourceMergeInputs {
            workspace: inputs.workspace,
            config: inputs.config,
            config_dir: inputs.services.config_dir(),
            contributions: None,
            #[cfg(feature = "extensions")]
            extension_grants: None,
            scope: &inputs.scope,
            base: inputs.resources.as_ref().clone(),
            package_resources,
            hooks: inputs.hooks,
        });
        return Ok(LoadedSessionExtensions {
            #[cfg(feature = "extensions")]
            controller: None,
            #[cfg(feature = "extensions")]
            composite_host: None,
            #[cfg(feature = "extensions")]
            spec: None,
            #[cfg(feature = "extensions")]
            owns_extension_host: false,
            resources: Arc::new(resources),
            subagents: package_subagents,
            extension_errors: Vec::new(),
        });
    }

    #[cfg(feature = "extensions")]
    {
        let Some(spec) = inputs.services.extension_host_spec().cloned() else {
            let capabilities = host_capabilities(
                inputs.config,
                &inputs.resources,
                inputs.hooks,
                inputs.services.extension_features(),
                inputs.services.custom_permission_modes(),
                &[],
            );
            let discovered = discover_packages(&inputs, &capabilities);
            let mut merged = merge_session_resources(ResourceMergeInputs {
                workspace: inputs.workspace,
                config: inputs.config,
                config_dir: inputs.services.config_dir(),
                contributions: None,
                extension_grants: None,
                scope: &inputs.scope,
                base: inputs.resources.as_ref().clone(),
                package_resources: discovered.resources,
                hooks: inputs.hooks,
            });
            append_policy_diagnostics(&mut merged, inputs.hooks);
            return Ok(LoadedSessionExtensions {
                controller: None,
                composite_host: None,
                spec: None,
                owns_extension_host: false,
                resources: Arc::new(merged),
                subagents: discovered.subagents,
                extension_errors: Vec::new(),
            });
        };
        let base_capabilities = host_capabilities(
            inputs.config,
            &inputs.resources,
            inputs.hooks,
            inputs.services.extension_features(),
            inputs.services.custom_permission_modes(),
            &spec.extra_capabilities,
        );
        let discovered = discover_packages(&inputs, &base_capabilities);
        let capabilities = if discovered.resolved_skills.is_empty() {
            base_capabilities
        } else {
            base_capabilities.with_skills(discovered.resolved_skills)
        };
        let package_resources = discovered.resources;
        let package_subagents = discovered.subagents;
        let source_ctx = ExtensionSourceContext {
            layout: inputs.services.layout().clone(),
            workspace_trusted: inputs.config.trust_project,
            package_dirs: discovered.dirs,
            satisfied_dependencies: discovered.satisfied_dependencies,
            host_capabilities: capabilities.clone(),
            extension_configs: inputs.config.extension_configs(),
            model_catalog: model_catalog_json(inputs.catalog),
        };

        let mut extension_errors = Vec::new();
        let (controller, composite_host, owns_extension_host) = if let Some(preloaded) =
            spec.preloaded_controller.clone()
        {
            #[cfg(feature = "app-server")]
            preloaded
                .ui
                .set_broker(Arc::new(crate::extensions::RuntimeUiBrokerBridge::new(
                    inputs.extension_ui_slot.clone(),
                )));
            let host = preloaded.host();
            let _ = recover_abandoned_jobs(
                inputs.store.as_ref(),
                &inputs.session_id,
                preloaded.jobs.log_namespace(),
            );
            (Some(preloaded), Some(host), false)
        } else if let Some(host) = spec.preloaded_host.clone() {
            (None, Some(host), false)
        } else {
            let cache_root = (!inputs.workspace.as_os_str().is_empty()).then(|| {
                inputs
                    .services
                    .layout()
                    .state_dir()
                    .join("cache")
                    .join("extensions")
            });
            let mut builder = RuntimeExtensionController::builder(Arc::clone(&inputs.store))
                .with_capabilities(capabilities)
                .with_settings(inputs.config.extension_runtime.clone())
                .with_cache_root(cache_root);
            #[cfg(feature = "app-server")]
            {
                builder = builder.with_ui_broker(Arc::new(
                    crate::extensions::RuntimeUiBrokerBridge::new(inputs.extension_ui_slot.clone()),
                ));
            }
            if let Some(default_runtime) = &spec.default_runtime {
                builder = builder.with_default_runtime(default_runtime.clone());
            }
            if let Some(policy) = &spec.reload_policy {
                builder = builder.with_reload_policy(Arc::clone(policy));
            }
            if let Some(namespace) = &spec.job_log_namespace {
                builder = builder.with_job_log_namespace(namespace.clone());
            }
            if let Some(limits) = spec.nested_tool_limits {
                builder = builder.with_nested_tool_limits(limits);
            }
            if let Some(port) = &spec.subagent_port {
                builder = builder.with_subagent_port(Arc::clone(port));
            }
            if let Some(callback) = &spec.handoff_callback {
                builder = builder.with_handoff_callback(Arc::clone(callback));
            }
            if spec.disable_tool_catalog {
                builder = builder.without_tool_catalog();
            }
            if spec.disable_tool_control {
                builder = builder.without_tool_control();
            }
            if spec.disable_model_control {
                builder = builder.without_model_control();
            }
            if let Some(handler) = &spec.model_control_override {
                builder = builder.with_model_control_service(Arc::clone(handler));
            }
            #[cfg(feature = "collab")]
            if let Some(board) = &spec.board {
                builder = builder.with_board(Arc::clone(board));
            }
            #[cfg(feature = "collab")]
            if let Some(milestones) = &spec.milestones {
                builder = builder.with_milestones(Arc::clone(milestones));
            }
            #[cfg(feature = "tasks")]
            if let Some(task_registry) = inputs.services.task_registry() {
                builder = builder.with_task_registry(task_registry);
            }
            for predicate in &spec.predicates {
                builder = builder.with_admission_predicate(Arc::clone(predicate));
            }
            for service in &spec.custom_services {
                builder = builder.with_service(Arc::clone(service));
            }
            for adapter in spec.resolve_adapters(&source_ctx) {
                builder = builder.with_adapter(adapter);
            }
            let controller = Arc::new(builder.build());
            let _ = recover_abandoned_jobs(
                inputs.store.as_ref(),
                &inputs.session_id,
                controller.jobs.log_namespace(),
            );
            let output = block_on_runtime(spec.discover(&source_ctx))?;
            for err in output.load_errors {
                extension_errors.push(format!(
                    "{} ({}): {}",
                    err.extension_id, err.runtime_kind, err.message
                ));
            }
            let static_source = StaticExtensionSource::new(output.specs);
            let report = block_on_runtime(controller.host.load_with_reason(
                &static_source,
                inputs.scope.clone(),
                inputs.start_reason,
            ))?;
            for err in report.load_errors {
                extension_errors.push(format!(
                    "{} ({}): {}",
                    err.extension_id, err.runtime_kind, err.message
                ));
            }
            let host = controller.host();
            (Some(controller), Some(host), true)
        };

        let scoped_contributions = composite_host
            .as_ref()
            .map(|host| host.scoped_contributions_guarded(inputs.scope.clone()));
        let contributions = scoped_contributions
            .as_ref()
            .map(loom_ext_host::ScopedContributions::contributions);
        let effective_grants = composite_host.as_ref().map(|host| host.effective_grants());
        let mut subagents = package_subagents;
        if let Some(contributions) = contributions {
            subagents.extend(loom_subagent::subagent_definitions_from_contributions(
                contributions,
            ));
        }
        let mut merged = merge_session_resources(ResourceMergeInputs {
            workspace: inputs.workspace,
            config: inputs.config,
            config_dir: inputs.services.config_dir(),
            contributions,
            extension_grants: effective_grants.as_ref(),
            scope: &inputs.scope,
            base: inputs.resources.as_ref().clone(),
            package_resources,
            hooks: inputs.hooks,
        });
        append_policy_diagnostics(&mut merged, inputs.hooks);
        Ok(LoadedSessionExtensions {
            controller,
            composite_host,
            spec: Some(spec),
            owns_extension_host,
            resources: Arc::new(merged),
            subagents,
            extension_errors,
        })
    }

    #[cfg(not(feature = "extensions"))]
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_resources::{CustomResource, ResourceSource};

    #[test]
    fn merge_session_resources_preserves_custom_only_package_layer_without_contributions() {
        let mut package_resources = ResourceSet::default();
        package_resources.custom.insert(
            "persona".to_string(),
            vec![CustomResource {
                kind: "persona".to_string(),
                name: "reviewer".to_string(),
                description: Some("Code reviewer".to_string()),
                content: Some("Be concise".to_string()),
                metadata: serde_json::json!({}),
                source: ResourceSource::Project,
                path: Path::new("pkg/persona/reviewer.md").to_path_buf(),
                filter_scope: None,
            }],
        );
        let config = crate::config::RuntimeConfig::default();
        let hooks = crate::session::RuntimeHooks::default();
        let scope = AbiExecutionScope::root("test");

        let merged = merge_session_resources(ResourceMergeInputs {
            workspace: Path::new("/workspace"),
            config: &config,
            config_dir: None,
            contributions: None,
            #[cfg(feature = "extensions")]
            extension_grants: None,
            scope: &scope,
            base: ResourceSet::default(),
            package_resources,
            hooks: &hooks,
        });

        let item = merged
            .custom_resource("persona", "reviewer")
            .expect("custom-only package resource must not be skipped by fast path");
        assert_eq!(item.content.as_deref(), Some("Be concise"));
    }
}
