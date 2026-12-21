//! Generic extension host loading and session extension seams.
//!
//! Hosts inject a `loom_ext::ExtensionHostFactory` through `SessionOptions`;
//! the runtime builds the extension request from explicit session services,
//! wires entries, UI, input, job, nested-tool, descriptor, and control sinks,
//! and merges package/extension resources into the session. No script host or
//! application extension layer is compiled in.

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
use loom_protocol::results::{CommandInfo as ProtocolCommandInfo, CommandKind, ExtensionInfo};
use loom_resources::{ResourceDiscoveryContext, ResourceSet};
use loom_session::ExtensionStateSnapshot as SessionExtensionStateSnapshot;

use crate::extension_ui::{ExtensionUiSlot, SessionExtensionUiBroker};
use crate::extensions::{
    PackageLayer, PackageLayerOptions, ResourceMergeOptions, SessionExtensions,
    discover_package_layer,
};

use super::RuntimeSession;
use super::build::session_scope;

pub(crate) struct LoadedSessionExtensions {
    pub(crate) extensions: Option<SessionExtensions>,
    pub(crate) host: Option<Arc<dyn ExtensionRuntimeHost>>,
    pub(crate) resources: Arc<ResourceSet>,
}

fn model_catalog_json(catalog: &loom_providers::ModelCatalog) -> serde_json::Value {
    let models: Vec<_> = catalog.iter().cloned().collect();
    serde_json::to_value(models).unwrap_or(serde_json::Value::Null)
}

fn host_capabilities(resources: &ResourceSet, hooks: &super::RuntimeHooks) -> HostCapabilities {
    HostCapabilities::standard()
        .with_modes(
            PermissionMode::BUILTIN_MODES
                .iter()
                .copied()
                .chain(std::iter::once("plan"))
                .map(String::from),
        )
        .with_skills(resources.skills.iter().map(|skill| skill.name.clone()))
        .with_tools(hooks.base_tools.iter().map(|tool| tool.name().to_string()))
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

/// Loads the injected extension host factory and merges package/extension
/// resources. With no factory or a config-disabled host, resources pass
/// through unchanged.
pub(crate) fn load_session_extensions(
    inputs: ExtensionLoadInputs<'_>,
) -> Result<LoadedSessionExtensions, LoomError> {
    let factory = if inputs.config.extensions_host_enabled() {
        inputs.services.extension_host_factory()
    } else {
        None
    };
    let Some(factory) = factory else {
        return Ok(LoadedSessionExtensions {
            extensions: None,
            host: inputs.hooks.extension_host.clone(),
            resources: inputs.resources,
        });
    };
    let capabilities = host_capabilities(&inputs.resources, inputs.hooks);
    let mut package_options = PackageLayerOptions::new(inputs.config.trust_project)
        .with_base_resources(inputs.resources.as_ref().clone())
        .with_host_capabilities(capabilities.clone());
    if let Some(validator) = inputs.services.package_validator() {
        package_options = package_options.with_validator(validator);
    }
    let layer: PackageLayer = discover_package_layer(inputs.services.layout(), package_options);
    let scope = inputs.scope.clone();
    let request = ExtensionHostRequest::new(
        inputs.services.layout().clone(),
        scope.clone(),
        capabilities,
    )
    .with_session_id(inputs.session_id.clone())
    .with_extension_configs(inputs.config.extension_configs())
    .with_package_dirs(layer.dirs.clone())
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
    .with_session_control_sink(Arc::new(inputs.extension_runtime.clone()));
    let extensions =
        SessionExtensions::load(Some(factory as Arc<dyn ExtensionHostFactory>), request)?;
    let config_dir = inputs
        .services
        .config_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| inputs.workspace.to_path_buf());
    let merged = extensions.merge_resources(
        ResourceMergeOptions::new(inputs.resources.as_ref().clone())
            .with_package_resources(layer.resources)
            .with_discovery_context(ResourceDiscoveryContext {
                workspace: inputs.workspace.to_path_buf(),
                config_dir,
                project_trusted: inputs.config.trust_project,
            }),
    );
    Ok(LoadedSessionExtensions {
        host: extensions.host_arc(),
        resources: Arc::new(merged),
        extensions: Some(extensions),
    })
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
            });
        }
        for (name, handler) in &self.hook_config.command_handlers {
            push(ProtocolCommandInfo {
                name: name.clone(),
                description: handler.description().to_string(),
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
            });
        }
        for skill in &self.resources.skills {
            push(ProtocolCommandInfo {
                name: skill.name.clone(),
                description: skill.description.clone(),
                kind: CommandKind::Skill,
                source: Some(format!("skills/{}", skill.name)),
                argument_hint: None,
            });
        }
        for template in &self.resources.templates {
            push(ProtocolCommandInfo {
                name: template.name.clone(),
                description: template.description.clone().unwrap_or_default(),
                kind: CommandKind::Template,
                source: None,
                argument_hint: None,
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
        scope.agent_id = self.session_id.clone();
        scope.trigger = Some(self.extension_runtime.last_trigger());
        scope.background_work = self.background_work_summary();
        scope
    }

    pub fn background_work_summary(&self) -> BackgroundWorkSummary {
        BackgroundWorkSummary {
            active: self.extension_runtime.active_job_count(),
            queued: self.extension_runtime.queued_wake_count(),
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

    pub fn take_extension_wake_inputs(&self) -> Vec<WakeInput> {
        self.extension_runtime
            .take_wake_inputs()
            .into_iter()
            .map(protocol_wake_input)
            .collect()
    }

    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        self.take_extension_wake_inputs()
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

    /// Apply queued extension session controls. Unknown or failing controls
    /// surface their error after draining the queue.
    pub async fn process_extension_control_requests(&mut self) -> Result<(), LoomError> {
        for _ in 0..32 {
            let Some(request) = self
                .extension_runtime
                .take_applyable_session_control_request()
            else {
                break;
            };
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
                        None => self.load_session().ok().and_then(|session| session.leaf),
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
                    self.switch_session(&session_id)?;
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
        }
        Ok(())
    }

    /// Switch the session log targeted by this runtime to another persisted
    /// session id after running extension switch mutation checks.
    pub fn switch_session(&mut self, session_id: &str) -> Result<(), LoomError> {
        if session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "session id must not be empty",
            ));
        }
        let existing = self.store.load(session_id)?;
        if let Some(snapshot) = self.extension_runtime.snapshot() {
            futures::executor::block_on(loom_ext::check_session_mutation(
                snapshot.as_ref(),
                &loom_ext::SessionMutation::Switch {
                    target_entry_id: existing.leaf.clone().unwrap_or_default(),
                },
            ))?;
        }
        self.session_id = session_id.to_string();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = self.session_id.clone();
        self.extension_runtime.reset_for_session();
        self.extension_runtime.set_last_trigger("resume");
        self.extension_runtime.clear_ephemeral_ui_descriptors();
        if let Some(extensions) = &self.extensions {
            extensions.clear_ephemeral();
            extensions.session_start(loom_ext::SessionStartReason::Switch)?;
        }
        self.refresh_extension_scope();
        Ok(())
    }

    /// Refresh runtime projections after a session rebuild.
    pub(crate) fn sync_after_rebuild(&self) {
        self.install_extension_event_emitter();
        self.sync_extension_runtime_context();
    }
}

impl RuntimeSession {
    /// Recompute merged resources from base discovery, packages, and the
    /// current extension host snapshot after a reload.
    pub(crate) fn reload_session_resources(&mut self) -> Result<(), LoomError> {
        let base = self.services.load_base_resources(self.config.trust_project);
        let Some(extensions) = &self.extensions else {
            self.resources = Arc::new(base);
            return Ok(());
        };
        let config_dir = self
            .services
            .config_dir()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.workspace.clone());
        let mut package_options = PackageLayerOptions::new(self.config.trust_project)
            .with_base_resources(base.clone())
            .with_host_capabilities(host_capabilities(&base, &self.hook_config));
        if let Some(validator) = self.services.package_validator() {
            package_options = package_options.with_validator(validator);
        }
        let layer = discover_package_layer(self.services.layout(), package_options);
        let merged = extensions.merge_resources(
            ResourceMergeOptions::new(base)
                .with_package_resources(layer.resources)
                .with_discovery_context(ResourceDiscoveryContext {
                    workspace: self.workspace.clone(),
                    config_dir,
                    project_trusted: self.config.trust_project,
                }),
        );
        self.resources = Arc::new(merged);
        Ok(())
    }
}
