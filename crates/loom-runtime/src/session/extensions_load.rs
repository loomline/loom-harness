//! Extension host loading, capability advertising, and package-layer
//! assembly for [`RuntimeSession`](super::RuntimeSession).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_ext::extension_session::{ExtensionRuntime, SessionEntrySink};
use loom_ext::{
    ExecutionScope, ExtensionHostFactory, ExtensionHostRequest, ExtensionRuntimeHost,
    HostCapabilities,
};
use loom_resources::{ResourceDiscoveryContext, ResourceSet};
use loom_subagent::SubagentDefinition;

#[cfg(feature = "app-server")]
use crate::extension_ui::{ExtensionUiSlot, SessionExtensionUiBroker};
use crate::extensions::{
    ExtensionBusSink, ExtensionCacheSink, ResourceMergeOptions, SessionExtensions,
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
    pub(crate) extensions: Option<SessionExtensions>,
    pub(crate) host: Option<Arc<dyn ExtensionRuntimeHost>>,
    pub(crate) provider: Option<Arc<dyn super::SessionExtensionProvider>>,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) subagents: Vec<SubagentDefinition>,
}

pub(crate) fn model_catalog_json(catalog: &loom_providers::ModelCatalog) -> serde_json::Value {
    let models: Vec<_> = catalog.iter().cloned().collect();
    serde_json::to_value(models).unwrap_or(serde_json::Value::Null)
}

pub(crate) fn host_capabilities(
    resources: &ResourceSet,
    hooks: &super::RuntimeHooks,
    features: &[String],
    custom_modes: &[String],
) -> HostCapabilities {
    let modes = PermissionMode::BUILTIN_MODES
        .iter()
        .copied()
        .map(String::from)
        .chain(hooks.plan_state.is_some().then(|| "plan".to_string()))
        .chain(custom_modes.iter().cloned())
        .chain(hooks.custom_permission_modes.iter().cloned());
    HostCapabilities::standard()
        .with_modes(modes)
        .with_skills(resources.skills.iter().map(|skill| skill.name.clone()))
        .with_tools(
            hooks
                .base_tools
                .iter()
                .map(|tool| tool.name().to_string())
                .chain(hooks.capability_tools.iter().cloned()),
        )
        .with_features(
            features
                .iter()
                .cloned()
                .chain(hooks.extension_features.iter().cloned()),
        )
}

/// Host-supplied extra package roots from runtime hooks and the active
/// extension load policy, preserving discovery order without duplicates.
#[cfg(feature = "packages")]
pub(crate) fn extra_package_dirs(hooks: &super::RuntimeHooks) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let policy_dirs = hooks
        .extension_load_policy
        .as_ref()
        .map(|policy| policy.package_dirs())
        .unwrap_or_default();
    for dir in hooks.package_dirs.iter().cloned().chain(policy_dirs) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

#[cfg(feature = "packages")]
pub(crate) fn discover_package_layer_for(
    layout: &WorkspaceLayout,
    config: &crate::config::RuntimeConfig,
    base: &ResourceSet,
    capabilities: HostCapabilities,
    validator: Option<Arc<dyn PackageValidator>>,
    extra_dirs: Vec<PathBuf>,
) -> PackageLayer {
    let mut options = PackageLayerOptions::new(config.trust_project)
        .with_base_resources(base.clone())
        .with_host_capabilities(capabilities);
    if !extra_dirs.is_empty() {
        options = options.with_extra_package_dirs(extra_dirs);
    }
    if let Some(validator) = validator {
        options = options.with_validator(validator);
    }
    let mut layer = discover_package_layer(layout, options);
    for diagnostic in layer.diagnostics.drain(..) {
        layer
            .resources
            .errors
            .push(ResourceError::new(diagnostic.path, diagnostic.message));
    }
    layer
}

pub(crate) fn append_policy_diagnostics(resources: &mut ResourceSet, hooks: &super::RuntimeHooks) {
    let Some(policy) = hooks.extension_load_policy.as_ref() else {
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

pub(crate) fn merge_session_resources(
    workspace: &Path,
    config: &crate::config::RuntimeConfig,
    config_dir: Option<&Path>,
    extensions: Option<&SessionExtensions>,
    base: ResourceSet,
    package_resources: ResourceSet,
    hooks: &super::RuntimeHooks,
) -> ResourceSet {
    let layer_empty = package_resources.skills.is_empty()
        && package_resources.templates.is_empty()
        && package_resources.themes.is_empty()
        && package_resources.errors.is_empty();
    let has_post_processing = !hooks.resource_filters.is_empty() || hooks.resource_policy.is_some();
    if extensions.is_none() && layer_empty && !has_post_processing {
        return base;
    }
    let mut options = ResourceMergeOptions::new(base)
        .with_package_resources(package_resources)
        .with_discovery_context(resource_discovery_context(workspace, config, config_dir));
    options.filters = hooks.resource_filters.clone();
    options.policy = hooks.resource_policy.clone();
    match extensions {
        Some(extensions) => extensions.merge_resources(options),
        None => crate::extensions::merge_resources_blocking(None, options),
    }
}

pub(crate) struct ExtensionLoadInputs<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) config: &'a crate::config::RuntimeConfig,
    pub(crate) catalog: &'a loom_providers::ModelCatalog,
    pub(crate) services: &'a crate::services::SessionServices,
    pub(crate) store: Arc<dyn loom_session::SessionStore>,
    pub(crate) session_id: String,
    pub(crate) session_id_shared: Arc<std::sync::Mutex<String>>,
    pub(crate) extension_runtime: Option<&'a ExtensionRuntime>,
    #[cfg(feature = "app-server")]
    pub(crate) extension_ui_slot: &'a ExtensionUiSlot,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) scope: ExecutionScope,
    pub(crate) hooks: &'a super::RuntimeHooks,
}

fn build_host_request(
    inputs: &ExtensionLoadInputs<'_>,
    capabilities: HostCapabilities,
    package_dirs: Vec<PathBuf>,
) -> (ExtensionHostRequest, Arc<ExtensionBusSink>) {
    let bus_sink = Arc::new(ExtensionBusSink::new());
    let cache_sink: Arc<dyn loom_ext::CacheSink> =
        Arc::new(ExtensionCacheSink::new(inputs.services.layout()));
    let mut request = ExtensionHostRequest::new(
        inputs.services.layout().clone(),
        inputs.scope.clone(),
        capabilities,
    )
    .with_session_id(inputs.session_id.clone())
    .with_extension_configs(inputs.config.extension_configs())
    .with_package_dirs(package_dirs)
    .with_workspace_trusted(inputs.config.trust_project)
    .with_model_catalog(model_catalog_json(inputs.catalog))
    .with_bus_sink(bus_sink.clone())
    .with_cache_sink(cache_sink);
    #[cfg(feature = "app-server")]
    {
        request = request.with_ui_broker(Arc::new(SessionExtensionUiBroker::new(
            inputs.extension_ui_slot.clone(),
            inputs.session_id_shared.clone(),
        )));
    }
    if let Some(runtime) = inputs.extension_runtime {
        request = request
            .with_entry_sink(Arc::new(SessionEntrySink::new(
                inputs.store.clone(),
                inputs.session_id_shared.clone(),
                runtime.clone(),
            )))
            .with_ui_descriptor_sink(Arc::new(runtime.clone()))
            .with_input_sink(Arc::new(runtime.clone()))
            .with_model_job_sink(Arc::new(runtime.clone()))
            .with_nested_tool_executor(Arc::new(runtime.clone()))
            .with_session_control_sink(Arc::new(runtime.clone()));
    }
    (request, bus_sink)
}

enum HostSource {
    Factory(Arc<dyn ExtensionHostFactory>),
    Preloaded {
        host: Arc<dyn ExtensionRuntimeHost>,
        provider: Option<Arc<dyn super::SessionExtensionProvider>>,
    },
    ProviderOnly(Arc<dyn super::SessionExtensionProvider>),
    None,
}

fn discover_packages(
    inputs: &ExtensionLoadInputs<'_>,
    capabilities: &HostCapabilities,
) -> (Vec<PathBuf>, ResourceSet, Vec<SubagentDefinition>) {
    #[cfg(feature = "packages")]
    {
        let layer = discover_package_layer_for(
            inputs.services.layout(),
            inputs.config,
            &inputs.resources,
            capabilities.clone(),
            inputs.services.package_validator(),
            extra_package_dirs(inputs.hooks),
        );
        (layer.dirs, layer.resources, layer.subagents)
    }
    #[cfg(not(feature = "packages"))]
    {
        let _ = (inputs, capabilities);
        (Vec::new(), ResourceSet::default(), Vec::new())
    }
}

/// Loads a host-injected extension host factory or adopts a preloaded host as
/// a first-class session host, merging package/extension resources. Disabled
/// sessions and config-disabled hosts return no host, perform no package
/// discovery, and make no extension host calls.
pub(crate) fn load_session_extensions(
    inputs: ExtensionLoadInputs<'_>,
) -> Result<LoadedSessionExtensions, LoomError> {
    if inputs.services.extensions_disabled() || !inputs.config.extensions_host_enabled() {
        let resources = merge_session_resources(
            inputs.workspace,
            inputs.config,
            inputs.services.config_dir(),
            None,
            inputs.resources.as_ref().clone(),
            ResourceSet::default(),
            inputs.hooks,
        );
        return Ok(LoadedSessionExtensions {
            extensions: None,
            host: None,
            provider: None,
            resources: Arc::new(resources),
            subagents: Vec::new(),
        });
    }

    let factory = inputs.services.extension_host_factory();
    let preloaded_host = inputs.hooks.extension_host.clone();
    let preloaded_provider = inputs.hooks.extension_provider.clone();
    if factory.is_some() && (preloaded_host.is_some() || preloaded_provider.is_some()) {
        return Err(LoomError::new(
            ErrorKind::Config,
            "extension host conflict: session options supply a factory while runtime hooks supply an extension host or provider",
        ));
    }

    let host_source = if let Some(factory) = factory {
        HostSource::Factory(factory)
    } else {
        match (preloaded_host, preloaded_provider) {
            (Some(host), Some(provider)) => match provider.extension_host() {
                Some(provider_host) if Arc::ptr_eq(&host, &provider_host) => {
                    HostSource::Preloaded {
                        host,
                        provider: Some(provider),
                    }
                }
                Some(_) => {
                    return Err(LoomError::new(
                        ErrorKind::Config,
                        "extension host conflict: runtime hooks host and provider reference different extension hosts",
                    ));
                }
                None => {
                    return Err(LoomError::new(
                        ErrorKind::Config,
                        "extension host conflict: runtime hooks supply a host and an unrelated extension provider",
                    ));
                }
            },
            (Some(host), None) => HostSource::Preloaded {
                host,
                provider: None,
            },
            (None, Some(provider)) => match provider.extension_host() {
                Some(host) => HostSource::Preloaded {
                    host,
                    provider: Some(provider),
                },
                None => HostSource::ProviderOnly(provider),
            },
            (None, None) => HostSource::None,
        }
    };

    let capabilities = host_capabilities(
        &inputs.resources,
        inputs.hooks,
        inputs.services.extension_features(),
        inputs.services.custom_permission_modes(),
    );
    // Discover pure-resource packages even when no extension host factory is installed.
    let (package_dirs, package_resources, subagents) = discover_packages(&inputs, &capabilities);

    let (extensions, host, provider) = match host_source {
        HostSource::ProviderOnly(provider) => (None, None, Some(provider)),
        HostSource::None => (None, None, None),
        HostSource::Factory(factory) => {
            let (request, bus_sink) = build_host_request(&inputs, capabilities, package_dirs);
            let extensions = SessionExtensions::load(Some(factory), request)?;
            let host = extensions.host_arc();
            if let Some(host) = &host {
                bus_sink.set_host(host.clone());
            }
            let provider = host.clone().map(|host| {
                Arc::new(super::HostExtensionProvider::new(
                    host,
                    inputs.scope.clone(),
                )) as Arc<dyn super::SessionExtensionProvider>
            });
            (Some(extensions), host, provider)
        }
        HostSource::Preloaded { host, provider } => {
            let (request, bus_sink) = build_host_request(&inputs, capabilities, package_dirs);
            let extensions = SessionExtensions::from_host(host.clone(), request);
            bus_sink.set_host(host.clone());
            let provider = provider.unwrap_or_else(|| {
                Arc::new(super::HostExtensionProvider::new(
                    host.clone(),
                    inputs.scope.clone(),
                )) as Arc<dyn super::SessionExtensionProvider>
            });
            (Some(extensions), Some(host), Some(provider))
        }
    };
    let mut merged = merge_session_resources(
        inputs.workspace,
        inputs.config,
        inputs.services.config_dir(),
        extensions.as_ref(),
        inputs.resources.as_ref().clone(),
        package_resources,
        inputs.hooks,
    );
    append_policy_diagnostics(&mut merged, inputs.hooks);
    Ok(LoadedSessionExtensions {
        host,
        provider,
        resources: Arc::new(merged),
        extensions,
        subagents,
    })
}
