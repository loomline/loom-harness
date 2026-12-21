//! Generic extension host loading and session extension seams.
//!
//! Hosts inject a `loom_ext::ExtensionHostFactory` through `SessionOptions`;
//! the runtime builds the extension request from explicit session services,
//! wires entries, UI, input, job, nested-tool, descriptor, and control sinks,
//! and merges package/extension resources into the session. No script host or
//! application extension layer is compiled in.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use loom_app_server::WakeInput;
use loom_core::{AgentEndReason, ErrorKind, LoomError, NestedToolCallRecord, PermissionMode};
use loom_ext::extension_session::{
    ExtensionRuntime, ExtensionWakeInput, ModelRuntimeContext, SessionControlRequest,
    SessionEntrySink,
};
use loom_ext::{
    BackgroundWorkSummary, ExecutionScope, ExtensionEvent, ExtensionHostFactory,
    ExtensionHostRequest, ExtensionRuntimeHost, HostCapabilities, TURN_REQUEST,
};
use loom_layout::WorkspaceLayout;
use loom_packages::PackageValidator;
use loom_protocol::results::{
    CommandInfo as ProtocolCommandInfo, CommandKind, CommandOutputAction, ExtensionInfo,
};
use loom_resources::{ResourceDiscoveryContext, ResourceError, ResourceSet};
use loom_session::ExtensionStateSnapshot as SessionExtensionStateSnapshot;

use crate::extension_ui::{ExtensionUiSlot, SessionExtensionUiBroker};
use crate::extensions::{
    ExtensionBusSink, ExtensionCacheSink, PackageLayer, PackageLayerOptions, ResourceMergeOptions,
    SessionExtensions, discover_package_layer,
};

use super::RuntimeSession;
use super::build::session_scope;

pub(crate) struct LoadedSessionExtensions {
    pub(crate) extensions: Option<SessionExtensions>,
    pub(crate) host: Option<Arc<dyn ExtensionRuntimeHost>>,
    pub(crate) provider: Option<Arc<dyn super::SessionExtensionProvider>>,
    pub(crate) resources: Arc<ResourceSet>,
}

pub(crate) fn model_catalog_json(catalog: &loom_providers::ModelCatalog) -> serde_json::Value {
    let models: Vec<_> = catalog.iter().cloned().collect();
    serde_json::to_value(models).unwrap_or(serde_json::Value::Null)
}

pub(crate) fn host_capabilities(
    resources: &ResourceSet,
    hooks: &super::RuntimeHooks,
    features: &[String],
) -> HostCapabilities {
    HostCapabilities::standard()
        .with_modes(
            PermissionMode::BUILTIN_MODES
                .iter()
                .copied()
                .chain(std::iter::once("plan"))
                .map(String::from),
        )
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
) -> Option<ResourceDiscoveryContext> {
    // Without an explicit user config root, passing the workspace as config_dir
    // would silently promote workspace state into the user discovery layer.
    config_dir.map(|config_dir| ResourceDiscoveryContext {
        workspace: workspace.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        project_trusted: config.trust_project,
    })
}

pub(crate) fn merge_session_resources(
    workspace: &Path,
    config: &crate::config::RuntimeConfig,
    config_dir: Option<&Path>,
    extensions: Option<&SessionExtensions>,
    base: ResourceSet,
    layer: PackageLayer,
    hooks: &super::RuntimeHooks,
) -> ResourceSet {
    let layer_empty = layer.resources.skills.is_empty()
        && layer.resources.templates.is_empty()
        && layer.resources.themes.is_empty()
        && layer.resources.errors.is_empty();
    let has_post_processing = !hooks.resource_filters.is_empty() || hooks.resource_policy.is_some();
    if extensions.is_none() && layer_empty && !has_post_processing {
        return base;
    }
    let mut options = ResourceMergeOptions::new(base).with_package_resources(layer.resources);
    if let Some(context) = resource_discovery_context(workspace, config, config_dir) {
        options = options.with_discovery_context(context);
    }
    options.filters = hooks.resource_filters.clone();
    options.policy = hooks.resource_policy.clone();
    match extensions {
        Some(extensions) => extensions.merge_resources(options),
        None => crate::extensions::merge_resources_blocking(None, options),
    }
}

pub(crate) struct ExtensionLoadInputs<'a> {
    pub(crate) workspace: &'a std::path::Path,
    pub(crate) config: &'a crate::config::RuntimeConfig,
    pub(crate) catalog: &'a loom_providers::ModelCatalog,
    pub(crate) services: &'a crate::services::SessionServices,
    pub(crate) store: Arc<dyn loom_session::SessionStore>,
    pub(crate) session_id: String,
    pub(crate) session_id_shared: Arc<std::sync::Mutex<String>>,
    pub(crate) extension_runtime: &'a ExtensionRuntime,
    pub(crate) extension_ui_slot: &'a ExtensionUiSlot,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) scope: ExecutionScope,
    pub(crate) hooks: &'a super::RuntimeHooks,
}

fn build_host_request(
    inputs: &ExtensionLoadInputs<'_>,
    capabilities: HostCapabilities,
    package_dirs: Vec<std::path::PathBuf>,
) -> (ExtensionHostRequest, Arc<ExtensionBusSink>) {
    let bus_sink = Arc::new(ExtensionBusSink::new());
    let cache_sink: Arc<dyn loom_ext::CacheSink> =
        Arc::new(ExtensionCacheSink::new(inputs.services.layout()));
    let request = ExtensionHostRequest::new(
        inputs.services.layout().clone(),
        inputs.scope.clone(),
        capabilities,
    )
    .with_session_id(inputs.session_id.clone())
    .with_extension_configs(inputs.config.extension_configs())
    .with_package_dirs(package_dirs)
    .with_workspace_trusted(inputs.config.trust_project)
    .with_model_catalog(model_catalog_json(inputs.catalog))
    .with_entry_sink(Arc::new(SessionEntrySink::new(
        inputs.store.clone(),
        inputs.session_id_shared.clone(),
        inputs.extension_runtime.clone(),
    )))
    .with_ui_broker(Arc::new(SessionExtensionUiBroker::new(
        inputs.extension_ui_slot.clone(),
        inputs.session_id_shared.clone(),
    )))
    .with_ui_descriptor_sink(Arc::new(inputs.extension_runtime.clone()))
    .with_input_sink(Arc::new(inputs.extension_runtime.clone()))
    .with_model_job_sink(Arc::new(inputs.extension_runtime.clone()))
    .with_nested_tool_executor(Arc::new(inputs.extension_runtime.clone()))
    .with_session_control_sink(Arc::new(inputs.extension_runtime.clone()))
    .with_bus_sink(bus_sink.clone())
    .with_cache_sink(cache_sink);
    (request, bus_sink)
}

/// Loads a host-injected extension host factory or adopts a preloaded host as
/// a first-class session host, merging package/extension resources. Disabled
/// sessions and config-disabled hosts return no host and make no extension
/// host calls, including preloaded hosts.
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
            PackageLayer::default(),
            inputs.hooks,
        );
        return Ok(LoadedSessionExtensions {
            extensions: None,
            host: None,
            provider: None,
            resources: Arc::new(resources),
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

    let host_source = match host_source {
        HostSource::ProviderOnly(provider) => {
            let resources = merge_session_resources(
                inputs.workspace,
                inputs.config,
                inputs.services.config_dir(),
                None,
                inputs.resources.as_ref().clone(),
                PackageLayer::default(),
                inputs.hooks,
            );
            return Ok(LoadedSessionExtensions {
                extensions: None,
                host: None,
                provider: Some(provider),
                resources: Arc::new(resources),
            });
        }
        HostSource::None => {
            let resources = merge_session_resources(
                inputs.workspace,
                inputs.config,
                inputs.services.config_dir(),
                None,
                inputs.resources.as_ref().clone(),
                PackageLayer::default(),
                inputs.hooks,
            );
            return Ok(LoadedSessionExtensions {
                extensions: None,
                host: None,
                provider: None,
                resources: Arc::new(resources),
            });
        }
        other => other,
    };

    let capabilities = host_capabilities(
        &inputs.resources,
        inputs.hooks,
        inputs.services.extension_features(),
    );
    let layer = discover_package_layer_for(
        inputs.services.layout(),
        inputs.config,
        &inputs.resources,
        capabilities.clone(),
        inputs.services.package_validator(),
        extra_package_dirs(inputs.hooks),
    );
    let (request, bus_sink) = build_host_request(&inputs, capabilities, layer.dirs.clone());
    let (extensions, host, provider) = match host_source {
        HostSource::Factory(factory) => {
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
            (extensions, host, provider)
        }
        HostSource::Preloaded { host, provider } => {
            let extensions = SessionExtensions::from_host(host.clone(), request);
            bus_sink.set_host(host.clone());
            let provider = provider.unwrap_or_else(|| {
                Arc::new(super::HostExtensionProvider::new(
                    host.clone(),
                    inputs.scope.clone(),
                )) as Arc<dyn super::SessionExtensionProvider>
            });
            (extensions, Some(host), Some(provider))
        }
        HostSource::ProviderOnly(_) | HostSource::None => unreachable!("handled above"),
    };
    let mut merged = merge_session_resources(
        inputs.workspace,
        inputs.config,
        inputs.services.config_dir(),
        Some(&extensions),
        inputs.resources.as_ref().clone(),
        layer,
        inputs.hooks,
    );
    append_policy_diagnostics(&mut merged, inputs.hooks);
    Ok(LoadedSessionExtensions {
        host,
        provider,
        resources: Arc::new(merged),
        extensions: Some(extensions),
    })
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

fn protocol_state_snapshot(
    snapshot: SessionExtensionStateSnapshot,
) -> loom_protocol::ExtensionStateSnapshot {
    use loom_protocol::{
        ExtensionStateLevel as ProtocolLevel, ExtensionStateStatus as ProtocolStatus,
    };
    loom_protocol::ExtensionStateSnapshot {
        extension: snapshot.extension,
        key: snapshot.key,
        revision: snapshot.revision,
        value: snapshot.value,
        status: snapshot.status.map(|status| ProtocolStatus {
            text: status.text,
            level: match status.level {
                loom_session::ExtensionStateLevel::Info => ProtocolLevel::Info,
                loom_session::ExtensionStateLevel::Warning => ProtocolLevel::Warning,
                loom_session::ExtensionStateLevel::Error => ProtocolLevel::Error,
                loom_session::ExtensionStateLevel::Success => ProtocolLevel::Success,
            },
        }),
    }
}

fn protocol_wake_input(wake: ExtensionWakeInput) -> WakeInput {
    let input = WakeInput::entry_backed(wake.input);
    if wake.queue_only {
        input.queue_only()
    } else {
        input
    }
}

impl RuntimeSession {
    pub fn extension_runtime(&self) -> ExtensionRuntime {
        self.extension_runtime.clone()
    }

    pub fn extension_ui_slot(&self) -> ExtensionUiSlot {
        self.extension_ui_slot.clone()
    }

    /// Install or clear the app-server protocol UI broker read at call time by
    /// extension UI contexts.
    pub fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        *self
            .extension_ui_slot
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = broker;
    }

    pub fn extension_host(&self) -> Option<Arc<dyn ExtensionRuntimeHost>> {
        self.extension_host.clone()
    }

    /// Install or clear the host user-input broker for interactive tools such
    /// as `ask_user`.
    pub fn set_user_input_broker(&mut self, broker: Option<Arc<dyn loom_core::UserInputBroker>>) {
        *self
            .user_input_slot
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = broker;
    }

    pub fn user_input_broker(&self) -> Option<Arc<dyn loom_core::UserInputBroker>> {
        self.user_input_slot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Shared user-input slot, so host tools constructed before the session can
    /// observe brokers installed later by a backend.
    pub fn user_input_slot(&self) -> crate::services::UserInputSlot {
        Arc::clone(&self.user_input_slot)
    }

    /// Install the sink receiving `(child_session_id, event)` pairs for child
    /// runs.
    pub fn set_child_event_sink(
        &self,
        sink: Arc<dyn Fn(String, loom_core::AgentEvent) + Send + Sync>,
    ) {
        *self
            .child_event_sink
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(sink);
    }

    pub fn child_event_sink(
        &self,
    ) -> Option<Arc<dyn Fn(String, loom_core::AgentEvent) + Send + Sync>> {
        self.child_event_sink
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Install the serializer that runs child persistence and event emission
    /// under the server's child-event lock.
    pub fn set_child_event_serializer(
        &self,
        serializer: Arc<dyn loom_app_server::ChildEventSerializer>,
    ) {
        *self
            .child_event_serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(serializer);
    }

    pub fn child_event_serializer(&self) -> Option<Arc<dyn loom_app_server::ChildEventSerializer>> {
        self.child_event_serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Run one child event's persistence and forwarding critical section under
    /// the installed serializer when present.
    pub fn serialize_child_event<T>(&self, run: impl FnOnce() -> T) -> T {
        let serializer = self.child_event_serializer();
        match serializer {
            Some(serializer) => {
                let mut run = Some(run);
                let mut result: Option<T> = None;
                serializer.serialize(&mut || {
                    if result.is_none()
                        && let Some(run) = run.take()
                    {
                        result = Some(run());
                    }
                });
                result.expect("child event serializer must invoke the callback")
            }
            None => run(),
        }
    }

    /// Forward one child run event to the installed sink without holding the
    /// slot lock while calling it.
    pub fn emit_child_event(&self, child_session_id: &str, event: &loom_core::AgentEvent) {
        let sink = self.child_event_sink();
        if let Some(sink) = sink {
            sink(child_session_id.to_string(), event.clone());
        }
    }

    /// Loaded extension metadata and generation for `extension/list`.
    pub fn extension_infos(&self) -> (u64, Vec<ExtensionInfo>) {
        let Some(host) = &self.extension_host else {
            return (0, Vec::new());
        };
        let generation = host.generation();
        let infos = host
            .extensions()
            .into_iter()
            .map(|info| ExtensionInfo {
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
            })
            .collect();
        (generation, infos)
    }

    /// Commands, skills, templates, and host handlers shaped for protocol
    /// `command/list`.
    pub fn protocol_command_infos(&self) -> Vec<ProtocolCommandInfo> {
        let mut commands = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut push = |info: ProtocolCommandInfo| {
            if seen.insert(info.name.clone()) {
                commands.push(info);
            }
        };
        for command in self.extension_commands() {
            push(ProtocolCommandInfo {
                name: command.name,
                description: command.description,
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        for (name, handler) in &self.hook_config.command_handlers {
            push(ProtocolCommandInfo {
                name: name.clone(),
                description: handler.description().to_string(),
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        for skill in &self.resources.skills {
            push(ProtocolCommandInfo {
                name: skill.name.clone(),
                description: skill.description.clone(),
                kind: CommandKind::Skill,
                source: Some(format!("skills/{}", skill.name)),
                argument_hint: None,
                output_action: CommandOutputAction::SubmitToModel,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        for template in &self.resources.templates {
            push(ProtocolCommandInfo {
                name: template.name.clone(),
                description: template.description.clone().unwrap_or_default(),
                kind: CommandKind::Template,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::SubmitToModel,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
        commands.sort_by(|left, right| left.name.cmp(&right.name));
        commands
    }

    pub fn plan_contents(&self) -> Option<String> {
        self.plan_state.as_ref().and_then(|plan| plan.contents())
    }

    pub fn main_scope(&self) -> ExecutionScope {
        let mut scope = session_scope(
            &self.session_id,
            &self.resolved,
            &self.permission_mode,
            self.is_plan_mode(),
        );
        scope.trigger = Some(self.extension_runtime.last_trigger());
        scope.background_work = self.background_work_summary();
        scope
    }

    pub fn background_work_summary(&self) -> BackgroundWorkSummary {
        let host = self
            .hook_config
            .background_input_hook
            .as_ref()
            .map(|hook| hook.summary())
            .unwrap_or_default();
        BackgroundWorkSummary {
            active: self
                .extension_runtime
                .active_job_count()
                .saturating_add(host.active),
            queued: self
                .extension_runtime
                .queued_wake_count()
                .saturating_add(host.queued),
        }
    }

    pub fn set_wake_notifier(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.extension_runtime.set_waker(Some(notifier));
    }

    pub fn set_extension_user_input_pending_flag(&self, flag: Arc<AtomicBool>) {
        self.extension_runtime
            .set_shared_user_input_pending_flag(flag);
    }

    pub fn take_extension_state_updates(&self) -> Vec<loom_protocol::ExtensionStateSnapshot> {
        self.extension_runtime
            .take_state_updates()
            .into_iter()
            .map(protocol_state_snapshot)
            .collect()
    }

    pub fn ui_descriptor_state(
        &self,
    ) -> (
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    ) {
        self.extension_runtime.ui_descriptor_state()
    }

    pub fn take_ui_descriptor_updates(
        &self,
    ) -> Option<(
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    )> {
        self.extension_runtime.take_ui_descriptor_updates()
    }

    /// Clear every UI descriptor and render descriptor owned by extensions.
    pub fn clear_ui_descriptors(&self) {
        self.extension_runtime.clear_ui_descriptors();
    }

    pub fn take_extension_wake_inputs(&self) -> Vec<WakeInput> {
        self.extension_runtime
            .take_wake_inputs()
            .into_iter()
            .map(protocol_wake_input)
            .collect()
    }

    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        let mut inputs = self.take_extension_wake_inputs();
        if let Some(hook) = &self.hook_config.background_input_hook {
            inputs.extend(hook.take_wake_inputs());
        }
        inputs
    }

    pub fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        self.extension_runtime.nested_tool_records()
    }

    pub(crate) fn sync_extension_runtime_context(&self) {
        let runtime = &self.extension_runtime;
        runtime.set_configs(self.config.extension_configs());
        runtime.set_plan_mode(self.is_plan_mode());
        runtime.set_model_context(Some(ModelRuntimeContext {
            provider: self.provider.clone(),
            model: self.resolved.model.clone(),
            params: self.resolved.params.clone(),
            max_output_tokens: u32::try_from(self.resolved.info.effective.max_output_tokens)
                .ok()
                .filter(|limit| *limit > 0),
        }));
        let background_hook = self.hook_config.background_input_hook.clone();
        runtime.set_background_source(background_hook.map(|hook| {
            Arc::new(move || hook.summary()) as Arc<dyn Fn() -> BackgroundWorkSummary + Send + Sync>
        }));
        runtime.set_snapshot(self.extension_host.as_ref().map(|host| host.snapshot()));
        let scope = self.main_scope();
        if let Some(host) = &self.extension_host {
            host.set_session_scope(self.session_id.clone(), scope.clone());
        }
        runtime.set_steer_target(self.agent.clone());
        runtime.set_nested_agent(self.agent.clone());
        runtime.set_root_scope(Some(scope));
    }

    pub(crate) fn install_extension_event_emitter(&self) {
        let Some(host) = self.extension_host.clone() else {
            return;
        };
        let runtime = self.extension_runtime.clone();
        let emitter_runtime = runtime.clone();
        let emitter: Arc<dyn Fn(ExtensionEvent) + Send + Sync> = Arc::new(move |event| {
            let host = host.clone();
            let runtime = emitter_runtime.clone();
            let scope_runtime = runtime.clone();
            runtime.spawn(async move {
                let snapshot = host.snapshot();
                if let Some(scope) = scope_runtime.root_scope() {
                    let _ = loom_ext::notify_event_with_scope(&snapshot, &event, &scope).await;
                } else {
                    let _ = loom_ext::notify_event(&snapshot, &event).await;
                }
            });
        });
        self.extension_runtime.set_event_emitter(Some(emitter));
    }

    /// Dispatch `agent_settled` handlers for the current snapshot and admit
    /// continuation requests through the normal admission gate.
    pub async fn dispatch_settled(
        &mut self,
        trigger: &str,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) -> Result<usize, LoomError> {
        let Some(snapshot) = self.extension_runtime.snapshot() else {
            return Ok(0);
        };
        let mut scope = self.main_scope();
        scope.trigger = Some(trigger.to_string());
        self.extension_runtime.set_root_scope(Some(scope.clone()));
        let branch = self.load_session()?.leaf.clone();
        let event = ExtensionEvent::AgentSettled {
            scope,
            branch,
            reason,
            error,
        };
        self.extension_runtime.emit(event.clone());
        let requests = loom_ext::collect_settled_requests(snapshot.as_ref(), &event).await;
        let mut admitted = 0;
        for settled in requests {
            let context = settled.context;
            let extension_id = context.extension_id().as_str().to_string();
            let generation = context.generation();
            if generation != snapshot.generation()
                || !context.is_current()
                || context.require_capability(TURN_REQUEST).is_err()
            {
                let request_id = self.extension_runtime.allocate_request_id();
                self.extension_runtime
                    .emit(ExtensionEvent::ExtensionInputResult {
                        request_id,
                        outcome: loom_ext::InputOutcome::Refused,
                        reason: Some(loom_ext::InputRefusal::CapabilityDenied),
                    });
                continue;
            }
            let request_id = self.extension_runtime.allocate_request_id();
            let mut request = settled.request;
            request.source = format!("extension:{extension_id}");
            let result = self
                .extension_runtime
                .admit_request(&extension_id, generation, request);
            self.extension_runtime
                .emit(ExtensionEvent::ExtensionInputResult {
                    request_id,
                    outcome: result.outcome,
                    reason: result.reason,
                });
            if matches!(
                result.outcome,
                loom_ext::InputOutcome::Started | loom_ext::InputOutcome::Queued
            ) {
                admitted += 1;
            }
        }
        Ok(admitted)
    }

    /// Apply queued extension session controls in order. Stale controls are
    /// dropped at apply time; compaction and fork failures are logged so one
    /// failed background action does not wedge the queue.
    pub async fn process_extension_control_requests(&mut self) -> Result<(), LoomError> {
        for _ in 0..32 {
            let Some(request) = self
                .extension_runtime
                .take_applyable_session_control_request()
            else {
                break;
            };
            self.apply_extension_control_request(request).await?;
        }
        Ok(())
    }

    /// Apply one validated extension session control request.
    pub async fn apply_extension_control_request(
        &mut self,
        request: SessionControlRequest,
    ) -> Result<(), LoomError> {
        match request {
            SessionControlRequest::Compact {
                extension,
                generation,
                instructions,
            } => {
                if let Err(error) = self
                    .compact_with_options_and_cancel(
                        true,
                        instructions,
                        loom_core::CancellationToken::new(),
                    )
                    .await
                {
                    tracing::warn!(
                        extension = %extension,
                        generation = %generation,
                        error = %error,
                        "extension compact request failed"
                    );
                }
            }
            SessionControlRequest::Fork { entry_id, .. } => {
                let target = match entry_id {
                    Some(entry_id) => Some(entry_id),
                    None => match self.load_session() {
                        Ok(session) => session.leaf,
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "extension fork request could not resolve the current leaf"
                            );
                            None
                        }
                    },
                };
                if let Some(target) = target
                    && let Err(error) = self
                        .fork_with_cancel(&target, loom_core::CancellationToken::new())
                        .await
                {
                    tracing::warn!(
                        entry_id = %target,
                        error = %error,
                        "extension fork request failed"
                    );
                }
            }
            SessionControlRequest::SwitchSession { session_id, .. } => {
                self.switch_session(&session_id).await?;
            }
            SessionControlRequest::NavigateTree { entry_id, .. } => {
                let _ = self.switch_leaf(&entry_id, false).await?;
            }
            SessionControlRequest::Reload { .. } => {
                self.reload_extensions();
            }
            SessionControlRequest::Shutdown { .. } => {
                self.extension_runtime.set_shutdown();
                self.extension_runtime.cancel_all_jobs();
            }
        }
        Ok(())
    }

    /// Apply queued extension controls after an operation while preserving the
    /// operation's own error. A control error surfaces only when the operation
    /// itself succeeded.
    pub async fn process_controls_keep_result<T>(
        &mut self,
        result: Result<T, LoomError>,
    ) -> Result<T, LoomError> {
        let controls = self.process_extension_control_requests().await;
        match (result, controls) {
            (Err(error), Err(control)) => {
                tracing::warn!(
                    error = %control,
                    "extension session control request failed"
                );
                Err(error)
            }
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(control)) => Err(control),
            (Ok(value), Ok(())) => Ok(value),
        }
    }

    /// Run the settled sequence used by backend hosts: apply queued controls,
    /// emit `agent_settled` and admit continuation requests, then apply any
    /// controls emitted during settlement.
    pub async fn notify_settled(
        &mut self,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) {
        if let Err(control) = self.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed before settled dispatch"
            );
        }
        let trigger = self.extension_runtime.last_trigger();
        if let Err(settled) = self.dispatch_settled(&trigger, reason, error).await {
            tracing::warn!(
                error = %settled,
                "extension settled dispatch failed"
            );
        }
        if let Err(control) = self.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed after settled dispatch"
            );
        }
    }

    /// Switch the session log targeted by this runtime to another persisted
    /// session id after running extension switch mutation checks.
    pub async fn switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        self.validate_switch_session(session_id)?;
        if let Some(snapshot) = self.extension_runtime.snapshot() {
            loom_ext::check_session_mutation(
                snapshot.as_ref(),
                &loom_ext::SessionMutation::Switch {
                    target_entry_id: session_id.to_string(),
                },
            )
            .await?;
        }
        self.apply_switch_session(session_id)
    }

    /// Synchronous variant of [`Self::switch_session`] for hosts whose
    /// extension lifecycle callbacks are synchronous. Only the mutation check
    /// future runs on a blocking executor; extension lifecycle callbacks stay
    /// outside it so script hosts may use their own blocking entry points.
    pub fn switch_session_sync(&mut self, session_id: &str) -> Result<(), LoomError> {
        self.validate_switch_session(session_id)?;
        if let Some(snapshot) = self.extension_runtime.snapshot() {
            futures::executor::block_on(loom_ext::check_session_mutation(
                snapshot.as_ref(),
                &loom_ext::SessionMutation::Switch {
                    target_entry_id: session_id.to_string(),
                },
            ))?;
        }
        self.apply_switch_session(session_id)
    }

    fn validate_switch_session(&self, session_id: &str) -> Result<(), LoomError> {
        if session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "session id must not be empty",
            ));
        }
        self.store.load(session_id)?;
        Ok(())
    }

    fn apply_switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        let old_id = self.session_id.clone();
        let old_pending = self.pending_steering.clone();
        let old_trigger = self.extension_runtime.last_trigger();
        let old_groups = self.activated_groups.clone();
        let old_toolkit = self.toolkit.clone();
        if let Some(hook) = &self.hook_config.session_switch_hook {
            hook.before_switch(&old_id, session_id);
        }
        self.session_id = session_id.to_string();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = self.session_id.clone();
        self.extension_runtime.reset_for_session();
        self.extension_runtime.set_last_trigger("resume");
        self.extension_runtime.clear_ephemeral_ui_descriptors();
        self.activated_groups.clear();
        if let Err(error) = self.rebuild_agent() {
            self.session_id = old_id.clone();
            *self
                .session_id_shared
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = old_id.clone();
            self.pending_steering = old_pending;
            self.activated_groups = old_groups;
            self.toolkit = old_toolkit;
            self.extension_runtime.reset_for_session();
            self.extension_runtime.set_last_trigger(old_trigger);
            if let Some(hook) = &self.hook_config.session_switch_hook {
                hook.on_rollback(&old_id);
            }
            let _ = self.rebuild_agent();
            self.refresh_extension_scope();
            return Err(error);
        }
        if let Some(extensions) = &self.extensions {
            extensions.clear_ephemeral();
            if let Err(error) = extensions.session_start(loom_ext::SessionStartReason::Switch) {
                self.session_id = old_id.clone();
                *self
                    .session_id_shared
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = old_id.clone();
                self.pending_steering = old_pending;
                self.activated_groups = old_groups;
                self.toolkit = old_toolkit;
                self.extension_runtime.reset_for_session();
                self.extension_runtime.set_last_trigger(old_trigger);
                if let Some(hook) = &self.hook_config.session_switch_hook {
                    hook.on_rollback(&old_id);
                }
                let _ = self.rebuild_agent();
                self.refresh_extension_scope();
                return Err(error);
            }
        }
        self.pending_steering = Arc::new(std::sync::Mutex::new(Vec::new()));
        self.extension_runtime.mark_local_user_pending(false);
        self.sync_extension_runtime_context();
        self.refresh_extension_scope();
        Ok(())
    }

    /// Refresh runtime projections after a session rebuild.
    pub(crate) fn sync_after_rebuild(&self) {
        self.install_extension_event_emitter();
        self.sync_extension_runtime_context();
    }
}
