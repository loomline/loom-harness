//! Extension host loading bound to the session store so extension runtimes can
//! persist custom entries and see the coding agent's capabilities.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_core::{
    Hook, HookRegistry, LoomError, Middleware, ModelProvider, PermissionMode, Tool, ToolOrigin,
};
use loom_ext::extension_session::{ExtensionRuntime, SessionEntrySink};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, ExecutionScope, ExtensionHostFactory, ExtensionHostRequest,
    ExtensionRuntimeHost,
};
use loom_protocol::results::{CommandInfo, CommandKind, ExtensionInfo};
use loom_providers::{ApiKeyStore, RequestHeaderHook};
use loom_resources::{
    PromptTemplate, ResourceDiscoveryContext, ResourceSet, ResourceSource, Skill,
    apply_discovery_hooks,
};
use loom_session::SessionStore;

use crate::builtins::{BUILTIN_SOURCE, BuiltinSet};
use crate::config::{self, Config, ResolvedModel};
use crate::packages;

pub(crate) type Extensions = Option<Arc<dyn ExtensionRuntimeHost>>;

/// Build the initial root execution scope before a session object exists.
pub(crate) fn initial_main_scope(
    session_id: &str,
    model: &str,
    permission_mode: &PermissionMode,
    plan_mode: bool,
    trigger: &str,
) -> ExecutionScope {
    ExecutionScope {
        session_id: session_id.to_string(),
        agent_id: session_id.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some(model.to_string()),
        trigger: Some(trigger.to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::from([
            (
                "permission_mode".to_string(),
                serde_json::Value::String(permission_mode.as_str().to_string()),
            ),
            ("plan_mode".to_string(), serde_json::Value::Bool(plan_mode)),
        ]),
    }
}

pub(crate) fn model_catalog_json(catalog: &loom_providers::ModelCatalog) -> serde_json::Value {
    let models: Vec<_> = catalog.iter().cloned().collect();
    serde_json::to_value(models).unwrap_or(serde_json::Value::Null)
}

/// Session-independent portion of an extension host request shared by session
/// loading and reload previews.
pub(crate) fn extension_host_request(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    resources: &ResourceSet,
    package_dirs: &[PathBuf],
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
) -> ExtensionHostRequest {
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    ExtensionHostRequest::new(
        layout,
        scope.clone(),
        packages::host_capabilities(resources),
    )
    .with_extension_configs(config.extensions.clone())
    .with_package_dirs(package_dirs.to_vec())
    .with_workspace_trusted(config.trust_project)
    .with_session_id(scope.session_id.clone())
    .with_model_catalog(model_catalog_json(catalog))
}

pub(crate) struct SessionExtensions {
    pub(crate) extensions: Extensions,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) package_dirs: Vec<PathBuf>,
    pub(crate) package_subagents: Vec<loom_subagent::SubagentDefinition>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn load_extensions(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    runtime: ExtensionRuntime,
    resources: &ResourceSet,
    package_dirs: &[PathBuf],
    ui_slot: crate::extension_ui::ExtensionUiSlot,
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
    factory: Option<&Arc<dyn ExtensionHostFactory>>,
) -> Result<Extensions, LoomError> {
    let Some(factory) = factory else {
        return Ok(None);
    };
    let ui_broker = Arc::new(crate::extension_ui::SessionExtensionUiBroker::new(
        ui_slot,
        session_id.clone(),
    ));
    let entry_sink = Arc::new(SessionEntrySink::new(store, session_id, runtime.clone()));
    let input_sink: Arc<dyn loom_ext::RuntimeInputSink> = Arc::new(runtime.clone());
    let job_sink: Arc<dyn loom_ext::ModelJobSink> = Arc::new(runtime.clone());
    let nested_executor: Arc<dyn loom_ext::NestedToolExecutor> = Arc::new(runtime.clone());
    let ui_descriptor_sink: Arc<dyn loom_ext::UiDescriptorSink> = Arc::new(runtime.clone());
    let session_control_sink: Arc<dyn loom_ext::SessionControlSink> = Arc::new(runtime);
    let bus_sink = Arc::new(crate::extension_ecosystem::ExtensionBusSink::new());
    let cache_sink: Arc<dyn loom_ext::CacheSink> = Arc::new(
        crate::extension_ecosystem::ExtensionCacheSink::new(workspace),
    );
    let request = extension_host_request(
        workspace,
        config,
        config_dir,
        resources,
        package_dirs,
        scope,
        catalog,
    )
    .with_entry_sink(entry_sink)
    .with_ui_broker(ui_broker)
    .with_input_sink(input_sink)
    .with_model_job_sink(job_sink)
    .with_nested_tool_executor(nested_executor)
    .with_ui_descriptor_sink(ui_descriptor_sink)
    .with_session_control_sink(session_control_sink)
    .with_bus_sink(bus_sink.clone())
    .with_cache_sink(cache_sink);
    let host = factory.create(request)?;
    bus_sink.set_host(host.clone());
    Ok(Some(host))
}

fn merge_bundled_resources(base: &ResourceSet, bundled: &ResourceSet) -> ResourceSet {
    let mut merged = base.clone();
    for skill in &bundled.skills {
        if let Some(existing) = merged
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill.clone();
        } else {
            merged.skills.push(skill.clone());
        }
    }
    for template in &bundled.templates {
        if let Some(existing) = merged
            .templates
            .iter_mut()
            .find(|existing| existing.name == template.name)
        {
            *existing = template.clone();
        } else {
            merged.templates.push(template.clone());
        }
    }
    for theme in &bundled.themes {
        if let Some(existing) = merged
            .themes
            .iter_mut()
            .find(|existing| existing.name == theme.name)
        {
            *existing = theme.clone();
        } else {
            merged.themes.push(theme.clone());
        }
    }
    merged.errors.extend(bundled.errors.iter().cloned());
    merged.skills.sort_by(|a, b| a.name.cmp(&b.name));
    merged.templates.sort_by(|a, b| a.name.cmp(&b.name));
    merged.themes.sort_by(|a, b| a.name.cmp(&b.name));
    merged
}

/// Merge package bundled resources and extension-registered skills and
/// templates into the resources visible to the session. Package entries
/// override disk resources and extension entries override both; all lists stay
/// sorted by name for deterministic prompt metadata and command listings.
pub(crate) fn merge_extension_resources(
    extensions: &Extensions,
    bundled: &ResourceSet,
    base: &ResourceSet,
    config: &Config,
    workspace: &Path,
    config_dir: &Path,
) -> Arc<ResourceSet> {
    let mut merged = merge_bundled_resources(base, bundled);
    let mut hooks = Vec::new();
    if let Some(host) = extensions.as_ref() {
        let snapshot = host.snapshot();
        for skill in snapshot.skills() {
            let entry = Skill {
                name: skill.name.clone(),
                description: skill.description,
                body: skill.instructions,
                source: ResourceSource::Project,
                path: PathBuf::from(format!("extension:{}", skill.name)),
            };
            if let Some(existing) = merged
                .skills
                .iter_mut()
                .find(|existing| existing.name == entry.name)
            {
                *existing = entry;
            } else {
                merged.skills.push(entry);
            }
        }
        for template in snapshot.templates() {
            let entry = PromptTemplate {
                name: template.name.clone(),
                description: (!template.description.is_empty()).then_some(template.description),
                body: template.template,
                source: ResourceSource::Project,
                path: PathBuf::from(format!("extension:{}", template.name)),
            };
            if let Some(existing) = merged
                .templates
                .iter_mut()
                .find(|existing| existing.name == entry.name)
            {
                *existing = entry;
            } else {
                merged.templates.push(entry);
            }
        }
        merged.skills.sort_by(|a, b| a.name.cmp(&b.name));
        merged.templates.sort_by(|a, b| a.name.cmp(&b.name));
        hooks = host.resource_discovery_hooks();
    }
    let filter = config::resource_filters(config).unwrap_or_default();
    let context = ResourceDiscoveryContext {
        workspace: workspace.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        project_trusted: config.trust_project,
    };
    // Discovery hooks see package and registered resources as their base so
    // a dynamic contribution can override any same-named resource; the final
    // filter pass applies config filters to contributions too.
    merged = futures::executor::block_on(apply_discovery_hooks(merged, &hooks, &context, &filter));
    crate::builtin_policy::apply_resource_policy(&mut merged, config);
    Arc::new(merged)
}

/// Loads installed package resources and the extension host for a session.
#[allow(clippy::too_many_arguments)]
pub(crate) fn load_session_extensions(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    runtime: ExtensionRuntime,
    base_resources: &ResourceSet,
    ui_slot: crate::extension_ui::ExtensionUiSlot,
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
    factory: Option<&Arc<dyn ExtensionHostFactory>>,
    bundled_goal: bool,
) -> Result<SessionExtensions, LoomError> {
    crate::context_files::record_workspace_trust(workspace, config.trust_project);
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    let layer = match factory {
        Some(_) => packages::discover_package_layer_with_base_and_bundled(
            &layout,
            config,
            base_resources,
            bundled_goal,
        ),
        None => packages::PackageLayer::default(),
    };
    let mut capability_resources = merge_bundled_resources(base_resources, &layer.resources);
    crate::builtin_policy::apply_resource_policy(&mut capability_resources, config);
    let extensions = load_extensions(
        workspace,
        config,
        config_dir,
        store,
        session_id,
        runtime,
        &capability_resources,
        &layer.dirs,
        ui_slot,
        scope,
        catalog,
        factory,
    )?;
    let resources = merge_extension_resources(
        &extensions,
        &layer.resources,
        base_resources,
        config,
        workspace,
        config_dir,
    );
    Ok(SessionExtensions {
        extensions,
        resources,
        package_dirs: layer.dirs,
        package_subagents: layer.subagents,
    })
}

/// Rebuilds the host when the installed package set changed, or reloads it when
/// a watched file changed. Returns refreshed resources when a reload happened.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reload_session_extensions(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    runtime: ExtensionRuntime,
    base_resources: &ResourceSet,
    current_resources: &ResourceSet,
    extensions: &mut Extensions,
    package_dirs: &mut Vec<PathBuf>,
    ui_slot: crate::extension_ui::ExtensionUiSlot,
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
    factory: Option<&Arc<dyn ExtensionHostFactory>>,
    bundled_goal: bool,
) -> Result<Option<(Arc<ResourceSet>, Vec<loom_subagent::SubagentDefinition>)>, LoomError> {
    crate::context_files::record_workspace_trust(workspace, config.trust_project);
    let Some(factory) = factory else {
        return Ok(None);
    };
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    let layer = packages::discover_package_layer_with_base_and_bundled(
        &layout,
        config,
        base_resources,
        bundled_goal,
    );
    let dirs_changed = layer.dirs != *package_dirs;
    let reloaded = if dirs_changed {
        let mut capability_resources = merge_bundled_resources(base_resources, &layer.resources);
        crate::builtin_policy::apply_resource_policy(&mut capability_resources, config);
        let host_capabilities = packages::host_capabilities(&capability_resources);
        if let Some(host) = extensions.as_ref() {
            host.reload_with_package_dirs(layer.dirs.clone(), Some(host_capabilities));
        } else {
            *extensions = load_extensions(
                workspace,
                config,
                config_dir,
                store,
                session_id,
                runtime,
                &capability_resources,
                &layer.dirs,
                ui_slot,
                scope,
                catalog,
                Some(factory),
            )?;
        }
        *package_dirs = layer.dirs.clone();
        true
    } else if let Some(host) = extensions.as_ref() {
        host.reload_if_changed()
    } else {
        false
    };
    let refreshed = merge_extension_resources(
        extensions,
        &layer.resources,
        base_resources,
        config,
        workspace,
        config_dir,
    );
    if !reloaded && refreshed.as_ref() == current_resources {
        return Ok(None);
    }
    Ok(Some((refreshed, layer.subagents)))
}

/// Build protocol command listings from built-in and extension commands and
/// session resources. External extension commands override same-named built-in
/// commands, and extension commands take precedence over skills and templates
/// of the same name, matching REPL slash-command resolution.
pub(crate) fn extension_command_infos(
    builtins: &BuiltinSet,
    extensions: &Extensions,
    resources: &ResourceSet,
    config: &Config,
) -> Vec<CommandInfo> {
    let disabled = config.disabled_builtins();
    let mut commands: Vec<CommandInfo> = builtins
        .snapshot()
        .commands()
        .into_iter()
        .filter(|command| !disabled.is_command(&command.name))
        .map(|command| CommandInfo {
            name: command.name,
            description: command.description,
            kind: CommandKind::Extension,
            source: Some(BUILTIN_SOURCE.to_string()),
            argument_hint: None,
        })
        .collect();
    commands.extend(crate::commands::coding_command_infos(&disabled));
    if let Some(host) = extensions.as_ref() {
        for command in host.commands() {
            let info = CommandInfo {
                name: command.name,
                description: command.description,
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
            };
            if let Some(slot) = commands
                .iter_mut()
                .find(|existing| existing.name == info.name)
            {
                *slot = info;
            } else {
                commands.push(info);
            }
        }
    }
    for skill in &resources.skills {
        commands.push(CommandInfo {
            name: skill.name.clone(),
            description: skill.description.clone(),
            kind: CommandKind::Skill,
            source: Some(format!("skills/{}", skill.name)),
            argument_hint: None,
        });
    }
    for template in &resources.templates {
        commands.push(CommandInfo {
            name: template.name.clone(),
            description: template.description.clone().unwrap_or_default(),
            kind: CommandKind::Template,
            source: None,
            argument_hint: None,
        });
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands.dedup_by(|later, first| later.name == first.name);
    commands
}

/// Map loaded built-in and external extension metadata and the host generation
/// to protocol types. Built-in metadata always precedes external metadata.
pub(crate) fn extension_infos(
    builtins: &BuiltinSet,
    extensions: &Extensions,
) -> (u64, Vec<ExtensionInfo>) {
    let mut infos = builtins.infos().to_vec();
    if let Some(host) = extensions.as_ref() {
        let generation = host.generation();
        infos.extend(host.extensions().into_iter().map(|info| {
            ExtensionInfo {
                name: info.name,
                version: info.version,
                source: Some(info.source),
                api_version: info.api_version,
                capabilities: info.capabilities,
                errors: info
                    .errors
                    .into_iter()
                    .map(|error| error.to_string())
                    .collect(),
            }
        }));
        return (generation, infos);
    }
    (builtins.generation(), infos)
}

/// Provider selection before built-ins exist (session construction) or when
/// the extension host changed ahead of the next built-in rebuild: an external
/// provider with the configured name wins over config-defined providers.
pub(crate) fn select_provider_lua(
    extensions: &Extensions,
    config: &Config,
    resolved: &ResolvedModel,
    api_key_store: &dyn ApiKeyStore,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    if let Some(host) = extensions.as_ref()
        && let Some((_, provider)) = host
            .providers()
            .into_iter()
            .find(|(name, _)| name == &resolved.provider)
    {
        return Ok(provider);
    }
    config
        .disabled_builtins()
        .ensure_provider_enabled(&resolved.provider)?;
    config::build_provider_with_api_key_store_and_header_hook(
        config,
        resolved,
        api_key_store,
        header_hook,
    )
}

pub(crate) fn select_provider(
    builtins: &BuiltinSet,
    extensions: &Extensions,
    config: &Config,
    resolved: &ResolvedModel,
    api_key_store: &dyn ApiKeyStore,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    if let Some(host) = extensions.as_ref()
        && let Some((_, provider)) = host
            .providers()
            .into_iter()
            .find(|(name, _)| name == &resolved.provider)
    {
        return Ok(provider);
    }
    config
        .disabled_builtins()
        .ensure_provider_enabled(&resolved.provider)?;
    if let Some((_, provider)) = builtins
        .snapshot()
        .providers()
        .into_iter()
        .find(|(name, _)| name == &resolved.provider)
    {
        return Ok(provider);
    }
    config::build_provider_with_api_key_store_and_header_hook(
        config,
        resolved,
        api_key_store,
        header_hook,
    )
}

/// Subagent definitions registered by loaded extensions.
pub(crate) fn extension_subagents(
    extensions: &Extensions,
) -> Vec<loom_subagent::SubagentDefinition> {
    if let Some(host) = extensions.as_ref() {
        let snapshot = host.snapshot();
        return loom_subagent::subagent_definitions(snapshot.as_ref());
    }
    Vec::new()
}

/// Subagent definitions contributed by linked/installed packages and loaded
/// extensions. Package definitions sit below extension definitions so a
/// same-named script registration can replace them; config definitions are
/// layered later by [`crate::config::build_subagent_registry`].
pub(crate) fn merged_subagent_definitions(
    extensions: &Extensions,
    package_subagents: &[loom_subagent::SubagentDefinition],
) -> Vec<loom_subagent::SubagentDefinition> {
    let mut definitions = package_subagents.to_vec();
    definitions.extend(extension_subagents(extensions));
    definitions
}

/// Merged built-in and external extension tools plus the names supplied by
/// extension or MCP layers. Names in `non_builtin_names` are not owned by the
/// built-in layer even when they replace a built-in tool of the same name.
pub(crate) struct ExtensionToolSet {
    pub(crate) tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    pub(crate) non_builtin_names: HashSet<String>,
}

/// Built-in extension tools with external extension tools merged on top.
/// A later external registration with the same name replaces a replaceable
/// built-in tool in place; new external tools append after built-ins. External
/// and MCP tools cannot claim a non-replaceable built-in name.
pub(crate) fn extension_tools(
    builtins: &BuiltinSet,
    extensions: &Extensions,
    scope: &ExecutionScope,
) -> ExtensionToolSet {
    let mut tools = builtins.tools_with_origins();
    tools.retain(|(tool, origin)| {
        *origin == ToolOrigin::Builtin
            || crate::builtin_policy::allows_external_registration(
                crate::builtin_policy::BuiltinKind::Tool,
                tool.name(),
            )
    });
    let mut non_builtin_names: HashSet<String> =
        builtins.mcp_tool_names().iter().cloned().collect();
    if let Some(host) = extensions.as_ref() {
        for (tool, origin) in host.scoped(scope.clone()).tools_with_origins() {
            if !crate::builtin_policy::allows_external_registration(
                crate::builtin_policy::BuiltinKind::Tool,
                tool.name(),
            ) {
                continue;
            }
            non_builtin_names.insert(tool.name().to_string());
            if let Some(slot) = tools
                .iter_mut()
                .find(|(existing, _)| existing.name() == tool.name())
            {
                *slot = (tool, origin);
            } else {
                tools.push((tool, origin));
            }
        }
    }
    ExtensionToolSet {
        tools,
        non_builtin_names,
    }
}

/// Built-in hooks first (context files, plan prompt), then external extension
/// hooks so scripts observe the fully assembled prompt sections.
pub(crate) fn extension_hooks(
    builtins: &BuiltinSet,
    extensions: &Extensions,
    scope: &ExecutionScope,
) -> HookRegistry {
    let mut hooks = HookRegistry::new();
    for hook in builtins.hooks() {
        hooks.add(hook);
    }
    if let Some(host) = extensions.as_ref() {
        for hook in host.scoped(scope.clone()).hooks() {
            hooks.add(hook);
        }
    }
    hooks
}

/// Hooks inherited by child sessions: built-in and external extension hooks
/// except the workspace-bound context hook, which each child rebuilds for its
/// own workspace.
pub(crate) fn builtin_shared_hooks(builtins: &BuiltinSet) -> HookRegistry {
    let mut hooks = HookRegistry::new();
    let context_hook: Option<Arc<dyn Hook>> =
        builtins.context_hook().map(|hook| hook as Arc<dyn Hook>);
    for hook in builtins.hooks() {
        if context_hook
            .as_ref()
            .is_some_and(|context| Arc::ptr_eq(&hook, context))
        {
            continue;
        }
        hooks.add(hook);
    }
    hooks
}

/// Extension-provided hooks only, scoped to an execution scope.
pub(crate) fn extension_only_hooks(
    extensions: &Extensions,
    scope: &ExecutionScope,
) -> HookRegistry {
    let mut hooks = HookRegistry::new();
    if let Some(host) = extensions.as_ref() {
        for hook in host.scoped(scope.clone()).hooks() {
            hooks.add(hook);
        }
    }
    hooks
}

/// Registered external extension middlewares in registration order, appended
/// innermost after the built-in middleware chain.
pub(crate) fn extension_middlewares(
    extensions: &Extensions,
    scope: &ExecutionScope,
) -> Vec<Arc<dyn Middleware>> {
    if let Some(host) = extensions.as_ref() {
        return host.scoped(scope.clone()).middlewares();
    }
    Vec::new()
}
