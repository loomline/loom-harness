//! Extension host loading bound to the session store so Lua scripts can
//! persist custom entries and see the coding agent's capabilities.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_core::{
    Hook, HookRegistry, LoomError, Middleware, ModelProvider, PermissionMode, Tool, ToolOrigin,
};
use loom_ext::{AgentKind, BackgroundWorkSummary, ExecutionScope};
use loom_protocol::results::{CommandInfo, CommandKind, ExtensionInfo};
use loom_providers::{ApiKeyStore, RequestHeaderHook};
#[cfg(feature = "scripting")]
use loom_resources::{PromptTemplate, ResourceSource, Skill};
use loom_resources::{ResourceDiscoveryContext, ResourceSet, apply_discovery_hooks};
use loom_session::SessionStore;

use crate::builtins::{BUILTIN_SOURCE, BuiltinSet};
use crate::config::{self, Config, ResolvedModel};
use crate::packages;

#[cfg(feature = "scripting")]
pub(crate) type Extensions = Option<Arc<loom_script::ExtensionHost>>;
#[cfg(not(feature = "scripting"))]
#[derive(Clone)]
pub(crate) struct Extensions;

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

/// Session-backed entry sink shared by extension contexts: attributes custom
/// entries and state to their owning extension and forwards state updates to
/// the runtime's protocol queue.
#[cfg(any(feature = "scripting", test))]
pub(crate) struct SessionEntrySink {
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) session_id: Arc<Mutex<String>>,
    pub(crate) runtime: crate::extension_runtime::ExtensionRuntime,
}

#[cfg(any(feature = "scripting", test))]
impl SessionEntrySink {
    pub(crate) fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
        runtime: crate::extension_runtime::ExtensionRuntime,
    ) -> Self {
        Self {
            store,
            session_id,
            runtime,
        }
    }

    fn session_id(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(any(feature = "scripting", test))]
impl loom_ext::EntrySink for SessionEntrySink {
    fn append_entry(&self, namespace: &str, data: serde_json::Value) -> Result<String, LoomError> {
        let session_id = self.session_id();
        let entry = self
            .store
            .append(
                &session_id,
                loom_session::EntryKind::Custom {
                    namespace: Some(format!("extension:{namespace}")),
                    data,
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension entry: {e}")))?;
        Ok(entry.id)
    }

    fn append_extension_entry(
        &self,
        extension: &str,
        namespace: &str,
        data: serde_json::Value,
    ) -> Result<String, LoomError> {
        if extension.trim().is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "extension id must not be empty",
            ));
        }
        if namespace.is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "entry namespace must not be empty",
            ));
        }
        let session_id = self.session_id();
        let entry = self
            .store
            .append(
                &session_id,
                loom_session::EntryKind::Custom {
                    namespace: Some(loom_session::extension_namespace(extension, namespace)),
                    data,
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension entry: {e}")))?;
        Ok(entry.id)
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: serde_json::Value,
        status: Option<loom_ext::ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        if extension.trim().is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "extension id must not be empty",
            ));
        }
        if key.is_empty() {
            return Err(LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "state key must not be empty",
            ));
        }
        let session_id = self.session_id();
        let entry = self
            .store
            .append(
                &session_id,
                loom_session::EntryKind::ExtensionState {
                    extension: extension.to_string(),
                    key: key.to_string(),
                    value,
                    status: crate::extension_runtime::to_session_status(status),
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension state: {e}")))?;
        if let Ok(session) = self.store.load(&session_id)
            && let Ok(states) = loom_session::extension_states(&session)
            && let Some(snapshot) = states
                .into_iter()
                .find(|snapshot| snapshot.extension == extension && snapshot.key == key)
        {
            self.runtime
                .push_state_update(crate::extension_runtime::to_protocol_snapshot(snapshot));
            self.runtime.wake();
        }
        Ok(entry.id)
    }

    fn read_entries(
        &self,
        extension: &str,
        namespace: Option<&str>,
        after: Option<&str>,
    ) -> Result<Vec<loom_ext::ExtensionReadEntry>, LoomError> {
        let session_id = self.session_id();
        let session = self.store.load(&session_id)?;
        let entries = loom_session::read_extension_entries(&session, extension, namespace, after)?;
        Ok(entries
            .into_iter()
            .map(|entry| match entry {
                loom_session::ExtensionReadEntry::Custom {
                    entry_id,
                    namespace,
                    data,
                } => loom_ext::ExtensionReadEntry::Custom {
                    entry_id,
                    namespace,
                    data,
                },
                loom_session::ExtensionReadEntry::State {
                    entry_id,
                    key,
                    revision,
                    value,
                    status,
                } => loom_ext::ExtensionReadEntry::State {
                    entry_id,
                    key,
                    revision,
                    value,
                    status: crate::extension_runtime::to_extension_status(status),
                },
                loom_session::ExtensionReadEntry::Content {
                    entry_id,
                    custom_type,
                    visibility,
                    provenance,
                    content,
                } => loom_ext::ExtensionReadEntry::Content {
                    entry_id,
                    custom_type,
                    visibility: ext_content_visibility(visibility),
                    provenance,
                    content,
                },
            })
            .collect())
    }

    fn session_messages(&self, _extension: &str) -> Result<Vec<loom_core::Message>, LoomError> {
        let session_id = self.session_id();
        let session = self.store.load(&session_id)?;
        session.project()
    }

    fn append_extension_content(
        &self,
        extension: &str,
        custom_type: &str,
        visibility: loom_ext::ExtensionContentVisibility,
        provenance: loom_core::MessageProvenance,
        content: Vec<loom_core::ContentBlock>,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        let entry = loom_session::append_extension_content(
            self.store.as_ref(),
            &session_id,
            extension,
            custom_type,
            session_content_visibility(visibility),
            provenance,
            content,
        )?;
        Ok(entry.id)
    }

    fn set_session_name(&self, _extension: &str, name: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::set_session_name(self.store.as_ref(), &session_id, name)?.id)
    }

    fn clear_session_name(&self, _extension: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::clear_session_name(self.store.as_ref(), &session_id)?.id)
    }

    fn add_session_label(&self, _extension: &str, label: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::add_session_label(self.store.as_ref(), &session_id, label)?.id)
    }

    fn remove_session_label(&self, _extension: &str, label: &str) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::remove_session_label(self.store.as_ref(), &session_id, label)?.id)
    }

    fn set_session_bookmark(
        &self,
        _extension: &str,
        entry_id: &str,
        label: Option<&str>,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(
            loom_session::set_session_bookmark(self.store.as_ref(), &session_id, entry_id, label)?
                .id,
        )
    }

    fn remove_session_bookmark(
        &self,
        _extension: &str,
        entry_id: &str,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::remove_session_bookmark(self.store.as_ref(), &session_id, entry_id)?.id)
    }

    fn append_session_metadata(
        &self,
        _extension: &str,
        namespace: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(loom_session::set_session_metadata(
            self.store.as_ref(),
            &session_id,
            namespace,
            key,
            value,
        )?
        .id)
    }

    fn remove_session_metadata(
        &self,
        _extension: &str,
        namespace: &str,
        key: &str,
    ) -> Result<String, LoomError> {
        let session_id = self.session_id();
        Ok(
            loom_session::remove_session_metadata(
                self.store.as_ref(),
                &session_id,
                namespace,
                key,
            )?
            .id,
        )
    }

    fn read_session_name(&self, _extension: &str) -> Result<Option<String>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_name(&session))
    }

    fn read_session_labels(&self, _extension: &str) -> Result<Vec<String>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_labels(&session))
    }

    fn read_session_bookmarks(
        &self,
        _extension: &str,
    ) -> Result<Vec<loom_ext::SessionBookmarkInfo>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_bookmarks(&session)
            .into_iter()
            .map(|bookmark| loom_ext::SessionBookmarkInfo {
                entry_id: bookmark.entry_id,
                label: bookmark.label,
            })
            .collect())
    }

    fn read_session_metadata(
        &self,
        _extension: &str,
        namespace: &str,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, LoomError> {
        let session = self.load()?;
        Ok(loom_session::session_metadata(&session, namespace))
    }
}

#[cfg(any(feature = "scripting", test))]
impl SessionEntrySink {
    fn load(&self) -> Result<loom_session::Session, LoomError> {
        self.store.load(&self.session_id())
    }
}

#[cfg(any(feature = "scripting", test))]
fn ext_content_visibility(
    visibility: loom_session::ExtensionContentVisibility,
) -> loom_ext::ExtensionContentVisibility {
    match visibility {
        loom_session::ExtensionContentVisibility::ModelOnly => {
            loom_ext::ExtensionContentVisibility::ModelOnly
        }
        loom_session::ExtensionContentVisibility::UserOnly => {
            loom_ext::ExtensionContentVisibility::UserOnly
        }
        loom_session::ExtensionContentVisibility::Both => {
            loom_ext::ExtensionContentVisibility::Both
        }
    }
}

#[cfg(any(feature = "scripting", test))]
fn session_content_visibility(
    visibility: loom_ext::ExtensionContentVisibility,
) -> loom_session::ExtensionContentVisibility {
    match visibility {
        loom_ext::ExtensionContentVisibility::ModelOnly => {
            loom_session::ExtensionContentVisibility::ModelOnly
        }
        loom_ext::ExtensionContentVisibility::UserOnly => {
            loom_session::ExtensionContentVisibility::UserOnly
        }
        loom_ext::ExtensionContentVisibility::Both => {
            loom_session::ExtensionContentVisibility::Both
        }
    }
}

#[cfg(feature = "scripting")]
fn model_catalog_json(catalog: &loom_providers::ModelCatalog) -> serde_json::Value {
    let models: Vec<_> = catalog.iter().cloned().collect();
    serde_json::to_value(models).unwrap_or(serde_json::Value::Null)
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
    runtime: crate::extension_runtime::ExtensionRuntime,
    resources: &ResourceSet,
    package_dirs: &[PathBuf],
    ui_slot: crate::extension_ui::ExtensionUiSlot,
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
) -> Extensions {
    #[cfg(feature = "scripting")]
    {
        let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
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
        let options = loom_script::ExtensionOptions::default()
            .with_entry_sink(entry_sink)
            .with_ui_broker(ui_broker)
            .with_input_sink(input_sink)
            .with_model_job_sink(job_sink)
            .with_nested_tool_executor(nested_executor)
            .with_ui_descriptor_sink(ui_descriptor_sink)
            .with_session_control_sink(session_control_sink)
            .with_bus_sink(bus_sink.clone())
            .with_cache_sink(cache_sink)
            .with_extension_configs(config.extensions.clone())
            .with_host_capabilities(packages::host_capabilities(resources))
            .with_package_dirs(package_dirs.to_vec())
            .with_workspace_trusted(config.trust_project)
            .with_scope(scope.clone())
            .with_session_id(scope.session_id.clone())
            .with_model_catalog(model_catalog_json(catalog));
        let host = Arc::new(loom_script::ExtensionHost::load_with_layout(
            layout, options,
        ));
        bus_sink.set_host(host.clone());
        Some(host)
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = (
            workspace,
            config,
            config_dir,
            store,
            session_id,
            runtime,
            resources,
            package_dirs,
            ui_slot,
            scope,
            catalog,
        );
        Extensions
    }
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
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut merged = merge_bundled_resources(base, bundled);
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        let set = host.current();
        for skill in set.skills() {
            let entry = Skill {
                name: skill.name.clone(),
                description: skill.description,
                body: skill.instructions,
                source: ResourceSource::Project,
                path: std::path::PathBuf::from(format!("extension:{}", skill.name)),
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
        for template in set.templates() {
            let entry = PromptTemplate {
                name: template.name.clone(),
                description: (!template.description.is_empty()).then_some(template.description),
                body: template.template,
                source: ResourceSource::Project,
                path: std::path::PathBuf::from(format!("extension:{}", template.name)),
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
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    let filter = config::resource_filters(config).unwrap_or_default();
    let context = ResourceDiscoveryContext {
        workspace: workspace.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        project_trusted: config.trust_project,
    };
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut hooks = Vec::new();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        hooks = host.current().resource_discovery_hooks();
    }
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
    runtime: crate::extension_runtime::ExtensionRuntime,
    base_resources: &ResourceSet,
    ui_slot: crate::extension_ui::ExtensionUiSlot,
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
) -> SessionExtensions {
    crate::context_files::record_workspace_trust(workspace, config.trust_project);
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    let layer = packages::discover_package_layer_with_base(&layout, config, base_resources);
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
    );
    let resources = merge_extension_resources(
        &extensions,
        &layer.resources,
        base_resources,
        config,
        workspace,
        config_dir,
    );
    SessionExtensions {
        extensions,
        resources,
        package_dirs: layer.dirs,
        package_subagents: layer.subagents,
    }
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
    runtime: crate::extension_runtime::ExtensionRuntime,
    base_resources: &ResourceSet,
    current_resources: &ResourceSet,
    extensions: &mut Extensions,
    package_dirs: &mut Vec<PathBuf>,
    ui_slot: crate::extension_ui::ExtensionUiSlot,
    scope: &ExecutionScope,
    catalog: &loom_providers::ModelCatalog,
) -> Option<(Arc<ResourceSet>, Vec<loom_subagent::SubagentDefinition>)> {
    crate::context_files::record_workspace_trust(workspace, config.trust_project);
    #[cfg(not(feature = "scripting"))]
    let _ = (scope, catalog);
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    let layer = packages::discover_package_layer_with_base(&layout, config, base_resources);
    let dirs_changed = layer.dirs != *package_dirs;
    let reloaded = {
        #[cfg(feature = "scripting")]
        {
            if dirs_changed {
                let mut capability_resources =
                    merge_bundled_resources(base_resources, &layer.resources);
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
                    );
                }
                *package_dirs = layer.dirs.clone();
                true
            } else if let Some(host) = extensions.as_ref() {
                host.reload_if_changed()
            } else {
                false
            }
        }
        #[cfg(not(feature = "scripting"))]
        {
            let _ = (config_dir, store, session_id, runtime, ui_slot, catalog);
            if dirs_changed {
                *package_dirs = layer.dirs.clone();
                true
            } else {
                false
            }
        }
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
        return None;
    }
    Some((refreshed, layer.subagents))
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
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for command in host.current().commands() {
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
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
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
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut infos = builtins.infos().to_vec();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        let set = host.current();
        infos.extend(set.extensions().into_iter().map(|info| {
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
        return (set.generation(), infos);
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    (builtins.generation(), infos)
}

/// Provider selection before built-ins exist (session construction) or when
/// the Lua host changed ahead of the next built-in rebuild: an external
/// provider with the configured name wins over config-defined providers.
pub(crate) fn select_provider_lua(
    #[cfg_attr(not(feature = "scripting"), allow(unused_variables))] extensions: &Extensions,
    config: &Config,
    resolved: &ResolvedModel,
    api_key_store: &dyn ApiKeyStore,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    #[cfg(feature = "scripting")]
    {
        if let Some(host) = extensions.as_ref()
            && let Some((_, provider)) = host
                .current()
                .providers()
                .into_iter()
                .find(|(name, _)| name == &resolved.provider)
        {
            return Ok(provider);
        }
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
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref()
        && let Some((_, provider)) = host
            .current()
            .providers()
            .into_iter()
            .find(|(name, _)| name == &resolved.provider)
    {
        return Ok(provider);
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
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

/// Subagent definitions registered by loaded extensions, empty without
/// scripting support.
pub(crate) fn extension_subagents(
    extensions: &Extensions,
) -> Vec<loom_subagent::SubagentDefinition> {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        return host.current().subagents();
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    Vec::new()
}

/// Subagent definitions contributed by linked/installed packages and loaded
/// Lua extensions. Package definitions sit below Lua extension definitions so
/// a same-named script registration can replace them; config definitions are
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
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut tools = builtins.tools_with_origins();
    tools.retain(|(tool, origin)| {
        *origin == ToolOrigin::Builtin
            || crate::builtin_policy::allows_external_registration(
                crate::builtin_policy::BuiltinKind::Tool,
                tool.name(),
            )
    });
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut non_builtin_names: HashSet<String> =
        builtins.mcp_tool_names().iter().cloned().collect();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for (tool, origin) in host.current().scoped(scope.clone()).tools_with_origins() {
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
    #[cfg(not(feature = "scripting"))]
    let _ = (extensions, scope);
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
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for hook in host.current().scoped(scope.clone()).hooks() {
            hooks.add(hook);
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = (extensions, scope);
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
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut hooks = HookRegistry::new();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for hook in host.current().scoped(scope.clone()).hooks() {
            hooks.add(hook);
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = (extensions, scope);
    hooks
}

/// Registered external extension middlewares in registration order, appended
/// innermost after the built-in middleware chain.
pub(crate) fn extension_middlewares(
    extensions: &Extensions,
    scope: &ExecutionScope,
) -> Vec<Arc<dyn Middleware>> {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        return host.current().scoped(scope.clone()).middlewares();
    }
    #[cfg(not(feature = "scripting"))]
    let _ = (extensions, scope);
    Vec::new()
}
