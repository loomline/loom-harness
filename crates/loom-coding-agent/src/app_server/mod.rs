mod child_backend;
mod collab;
mod facets;
mod factory;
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
    ApprovalRecorder, CommandFacet, ControlFacet, ExtensionFacet, ModelSwitchHandle,
    SessionBackend, SteerSink, UiFacet, WakeInput,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker, UserInputBroker,
};
use loom_protocol::results::{ResourceDiagnosticInfo, ResourceReloadResult, ThemeDescriptor};
use loom_protocol::subsession::SubsessionDescriptor;
use loom_protocol::triggers::TriggerGroup;
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiSlot};
use loom_protocol::{ContextUsage, SessionInfo, SessionUsageSummary};
use loom_session::SessionStore;
use serde_json::json;

pub use child_backend::{ChildCodingSessionBackend, ParentModelSwitchHandle};
use child_backend::{CodingSubsessionControl, ModelSessionContext};
pub use collab::{CodingArtifactListProvider, CodingBoardProvider};
pub use factory::{
    app_server_factory, app_server_factory_with_options, app_server_factory_with_registry,
};
pub use factory_async::app_server_factory_async_with_registry;
pub use loom_runtime::model_list_summaries;
pub use registry::{SubagentHostRegistry, install_child_approval_bubbling};
pub use triggers::{lock_free_trigger_provider, trigger_groups_for_session};

use crate::session::CodingSession;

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

pub(super) fn host_ui_descriptors(session: &CodingSession) -> Vec<UiDescriptor> {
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

enum TurnMode<'a> {
    User(&'a mut (dyn for<'e> FnMut(&'e AgentEvent) + Send)),
    UserEnvelopes(&'a mut (dyn for<'e> FnMut(&'e loom_core::AgentEventEnvelope) + Send)),
    Wake(&'a mut (dyn for<'e> FnMut(&'e AgentEvent) + Send)),
    WakeEnvelopes(&'a mut (dyn for<'e> FnMut(&'e loom_core::AgentEventEnvelope) + Send)),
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

    pub(super) fn merged_ui_state(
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

    async fn run_turn_guarded(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        mode: TurnMode<'_>,
    ) -> Result<AgentEndReason, LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        let _guard = RunningGuard(self.running.clone());
        self.session.apply_pending_approvals_checked()?;
        let backend = self.session.runtime_backend_mut();
        let result = match mode {
            TurnMode::User(on_event) => backend.run_turn(input, cancel, on_event).await,
            TurnMode::UserEnvelopes(on_envelope) => {
                backend.run_turn_envelopes(input, cancel, on_envelope).await
            }
            TurnMode::Wake(on_event) => backend.run_wake_turn(input, cancel, on_event).await,
            TurnMode::WakeEnvelopes(on_envelope) => {
                backend
                    .run_wake_turn_envelopes(input, cancel, on_envelope)
                    .await
            }
        };
        if let Err(err) = &result
            && err.kind == ErrorKind::QuotaExhausted
        {
            self.paused.store(true, Ordering::SeqCst);
        }
        self.session.sync_config();
        result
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

    fn set_user_input_pending_flag(&mut self, flag: Arc<AtomicBool>) {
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
            ModelSessionContext {
                store: self.session.store(),
                config,
                catalog: self.session.model_catalog().clone(),
                services: self.session.services().clone(),
                provider_override: self.session.provider_override(),
            },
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
        self.run_turn_guarded(input, cancel, TurnMode::User(on_event))
            .await
    }

    async fn run_turn_envelopes(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.run_turn_guarded(input, cancel, TurnMode::UserEnvelopes(on_envelope))
            .await
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.run_turn_guarded(input, cancel, TurnMode::Wake(on_event))
            .await
    }

    async fn run_wake_turn_envelopes(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.run_turn_guarded(input, cancel, TurnMode::WakeEnvelopes(on_envelope))
            .await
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

#[cfg(test)]
mod tests;
