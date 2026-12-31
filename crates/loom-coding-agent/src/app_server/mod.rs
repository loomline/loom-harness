mod child_backend;
mod collab;
mod factory_async;
mod profile;
mod registry;
mod status;
mod triggers;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, BackendFactory, BackendRequest, CommandFacet, ControlFacet, ExtensionFacet,
    ModelSwitchHandle, SessionBackend, SteerSink, UiFacet, WakeInput,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, ModelProvider,
    PermissionBroker, UserInputBroker,
};
use loom_protocol::results::{
    CommandInfo, CommandRunResult, ExtensionInfo, ModelSummary, ResourceDiagnosticInfo,
    ResourceReloadResult, ThemeDescriptor,
};
use loom_protocol::subsession::SubsessionDescriptor;
use loom_protocol::triggers::TriggerGroup;
use loom_protocol::ui_descriptors::{
    UiDescriptor, UiRenderDescriptor, UiResourceDeclaration, UiResourceMessage, UiSlot,
};
use loom_protocol::{ContextUsage, ExtensionStateSnapshot, SessionInfo, SessionUsageSummary};
use loom_session::SessionStore;
use serde_json::json;

use child_backend::CodingSubsessionControl;
pub use child_backend::{ChildCodingSessionBackend, ParentModelSwitchHandle};
pub use collab::{CodingArtifactListProvider, CodingBoardProvider};
pub use factory_async::app_server_factory_async_with_registry;
pub use loom_runtime::model_list_summaries;
pub use registry::{SubagentHostRegistry, install_child_approval_bubbling};
pub use triggers::{lock_free_trigger_provider, trigger_groups_for_session};

use crate::config::Config;
use crate::session::CodingSession;
use crate::subagent::child_metadata;

/// Adapts [`CodingSession`] to the app-server's [`SessionBackend`] contract.
///
/// Most operations delegate to the coding host's [`loom_runtime::RuntimeSessionBackend`];
/// only coding-specific commands, pricing, subsession descriptors, lock-free
/// model switching, and notification propagation are added here.
pub struct CodingSessionBackend {
    session: CodingSession,
    last_host_descriptors: Vec<UiDescriptor>,
    footer_status: status::FooterStatusCache,
    registry: Option<SubagentHostRegistry>,
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

fn host_descriptor(id: &str, text: String) -> UiDescriptor {
    UiDescriptor {
        extension: "host".to_string(),
        id: id.to_string(),
        slot: UiSlot::Footer,
        text,
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

fn host_ui_descriptors(session: &CodingSession) -> Vec<UiDescriptor> {
    let info = session.runtime_backend().session_info();
    let mut descriptors = Vec::new();
    let response_model = info
        .metadata
        .get("response_model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string);
    if session.active_provider_name() == loom_runtime::UNCONFIGURED_PROVIDER_NAME {
        descriptors.push(host_descriptor(
            "model",
            "unconfigured (run /setup)".to_string(),
        ));
    } else if let Some(model) = response_model.or(info.model) {
        descriptors.push(host_descriptor("model", model));
    }
    if let Some(level) = info.thinking_level {
        descriptors.push(host_descriptor("thinking", format!("thinking: {level}")));
    }
    descriptors
}

fn merge_host_descriptors(descriptors: &mut Vec<UiDescriptor>, host: Vec<UiDescriptor>) {
    descriptors.retain(|descriptor| descriptor.extension != "host");
    descriptors.extend(host);
    descriptors.sort_by(|left, right| {
        (left.extension.as_str(), left.id.as_str())
            .cmp(&(right.extension.as_str(), right.id.as_str()))
    });
}

fn latest_child_session_id(session: &CodingSession) -> Option<String> {
    let store = session.runtime_backend().store();
    let session_id = session.runtime_backend().session_id();
    let stored = store.load(&session_id).ok()?;
    stored
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            loom_session::EntryKind::SubagentNotification {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
}

struct RunningGuard(Arc<AtomicBool>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl CodingSessionBackend {
    pub fn new(session: CodingSession) -> Self {
        let last_host_descriptors = host_ui_descriptors(&session);
        Self {
            session,
            last_host_descriptors,
            footer_status: status::FooterStatusCache::default(),
            registry: None,
            running: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_registry(mut self, registry: SubagentHostRegistry) -> Self {
        registry.register_parent(
            self.session.session_id().to_string(),
            self.session.subagent_host().clone(),
            self.session.store(),
        );
        self.registry = Some(registry);
        self
    }

    fn merged_ui_state(
        &self,
        descriptors: Vec<UiDescriptor>,
        render_descriptors: Vec<UiRenderDescriptor>,
    ) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let mut descriptors = descriptors;
        merge_host_descriptors(&mut descriptors, host_ui_descriptors(&self.session));
        (descriptors, render_descriptors)
    }

    pub fn session(&self) -> &CodingSession {
        &self.session
    }

    pub fn into_session(self) -> CodingSession {
        self.session
    }
}

#[async_trait]
impl SessionBackend for CodingSessionBackend {
    fn session_id(&self) -> String {
        self.session.runtime_backend().session_id()
    }

    fn model(&self) -> Option<String> {
        self.session.runtime_backend().model()
    }

    fn provider(&self) -> Option<String> {
        self.session.runtime_backend().provider()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.session.runtime_backend().store()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.session
            .runtime_backend_mut()
            .set_permission_broker(broker);
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.session
            .runtime_backend_mut()
            .set_user_input_broker(broker);
    }

    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.session.set_wake_notifier(notifier);
    }

    fn set_child_event_sink(&mut self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.session.set_child_event_sink(sink);
    }

    fn set_child_event_serializer(
        &mut self,
        serializer: Arc<dyn loom_app_server::ChildEventSerializer>,
    ) {
        self.session.set_child_event_serializer(serializer);
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.session.runtime_backend_mut().take_wake_inputs()
    }

    fn set_user_input_pending_flag(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        self.session
            .runtime_backend_mut()
            .set_user_input_pending_flag(flag);
    }

    fn themes(&self) -> Vec<ThemeDescriptor> {
        self.session.runtime_backend().themes()
    }

    fn diagnostics(&self) -> Vec<loom_protocol::DiagnosticEntry> {
        self.session.runtime_backend().diagnostics()
    }

    async fn notify_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        self.session
            .runtime_backend_mut()
            .notify_settled(reason, error)
            .await;
        self.session.sync_config();
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        self.session.runtime_backend().steering_handle()
    }

    fn prepare_turn_steering(&mut self) -> Box<dyn SteerSink> {
        self.session.runtime_backend_mut().prepare_turn_steering()
    }

    fn drain_undelivered_steers(&mut self) -> Vec<AgentInput> {
        self.session
            .runtime_backend_mut()
            .drain_undelivered_steers()
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = self.session.runtime_backend().session_info();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let workspace = self.session.workspace();
        let mut footer_items = vec![status::format_workspace_label(
            workspace,
            home.as_deref(),
            status::MAX_WORKSPACE_LABEL_CHARS,
        )];
        if let Some(git) = self.footer_status.git_label(workspace) {
            footer_items.push(git);
        }
        info.metadata
            .insert("footer".to_string(), json!(footer_items));
        info.metadata.insert(
            "thinking_levels".to_string(),
            json!(crate::commands::THINKING_LEVELS),
        );
        info.metadata.insert(
            "trust_project".to_string(),
            json!(self.session.config().trust_project),
        );
        info.metadata.insert(
            "active_provider".to_string(),
            json!(self.session.active_provider_name()),
        );
        if let Some(profile) = self.session.profile() {
            info.metadata
                .insert("profile".to_string(), json!(profile.name));
            if let Some(color) = profile.color {
                info.metadata.insert("color".to_string(), json!(color));
            }
        }
        if let Some(child) = latest_child_session_id(&self.session) {
            info.metadata
                .insert("side_panel".to_string(), json!({"session_id": child}));
        }
        info
    }

    fn context_window(&self) -> Option<u64> {
        self.session.runtime_backend().context_window()
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        self.session.runtime_backend().context_usage()
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.session.runtime_backend().approval_recorder()
    }

    fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
        Some(self)
    }

    fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
        Some(self)
    }

    fn command_facet(&self) -> Option<&dyn CommandFacet> {
        Some(self)
    }

    fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
        Some(self)
    }

    fn ui_facet(&self) -> Option<&dyn UiFacet> {
        Some(self)
    }

    fn ui_facet_mut(&mut self) -> Option<&mut dyn UiFacet> {
        Some(self)
    }

    fn control_facet(&self) -> Option<&dyn ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn ControlFacet> {
        Some(self)
    }

    fn is_session_idle(&self) -> bool {
        let (tasks, subagents) = self.active_work();
        self.session.runtime_backend().is_session_idle() && tasks == 0 && subagents == 0
    }

    fn active_work(&self) -> (usize, usize) {
        let session_id = self.session.session_id();
        let background_tasks = self.session.task_registry().active_count(session_id);
        let subagents = self
            .session
            .subagent_host()
            .runtime()
            .list_children(Some(session_id))
            .into_iter()
            .filter(|child| child.state.is_running())
            .count();
        (background_tasks, subagents)
    }

    fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
        registry::child_subsession_descriptors(
            self.session.session_id(),
            self.session.subagent_host(),
            &self.session.store(),
        )
    }

    fn pause_reason(&self) -> Option<String> {
        self.paused
            .load(Ordering::SeqCst)
            .then(|| "quota_exhausted".to_string())
    }

    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        let mut config = self.session.config().clone();
        config.provider = Some(self.session.provider_name().to_string());
        Some(Arc::new(ParentModelSwitchHandle::new(
            self.session.session_id().to_string(),
            self.session.model_switch_slot(),
            self.session.store(),
            config,
            self.session.model_catalog().clone(),
            self.session.services().clone(),
            self.session.provider_override(),
            self.running.clone(),
            self.paused.clone(),
        )))
    }

    fn permission_mode_switch_handle(
        &self,
    ) -> Option<Arc<dyn loom_app_server::PermissionModeSwitchHandle>> {
        self.session
            .runtime_backend()
            .permission_mode_switch_handle()
    }

    fn subsession_control(&self) -> Option<Arc<dyn loom_app_server::SubsessionControl>> {
        Some(Arc::new(CodingSubsessionControl::new(
            self.session.session_id().to_string(),
            self.session.subagent_host().clone(),
            self.session.store(),
            self.registry.clone(),
        )))
    }

    fn task_control(&self) -> Option<Arc<dyn loom_app_server::TaskControl>> {
        self.session.runtime_backend().task_control()
    }

    fn set_task_event_sink(&mut self, sink: loom_app_server::TaskEventSink) {
        self.session.runtime_backend_mut().set_task_event_sink(sink);
    }

    fn list_triggers(&self, prefix: Option<&str>, query: Option<&str>) -> Vec<TriggerGroup> {
        if let Some(registry) = &self.registry {
            return trigger_groups_for_session(registry, self.session.session_id(), prefix, query);
        }
        let temp = SubagentHostRegistry::new().with_store(self.session.store());
        temp.register_parent(
            self.session.session_id().to_string(),
            self.session.subagent_host().clone(),
            self.session.store(),
        );
        trigger_groups_for_session(&temp, self.session.session_id(), prefix, query)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        let _guard = RunningGuard(self.running.clone());
        self.session.apply_pending_approvals_checked()?;
        let result = self
            .session
            .runtime_backend_mut()
            .run_turn(input, cancel, on_event)
            .await;
        if let Err(err) = &result
            && err.kind == ErrorKind::QuotaExhausted
        {
            self.paused.store(true, Ordering::SeqCst);
        }
        self.session.sync_config();
        result
    }

    async fn run_turn_envelopes(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        let _guard = RunningGuard(self.running.clone());
        self.session.apply_pending_approvals_checked()?;
        let result = self
            .session
            .runtime_backend_mut()
            .run_turn_envelopes(input, cancel, on_envelope)
            .await;
        if let Err(err) = &result
            && err.kind == ErrorKind::QuotaExhausted
        {
            self.paused.store(true, Ordering::SeqCst);
        }
        self.session.sync_config();
        result
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        let _guard = RunningGuard(self.running.clone());
        self.session.apply_pending_approvals_checked()?;
        let result = self
            .session
            .runtime_backend_mut()
            .run_wake_turn(input, cancel, on_event)
            .await;
        if let Err(err) = &result
            && err.kind == ErrorKind::QuotaExhausted
        {
            self.paused.store(true, Ordering::SeqCst);
        }
        self.session.sync_config();
        result
    }

    async fn run_wake_turn_envelopes(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        let _guard = RunningGuard(self.running.clone());
        self.session.apply_pending_approvals_checked()?;
        let result = self
            .session
            .runtime_backend_mut()
            .run_wake_turn_envelopes(input, cancel, on_envelope)
            .await;
        if let Err(err) = &result
            && err.kind == ErrorKind::QuotaExhausted
        {
            self.paused.store(true, Ordering::SeqCst);
        }
        self.session.sync_config();
        result
    }

    async fn reload_resources(
        &mut self,
        session_id: &str,
    ) -> Result<ResourceReloadResult, LoomError> {
        if !self.is_session_idle() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "cannot reload resources while session is busy",
            ));
        }
        let result = self
            .session
            .runtime_backend_mut()
            .reload_resources(session_id)
            .await;
        self.session.sync_config();
        result
    }

    fn resource_diagnostics(&self) -> Vec<ResourceDiagnosticInfo> {
        self.session.runtime_backend().resource_diagnostics()
    }

    async fn compact(&mut self, cancel: CancellationToken) -> Result<bool, LoomError> {
        let result = self.session.runtime_backend_mut().compact(cancel).await;
        self.session.sync_config();
        result
    }

    async fn compact_with_options(
        &mut self,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<loom_app_server::CompactReport, LoomError> {
        let result = self
            .session
            .runtime_backend_mut()
            .compact_with_options(instructions, cancel)
            .await;
        self.session.sync_config();
        result
    }

    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        let mut summary = self.session.runtime_backend().usage_summary()?;
        if let Ok(report) = self.session.cost_report()
            && report.priced
        {
            summary.cost_usd = Some(report.total_usd);
        }
        Some(summary)
    }

    async fn shutdown(&mut self) {
        self.session.runtime_backend_mut().shutdown().await;
    }
}

#[async_trait]
impl ExtensionFacet for CodingSessionBackend {
    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok(self.session.extension_infos())
    }

    fn reload_extensions(&mut self) -> bool {
        let result = self
            .session
            .runtime_backend_mut()
            .extension_facet_mut()
            .is_some_and(|facet| facet.reload_extensions());
        self.session.sync_config();
        result
    }

    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        let result = match self.session.runtime_backend_mut().extension_facet_mut() {
            Some(facet) => facet.try_reload_extensions(),
            None => Err(loom_app_server::unsupported_facet_error(
                "extension",
                "backend does not support extensions",
            )),
        };
        self.session.sync_config();
        result
    }

    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        self.session
            .runtime_backend_mut()
            .extension_facet_mut()
            .map_or_else(Vec::new, |facet| facet.take_extension_state_updates())
    }

    fn take_extension_content_updates(&mut self) -> Vec<(String, loom_core::Message)> {
        self.session
            .runtime_backend_mut()
            .extension_facet_mut()
            .map_or_else(Vec::new, |facet| facet.take_extension_content_updates())
    }

    fn extension_content_drainer(&self) -> Option<loom_app_server::ExtensionContentDrainer> {
        self.session
            .runtime_backend()
            .extension_facet()
            .and_then(|facet| facet.extension_content_drainer())
    }

    async fn call_extension_rpc(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, LoomError> {
        match self.session.runtime_backend_mut().extension_facet_mut() {
            Some(facet) => facet.call_extension_rpc(method, params).await,
            None => Err(loom_app_server::method_not_found_error(method)),
        }
    }
}

#[async_trait]
impl CommandFacet for CodingSessionBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(self.session.command_infos())
    }

    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.session.run_command_outcome(name, arguments).await
    }

    async fn run_command_cancellable(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
        cancel: CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        self.session
            .run_command_outcome_with_cancel(name, arguments, cancel)
            .await
    }

    fn take_commands_changed(&mut self) -> bool {
        self.session
            .runtime_backend_mut()
            .command_facet_mut()
            .is_some_and(|facet| facet.take_commands_changed())
    }
}

#[async_trait]
impl UiFacet for CodingSessionBackend {
    fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        if let Some(facet) = self.session.runtime_backend_mut().ui_facet_mut() {
            facet.set_extension_ui_broker(broker);
        }
    }

    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let (descriptors, render_descriptors) = self
            .session
            .runtime_backend()
            .ui_facet()
            .map_or_else(|| (Vec::new(), Vec::new()), |facet| facet.client_ui_state());
        self.merged_ui_state(descriptors, render_descriptors)
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        let runtime_update = self
            .session
            .runtime_backend_mut()
            .ui_facet_mut()
            .and_then(|facet| facet.take_ui_descriptor_updates());
        let host = host_ui_descriptors(&self.session);
        let host_changed = host != self.last_host_descriptors;
        if runtime_update.is_none() && !host_changed {
            return None;
        }
        self.last_host_descriptors = host;
        let (descriptors, render_descriptors) = match runtime_update {
            Some(pair) => pair,
            None => self
                .session
                .runtime_backend()
                .ui_facet()
                .map_or_else(|| (Vec::new(), Vec::new()), |facet| facet.client_ui_state()),
        };
        Some(self.merged_ui_state(descriptors, render_descriptors))
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        self.session
            .runtime_backend()
            .ui_facet()
            .map_or_else(Vec::new, |facet| facet.ui_resources())
    }

    async fn handle_ui_resource_message(
        &mut self,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(bool, Option<UiResourceMessage>), LoomError> {
        match self.session.runtime_backend_mut().ui_facet_mut() {
            Some(facet) => facet.handle_ui_resource_message(uri, message).await,
            None => Ok((false, None)),
        }
    }
}

#[async_trait]
impl ControlFacet for CodingSessionBackend {
    fn models(&self) -> Vec<ModelSummary> {
        self.session
            .runtime_backend()
            .control_facet()
            .map_or_else(Vec::new, |facet| facet.models())
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.set_model_with_provider(model, None).await
    }

    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.set_model_with_provider(model, provider).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support model selection",
            )),
        };
        self.session.sync_config();
        result
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.set_permission_mode(mode).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support permission modes",
            )),
        };
        self.session.sync_config();
        result
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.set_thinking_level(level).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support thinking levels",
            )),
        };
        self.session.sync_config();
        result
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.fork(from_entry_id).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support fork",
            )),
        };
        self.session.sync_config();
        if let Some(registry) = &self.registry {
            registry.register_parent(
                self.session.session_id().to_string(),
                self.session.subagent_host().clone(),
                self.session.store(),
            );
        }
        result
    }

    async fn fork_with_profile(
        &mut self,
        from_entry_id: Option<String>,
        profile_name: Option<String>,
    ) -> Result<(), LoomError> {
        let resolved_profile = if let Some(name) = profile_name.as_deref() {
            let config = self.session.config().clone();
            let catalog = self.session.model_catalog().clone();
            let services = self.session.services().clone();
            let resolved = profile::resolve_main_agent_profile(
                self.session.workspace(),
                Some(services.config_dir()),
                &config,
                &catalog,
                self.session.provider_name(),
                name,
            )?;
            Some(resolved)
        } else {
            None
        };
        self.fork(from_entry_id).await?;
        if let Some(resolved) = &resolved_profile {
            profile::apply_profile_to_session(&mut self.session, resolved, true)?;
            let _ = self.session.store().append(
                self.session.session_id(),
                loom_session::EntryKind::Custom {
                    namespace: Some("profile".to_string()),
                    data: json!({
                        "name": resolved.name,
                        "color": resolved.color,
                    }),
                },
            );
        }
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.switch_leaf(entry_id, summarize).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support leaf switching",
            )),
        };
        self.session.sync_config();
        result
    }
}

/// Builds the backend factory used by `serve`: creates new sessions or
/// resumes persisted ones in `workspace` under the layered config.
pub fn app_server_factory(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> BackendFactory {
    app_server_factory_with_options(
        workspace,
        config,
        provider_override,
        crate::session::SessionOptions::default(),
    )
}

/// Backend factory variant using injected session options (stores, config
/// dir, model catalog, resource loader, event sink, clock, credentials).
pub fn app_server_factory_with_options(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
    options: crate::session::SessionOptions,
) -> BackendFactory {
    app_server_factory_with_registry(
        workspace,
        config,
        provider_override,
        options,
        SubagentHostRegistry::new(),
    )
}

/// Backend factory variant sharing a server-level [`SubagentHostRegistry`] so
/// child sessions always load as [`ChildCodingSessionBackend`] instead of root
/// [`CodingSession`] instances.
pub fn app_server_factory_with_registry(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
    options: crate::session::SessionOptions,
    registry: SubagentHostRegistry,
) -> BackendFactory {
    use crate::session::services::{catalog_for_options, options_api_key_store};
    Arc::new(move |request: BackendRequest| {
        crate::host::contributors::ensure_no_async_contributors(&options)?;
        if let Some(cwd) = &request.cwd
            && !cwd_matches(cwd, &workspace)
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "session cwd `{cwd}` does not match the server workspace `{}`",
                    workspace.display()
                ),
            ));
        }
        let mut session_config = config.clone();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&session_config, &options);
        let services = crate::session::SessionServices::new(&workspace, options.clone());
        let store = services.session_store();
        if registry.store().is_none() {
            registry.set_store(store.clone());
        }

        // Single-owner routing: any child session (live in a parent host OR
        // persisted with ChildMetadata.parent_session_id) loads as a narrowed
        // ChildCodingSessionBackend, never a root CodingSession.
        if let Some(session_id) = request.session_id.as_deref() {
            if let Some((parent_id, host)) =
                registry.resolve_child(session_id, Some(store.as_ref()))
            {
                return Ok(Box::new(ChildCodingSessionBackend::new(
                    session_id.to_string(),
                    parent_id,
                    Some(host),
                    registry.clone(),
                    store,
                    session_config,
                    catalog,
                    services,
                    provider_override.clone(),
                )));
            }
            if let Ok(existing) = store.load(session_id)
                && let Some(meta) = child_metadata(&existing)
                && let Some(parent_id) = meta.parent_session_id
                && parent_id != session_id
            {
                return Ok(Box::new(ChildCodingSessionBackend::new(
                    session_id.to_string(),
                    parent_id,
                    None,
                    registry.clone(),
                    store,
                    session_config,
                    catalog,
                    services,
                    provider_override.clone(),
                )));
            }
        }

        // Resolve optional root-session profile before creating the session
        // (fail closed if unknown, disabled, or mainAgent == false).
        let resolved_profile = if request.session_id.is_none()
            && let Some(profile_name) = request.profile.as_deref()
        {
            let provider_hint = session_config.provider.as_deref().unwrap_or("openai");
            let def = profile::resolve_main_agent_profile(
                &workspace,
                Some(services.config_dir()),
                &session_config,
                &catalog,
                provider_hint,
                profile_name,
            )?;
            profile::apply_profile_to_config(&mut session_config, &def, request.model.is_some())?;
            Some(def)
        } else {
            None
        };

        let mut session = if let Some(provider) = &provider_override {
            let resolved = crate::session::resolve_requested_model_with_env(
                &mut session_config,
                &catalog,
                request.model.as_deref(),
                &|key| {
                    if key == "LOOM_MODEL" {
                        None
                    } else {
                        env_store.get(key)
                    }
                },
            )?;
            match request.session_id {
                Some(session_id) => CodingSession::resume_with_provider_and_resolved_and_options(
                    workspace.clone(),
                    session_config,
                    &session_id,
                    resolved,
                    provider.clone(),
                    request.model.is_none(),
                    options.clone(),
                ),
                None => CodingSession::new_with_provider_and_resolved_and_options(
                    workspace.clone(),
                    session_config,
                    resolved,
                    provider.clone(),
                    options.clone(),
                ),
            }
            .map_err(map_missing_session)?
        } else {
            // Real providers are built by CodingSession from the resolved model so
            // set_model and persisted ModelChange select the matching adapter.
            let resolved = crate::session::resolve_requested_model_with_env(
                &mut session_config,
                &catalog,
                request.model.as_deref(),
                &|key| env_store.get(key),
            )?;
            match request.session_id {
                Some(session_id) if request.model.is_some() => {
                    CodingSession::resume_with_config_and_resolved_explicit_model_and_options(
                        workspace.clone(),
                        session_config,
                        &session_id,
                        resolved,
                        options.clone(),
                    )
                }
                Some(session_id) => CodingSession::resume_with_config_and_resolved_and_options(
                    workspace.clone(),
                    session_config,
                    &session_id,
                    resolved,
                    options.clone(),
                ),
                None => CodingSession::new_with_config_and_resolved_and_options(
                    workspace.clone(),
                    session_config,
                    resolved,
                    options.clone(),
                ),
            }
            .map_err(map_missing_session)?
        };
        if let Some(def) = &resolved_profile {
            profile::apply_profile_to_session(&mut session, def, false)?;
            let _ = session.store().append(
                session.session_id(),
                loom_session::EntryKind::Custom {
                    namespace: Some("profile".to_string()),
                    data: json!({
                        "name": def.name,
                        "color": def.color,
                    }),
                },
            );
        }
        Ok(Box::new(
            CodingSessionBackend::new(session).with_registry(registry.clone()),
        ))
    })
}

pub(super) fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}

/// A session's requested working directory must name the server workspace.
pub(super) fn cwd_matches(cwd: &str, workspace: &std::path::Path) -> bool {
    let requested = std::path::Path::new(cwd);
    if requested == workspace {
        return true;
    }
    match (
        std::fs::canonicalize(requested),
        std::fs::canonicalize(workspace),
    ) {
        (Ok(requested), Ok(workspace)) => requested == workspace,
        _ => false,
    }
}

#[cfg(test)]
mod tests;
