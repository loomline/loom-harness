//! Generic app-server backend and factory over [`RuntimeSession`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, BackendFactory, BackendRequest, ChildEventSerializer, ExtensionUiBroker,
    ModelSwitchHandle, RememberedApproval, SessionBackend, SteerSink, WakeInput,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, InteractionKind,
    LoomError, ModelProvider, PendingInteraction, PermissionBroker, PermissionMode,
    PermissionRequest, UserInputBroker,
};
use loom_policy::PermissionRule;
use loom_protocol::results::{
    CommandInfo, CommandRunResult, ExtensionInfo, ModelSummary, ResourceDiagnosticInfo,
    ResourceReloadResult, ThemeDescriptor,
};
use loom_protocol::{ContextUsage, ExtensionStateSnapshot, SessionInfo, SessionUsageSummary};
use loom_session::SessionStore;

use crate::app_server_model_switch::{SessionModelSwitchHandle, SharedAppliedSwitch};
pub use crate::catalog::apply_persisted_model;
use crate::catalog::{EnvKeys, resolve_requested_model, try_build_catalog_with_base};
use crate::config::RuntimeConfig;
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices};
use crate::session::{RuntimeHooks, RuntimeSession, SteerHandle};
use loom_providers::ModelCatalog;

struct SessionSteerSink(SteerHandle);

impl SteerSink for SessionSteerSink {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.steer(input)
    }

    fn steer_with_id(&self, input: AgentInput) -> (bool, Option<String>) {
        match self.0.steer_with_seq(input) {
            Some(seq) => (true, Some(format!("s-{seq}"))),
            None => (false, None),
        }
    }

    fn remove_steer(&self, steer_id: &str) -> bool {
        steer_id
            .strip_prefix("s-")
            .and_then(|rest| rest.parse::<u64>().ok())
            .and_then(|seq| self.0.dequeue_by_seq(seq))
            .is_some()
    }

    fn queued_steer_ids(&self) -> Option<Vec<String>> {
        Some(
            self.0
                .queued_user_seqs()
                .into_iter()
                .map(|seq| format!("s-{seq}"))
                .collect(),
        )
    }

    fn close(&self) {
        self.0.close();
    }

    fn drain_undelivered(&self) -> Vec<AgentInput> {
        self.0.drain_undelivered()
    }
}

fn protocol_ui_slot(slot: loom_ui_contract::UiSlot) -> loom_protocol::ui_descriptors::UiSlot {
    use loom_protocol::ui_descriptors::UiSlot as Wire;
    match slot {
        loom_ui_contract::UiSlot::Status => Wire::Status,
        loom_ui_contract::UiSlot::Widget => Wire::Widget,
        loom_ui_contract::UiSlot::Header => Wire::Header,
        loom_ui_contract::UiSlot::Footer => Wire::Footer,
        loom_ui_contract::UiSlot::Toast => Wire::Toast,
    }
}

fn protocol_ui_descriptor(
    descriptor: loom_ui_contract::UiDescriptor,
) -> loom_protocol::ui_descriptors::UiDescriptor {
    use loom_protocol::ui_descriptors::UiDescriptorLevel as WireLevel;
    loom_protocol::ui_descriptors::UiDescriptor {
        extension: descriptor.extension,
        id: descriptor.id,
        slot: protocol_ui_slot(descriptor.slot),
        text: descriptor.text,
        title: descriptor.title,
        detail: descriptor.detail,
        level: descriptor.level.map(|level| match level {
            loom_ui_contract::UiDescriptorLevel::Info => WireLevel::Info,
            loom_ui_contract::UiDescriptorLevel::Warning => WireLevel::Warning,
            loom_ui_contract::UiDescriptorLevel::Error => WireLevel::Error,
            loom_ui_contract::UiDescriptorLevel::Success => WireLevel::Success,
        }),
        progress: descriptor.progress.map(|progress| {
            loom_protocol::ui_descriptors::UiDescriptorProgress {
                current: progress.current,
                total: progress.total,
            }
        }),
        custom_type: descriptor.custom_type,
        ephemeral: descriptor.ephemeral,
        ttl_ms: descriptor.ttl_ms,
    }
}

fn protocol_ui_render_descriptor(
    descriptor: loom_ui_contract::UiRenderDescriptor,
) -> loom_protocol::ui_descriptors::UiRenderDescriptor {
    use loom_protocol::ui_descriptors::UiRenderKind as Wire;
    let kind = match descriptor.kind {
        loom_ui_contract::UiRenderKind::Message => Wire::Message,
        loom_ui_contract::UiRenderKind::Entry => Wire::Entry,
        loom_ui_contract::UiRenderKind::Tool => Wire::Tool,
    };
    loom_protocol::ui_descriptors::UiRenderDescriptor {
        extension: descriptor.extension,
        kind,
        custom_type: descriptor.custom_type,
        fallback_text: descriptor.fallback_text,
        title: descriptor.title,
        label: descriptor.label,
        accent: descriptor.accent,
        structured_content: descriptor.structured_content,
        slots: descriptor.slots,
        group_key: descriptor.group_key,
        group_label: descriptor.group_label,
    }
}

fn protocol_ui_state(
    (descriptors, render_descriptors): (
        Vec<loom_ui_contract::UiDescriptor>,
        Vec<loom_ui_contract::UiRenderDescriptor>,
    ),
) -> (
    Vec<loom_protocol::ui_descriptors::UiDescriptor>,
    Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
) {
    (
        descriptors
            .into_iter()
            .map(protocol_ui_descriptor)
            .collect(),
        render_descriptors
            .into_iter()
            .map(protocol_ui_render_descriptor)
            .collect(),
    )
}

/// Maps a model catalog to the protocol `model/list` summary shape, including
/// wire `api`, `capabilities`, and optional `pricing`.
pub fn model_list_summaries(catalog: &ModelCatalog) -> Vec<ModelSummary> {
    model_list_summaries_impl(catalog, None)
}

/// Maps a model catalog to protocol `model/list` summaries, attaching optional
/// override hints derived from `config` (custom `base_url` and explicit
/// `context_window` overrides).
pub fn model_list_summaries_with_config(
    catalog: &ModelCatalog,
    config: &crate::RuntimeConfig,
) -> Vec<ModelSummary> {
    model_list_summaries_impl(catalog, Some(config))
}

fn model_list_summaries_impl(
    catalog: &ModelCatalog,
    config: Option<&crate::RuntimeConfig>,
) -> Vec<ModelSummary> {
    use loom_protocol::results::{ModelCapabilitiesSummary, ModelPricingSummary};
    catalog
        .iter()
        .map(|info| {
            let eff = &info.effective;
            let reasoning_levels = if eff.reasoning {
                vec!["low", "medium", "high"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            } else {
                Vec::new()
            };
            let structured_output = match eff.structured_output {
                loom_providers::StructuredOutputSupport::Native => Some("native".to_string()),
                loom_providers::StructuredOutputSupport::Tool => Some("tool".to_string()),
                loom_providers::StructuredOutputSupport::None => Some("none".to_string()),
            };
            let base_url_override = config.and_then(|cfg| {
                cfg.providers
                    .get(&info.provider)
                    .and_then(|p| p.base_url.as_deref())
                    .or_else(|| {
                        (cfg.provider.as_deref() == Some(info.provider.as_str()))
                            .then_some(cfg.base_url.as_deref())
                            .flatten()
                    })
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .map(str::to_string)
            });
            let context_window_overridden = config.and_then(|cfg| {
                let model_override = cfg
                    .models
                    .get(&info.id)
                    .and_then(|m| m.context_window)
                    .is_some();
                let provider_override = cfg
                    .providers
                    .get(&info.provider)
                    .and_then(|p| p.models.iter().find(|m| m.id == info.id))
                    .and_then(|m| m.context_window)
                    .is_some();
                (model_override || provider_override).then_some(true)
            });
            ModelSummary {
                id: info.id.clone(),
                provider: info.provider.clone(),
                api: Some(info.effective_api().as_str().to_string()),
                context_window: eff.context_window,
                max_output_tokens: eff.max_output_tokens,
                capabilities: Some(ModelCapabilitiesSummary {
                    input_modalities: eff
                        .input_modalities
                        .iter()
                        .map(|m| m.name().to_string())
                        .collect(),
                    output_modalities: eff
                        .output_modalities
                        .iter()
                        .map(|m| m.name().to_string())
                        .collect(),
                    tool_call: eff.tool_call,
                    reasoning: eff.reasoning,
                    reasoning_levels,
                    prompt_caching: eff.prompt_caching,
                    structured_output,
                }),
                pricing: eff.pricing.as_ref().map(|p| ModelPricingSummary {
                    input_per_million: p.input_per_million,
                    output_per_million: p.output_per_million,
                    cache_read_per_million: p.cache_read_per_million,
                    cache_write_per_million: p.cache_write_per_million,
                }),
                base_url_override,
                context_window_overridden,
            }
        })
        .collect()
}

/// Default runtime approval recorder for protocol `approved_always`
/// resolutions. It builds an annotation-scoped allow rule matcher that the
/// app-server keeps for the session connection; hosts that persist approvals
/// across processes inject a different recorder through
/// [`RuntimeSessionBackend::with_approval_recorder`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RuntimeApprovalRecorder;

impl RuntimeApprovalRecorder {
    pub fn new() -> Self {
        Self
    }
}

struct PermissionRuleApproval {
    rules: Vec<PermissionRule>,
}

impl RememberedApproval for PermissionRuleApproval {
    fn matches(&self, request: &PermissionRequest) -> bool {
        let engine = loom_policy::PolicyEngine::with_rules(
            PermissionMode::new(PermissionMode::DONT_ASK),
            self.rules.clone(),
        );
        matches!(
            loom_core::PermissionPolicy::evaluate(&engine, request),
            loom_core::PermissionDecision::Allow
        )
    }
}

impl ApprovalRecorder for RuntimeApprovalRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        let InteractionKind::ToolApproval {
            tool_name,
            arguments,
            annotations,
            ..
        } = &interaction.kind
        else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "only tool approvals can be remembered",
            ));
        };
        let request = PermissionRequest::new(
            &interaction.id,
            tool_name,
            arguments.clone(),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone());
        let rules = crate::permission::scoped_always_allow_rules_checked(&request, None, &[])
            .map_err(|reason| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "no scoped always-allow rule available for tool `{tool_name}`: {reason}"
                    ),
                )
                .with_retryable(false)
            })?;
        Ok(Arc::new(PermissionRuleApproval { rules }))
    }

    fn always_allow_unavailable_reason(&self, interaction: &PendingInteraction) -> Option<String> {
        let InteractionKind::ToolApproval {
            tool_name,
            arguments,
            annotations,
            ..
        } = &interaction.kind
        else {
            return Some("only tool approvals can be remembered".to_string());
        };
        let request = PermissionRequest::new(
            &interaction.id,
            tool_name,
            arguments.clone(),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone());
        crate::permission::scoped_always_allow_rules_checked(&request, None, &[])
            .err()
            .map(|reason| reason.to_string())
    }
}

/// Hook returning the count of active subagents owned by a session id.
pub type ActiveSubagentCounter = Arc<dyn Fn(&str) -> usize + Send + Sync>;

/// Adapts a [`RuntimeSession`] to the app-server [`SessionBackend`] contract.
pub struct RuntimeSessionBackend {
    session: RuntimeSession,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
    active_subagents: Option<ActiveSubagentCounter>,
    subsession_control: Option<Arc<dyn loom_app_server::SubsessionControl>>,
    applied_model_switch: SharedAppliedSwitch,
    #[cfg(feature = "extensions")]
    completer_aliases: crate::app_server_complete::SharedCommandAliasMap,
    #[cfg(feature = "tasks")]
    task_observer: crate::app_server_tasks::TaskObserverSlot,
}

impl RuntimeSessionBackend {
    pub fn new(session: RuntimeSession) -> Self {
        #[cfg(feature = "extensions")]
        let completer_aliases = Arc::new(std::sync::RwLock::new(
            crate::app_server_complete::build_alias_map(&session.command_infos()),
        ));
        Self {
            session,
            approval_recorder: Some(Arc::new(RuntimeApprovalRecorder::new())),
            active_subagents: None,
            subsession_control: None,
            applied_model_switch: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(feature = "extensions")]
            completer_aliases,
            #[cfg(feature = "tasks")]
            task_observer: crate::app_server_tasks::TaskObserverSlot::default(),
        }
    }

    fn sync_applied_model_switch(&mut self) {
        let applied = self
            .applied_model_switch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(state) = applied {
            let target_changed = state.resolved.model != self.session.resolved.model
                || state.resolved.provider != self.session.resolved.provider;
            let prev_config = std::mem::replace(&mut self.session.config, state.config);
            let prev_catalog = std::mem::replace(&mut self.session.catalog, state.catalog);
            let prev_resolved = std::mem::replace(&mut self.session.resolved, state.resolved);
            let prev_provider = std::mem::replace(&mut self.session.provider, state.provider);
            if let Err(error) = self.session.rebuild_agent() {
                tracing::warn!(
                    error = %error,
                    "failed to rebuild agent after applied model switch; rolling back"
                );
                self.session.config = prev_config;
                self.session.catalog = prev_catalog;
                self.session.resolved = prev_resolved;
                self.session.provider = prev_provider;
                self.session.sync_after_rebuild();
                self.session.refresh_extension_scope();
            } else if target_changed {
                self.session.request_projector.clear_epoch_anchor();
            }
        } else {
            self.session.sync_after_rebuild();
        }
    }

    pub fn with_approval_recorder(mut self, recorder: Arc<dyn ApprovalRecorder>) -> Self {
        self.approval_recorder = Some(recorder);
        self
    }

    /// Configures a hook reporting live running subagents for
    /// [`SessionBackend::active_work`] and [`SessionBackend::is_session_idle`].
    pub fn with_active_subagents_counter(mut self, counter: ActiveSubagentCounter) -> Self {
        self.active_subagents = Some(counter);
        self
    }

    /// Installs a lock-free parent-hosted subsession control handle exposed
    /// through [`SessionBackend::subsession_control`].
    pub fn with_subsession_control(
        mut self,
        control: Arc<dyn loom_app_server::SubsessionControl>,
    ) -> Self {
        self.subsession_control = Some(control);
        self
    }

    pub fn session(&self) -> &RuntimeSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut RuntimeSession {
        &mut self.session
    }

    pub fn into_session(self) -> RuntimeSession {
        self.session
    }
}

#[async_trait]
impl SessionBackend for RuntimeSessionBackend {
    fn session_id(&self) -> String {
        self.session.session_id().to_string()
    }

    fn model(&self) -> Option<String> {
        Some(self.session.model().to_string())
    }

    fn provider(&self) -> Option<String> {
        Some(self.session.provider_name().to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.session.store()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        let _ = self.session.set_permission_broker(broker);
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.session.set_user_input_broker(broker);
    }

    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.session.set_extension_ui_broker(broker);
    }

    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.session.set_wake_notifier(notifier);
    }

    fn set_child_event_sink(&mut self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.session.set_child_event_sink(sink);
    }

    fn set_child_event_serializer(&mut self, serializer: Arc<dyn ChildEventSerializer>) {
        self.session.set_child_event_serializer(serializer);
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.session.take_wake_inputs()
    }

    fn set_user_input_pending_flag(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        self.session.set_extension_user_input_pending_flag(flag);
    }

    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        self.session.take_extension_state_updates()
    }

    fn take_extension_content_updates(&mut self) -> Vec<(String, loom_core::Message)> {
        self.session.take_extension_content_updates()
    }

    fn extension_content_drainer(&self) -> Option<loom_app_server::ExtensionContentDrainer> {
        self.session.extension_content_drainer()
    }

    fn client_ui_state(
        &self,
    ) -> (
        Vec<loom_protocol::ui_descriptors::UiDescriptor>,
        Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
    ) {
        protocol_ui_state(self.session.ui_descriptor_state())
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(
        Vec<loom_protocol::ui_descriptors::UiDescriptor>,
        Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
    )> {
        self.session
            .take_ui_descriptor_updates()
            .map(protocol_ui_state)
    }

    fn ui_resources(&self) -> Vec<loom_protocol::ui_descriptors::UiResourceDeclaration> {
        self.session.ui_resources()
    }

    fn themes(&self) -> Vec<ThemeDescriptor> {
        self.session
            .resources()
            .themes
            .iter()
            .map(|theme| ThemeDescriptor {
                name: theme.name.clone(),
                description: theme.description.clone(),
                data: theme.data.clone(),
            })
            .collect()
    }

    fn diagnostics(&self) -> Vec<loom_protocol::DiagnosticEntry> {
        self.session.mcp_diagnostics()
    }

    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        Some(Arc::new(SessionModelSwitchHandle {
            slot: self.session.model_switch_slot(),
            session_id_shared: self.session.session_id_shared(),
            store: self.session.store(),
            live_state: self.session.live_state.clone(),
            services: self.session.services.clone(),
            hook_config: self.session.hook_config.clone(),
            provider_override: self.session.provider_override.clone(),
            request_projector: self.session.request_projector().clone(),
            #[cfg(feature = "extensions")]
            composite_host: self.session.composite_host.clone(),
            applied: Arc::clone(&self.applied_model_switch),
        }))
    }

    fn subsession_control(&self) -> Option<Arc<dyn loom_app_server::SubsessionControl>> {
        self.subsession_control.clone()
    }

    fn task_control(&self) -> Option<Arc<dyn loom_app_server::TaskControl>> {
        #[cfg(feature = "tasks")]
        {
            self.session.task_registry().map(|registry| {
                Arc::new(crate::app_server_tasks::RuntimeTaskControl::new(
                    Arc::clone(registry),
                    self.session.session_id_shared(),
                )) as Arc<dyn loom_app_server::TaskControl>
            })
        }
        #[cfg(not(feature = "tasks"))]
        {
            None
        }
    }

    fn set_task_event_sink(&mut self, sink: loom_app_server::TaskEventSink) {
        #[cfg(feature = "tasks")]
        if let Some(registry) = self.session.task_registry() {
            self.task_observer.install(
                Arc::clone(registry),
                self.session.session_id_shared(),
                sink,
            );
        }
        #[cfg(not(feature = "tasks"))]
        let _ = sink;
    }

    fn command_completer(&self) -> Option<Arc<dyn loom_app_server::CommandCompleter>> {
        #[cfg(feature = "extensions")]
        {
            crate::app_server_complete::refresh_alias_map(
                &self.completer_aliases,
                &self.session.command_infos(),
            );
            let scope_provider = self.session.live_scope_provider("command_complete");
            Some(Arc::new(
                crate::app_server_complete::RuntimeCommandCompleter::new(
                    self.session.composite_host.clone(),
                    scope_provider,
                    Arc::clone(&self.completer_aliases),
                ),
            ))
        }
        #[cfg(not(feature = "extensions"))]
        {
            Some(Arc::new(
                crate::app_server_complete::RuntimeCommandCompleter::new(),
            ))
        }
    }

    async fn notify_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        self.session.notify_settled(reason, error).await;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(SessionSteerSink(self.session.steering_handle()))
    }

    fn prepare_turn_steering(&mut self) -> Box<dyn SteerSink> {
        Box::new(SessionSteerSink(self.session.prepare_turn_steering()))
    }

    fn drain_undelivered_steers(&mut self) -> Vec<AgentInput> {
        self.session.drain_undelivered_steers()
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = SessionInfo::default();
        info.model = Some(self.session.model().to_string());
        let active_provider = self.session.active_provider_name();
        info.provider = Some(if active_provider == crate::UNCONFIGURED_PROVIDER_NAME {
            active_provider.to_string()
        } else {
            self.session.provider_name().to_string()
        });
        info.metadata.insert(
            "active_provider".to_string(),
            serde_json::Value::String(active_provider.to_string()),
        );
        info.permission_mode = Some(self.session.permission_mode().as_str().to_string());
        info.thinking_level = self.session.thinking_level().map(str::to_string);
        if let Some(response_model) = self.session.latest_response_model().ok().flatten() {
            info.metadata.insert(
                "response_model".to_string(),
                serde_json::Value::String(response_model),
            );
        }
        let diagnostics = self.session.protocol_resource_diagnostics();
        if !diagnostics.is_empty()
            && let Ok(value) = serde_json::to_value(diagnostics)
        {
            info.metadata
                .insert("resource_diagnostics".to_string(), value);
        }
        info
    }

    fn context_window(&self) -> Option<u64> {
        Some(self.session.effective_context_window())
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        let usage = self.session.context_usage().ok()??;
        Some(ContextUsage {
            prompt_tokens: usage.prompt_tokens,
            context_window: usage.context_window,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
        })
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        self.session.set_thinking_level(level)
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.approval_recorder.clone()
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |event: &AgentEvent| on_event(event);
        let result = self.session.run_turn(input, cancel, &mut forward).await;
        self.sync_applied_model_switch();
        result
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |event: &AgentEvent| on_event(event);
        let result = self
            .session
            .run_wake_turn(input, cancel, &mut forward)
            .await;
        self.sync_applied_model_switch();
        result
    }

    async fn resume_suspension(
        &mut self,
        interaction_id: &str,
        resolution: loom_core::InteractionResolution,
        cancel: CancellationToken,
        on_prepared: Option<tokio::sync::oneshot::Sender<Result<(), LoomError>>>,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let plan = match self
            .session
            .prepare_suspension_resume(interaction_id, resolution)
        {
            Ok(plan) => {
                if let Some(tx) = on_prepared {
                    let _ = tx.send(Ok(()));
                }
                plan
            }
            Err(error) => {
                if let Some(tx) = on_prepared {
                    let _ = tx.send(Err(error.clone()));
                }
                return Err(error);
            }
        };
        let mut forward = |event: &AgentEvent| on_event(event);
        let result = self
            .session
            .execute_prepared_suspension(plan, cancel, &mut forward)
            .await;
        self.sync_applied_model_switch();
        result
    }

    fn reload_extensions(&mut self) -> bool {
        self.session.reload_extensions()
    }

    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        self.session.try_reload_extensions()
    }

    async fn reload_resources(
        &mut self,
        _session_id: &str,
    ) -> Result<ResourceReloadResult, LoomError> {
        if !self.is_session_idle() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "cannot reload resources while session is busy",
            ));
        }
        let report = self.session.reload_resources()?;
        Ok(ResourceReloadResult {
            added: report.added,
            updated: report.updated,
            removed: report.removed,
            invalid: report.invalid,
            generation: report.generation,
            diagnostics: report
                .diagnostics
                .into_iter()
                .map(crate::session::extensions::protocol_resource_diagnostic)
                .collect(),
            model_index_changed: report.model_index_changed,
            commands_changed: report.commands_changed,
        })
    }

    fn resource_diagnostics(&self) -> Vec<ResourceDiagnosticInfo> {
        self.session.protocol_resource_diagnostics()
    }

    async fn compact(&mut self, cancel: CancellationToken) -> Result<bool, LoomError> {
        self.session
            .compact_with_cancel(true, cancel)
            .await
            .map(|entry| entry.is_some())
    }

    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        let totals = self.session.usage_totals().ok()?;
        let mut summary = SessionUsageSummary {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cost_usd: None,
        };
        for model in totals {
            summary.input_tokens = summary.input_tokens.saturating_add(model.input_tokens);
            summary.output_tokens = summary.output_tokens.saturating_add(model.output_tokens);
            summary.cache_read_input_tokens = summary
                .cache_read_input_tokens
                .saturating_add(model.cache_read_input_tokens);
            summary.cache_creation_input_tokens = summary
                .cache_creation_input_tokens
                .saturating_add(model.cache_creation_input_tokens);
        }
        Some(summary)
    }

    fn models(&self) -> Vec<ModelSummary> {
        model_list_summaries(self.session.model_catalog())
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.set_model_with_provider(model, None).await
    }

    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        if self
            .session
            .model_info_for_provider(model, provider)
            .is_none()
        {
            let display = match provider {
                Some(provider) => format!("{provider}/{model}"),
                None => model.to_string(),
            };
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {display}"),
            ));
        }
        self.session.switch_model_with_provider(model, provider)
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        if !self.session.is_valid_permission_mode(mode) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown permission mode: {mode}"),
            ));
        }
        self.session.set_permission_mode(PermissionMode::new(mode))
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let entry_id = match from_entry_id {
            Some(entry_id) => entry_id,
            None => self
                .session
                .load_session()?
                .leaf
                .ok_or_else(|| LoomError::session("session has no leaf to fork"))?,
        };
        self.session.fork(&entry_id).await?;
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.session.switch_leaf(entry_id, summarize).await
    }

    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        let infos = self.session.command_infos();
        #[cfg(feature = "extensions")]
        crate::app_server_complete::refresh_alias_map(&self.completer_aliases, &infos);
        Ok(infos)
    }

    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.session.run_command_outcome(name, arguments).await
    }

    fn take_commands_changed(&mut self) -> bool {
        let changed = self.session.take_commands_changed();
        #[cfg(feature = "extensions")]
        if changed {
            crate::app_server_complete::refresh_alias_map(
                &self.completer_aliases,
                &self.session.command_infos(),
            );
        }
        changed
    }

    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok(self.session.extension_infos())
    }

    fn is_session_idle(&self) -> bool {
        let (_, subagents) = self.active_work();
        self.session.is_session_idle() && subagents == 0
    }

    fn active_work(&self) -> (usize, usize) {
        #[cfg(feature = "tasks")]
        let background_tasks = self.session.task_registry().map_or(0, |registry| {
            registry.active_count(self.session.session_id())
        });
        #[cfg(not(feature = "tasks"))]
        let background_tasks = 0;
        let subagents = self
            .active_subagents
            .as_ref()
            .map_or(0, |counter| counter(self.session.session_id()));
        (background_tasks, subagents)
    }

    async fn call_extension_rpc(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, LoomError> {
        #[cfg(not(feature = "extensions"))]
        let _ = &params;
        #[cfg(feature = "extensions")]
        if let Some(composite) = self.session.composite_host() {
            let rpc_meta = composite
                .contributions()
                .rpc_methods()
                .find(|entry| entry.qualified_name() == method)
                .map(|entry| (entry.extension_id.clone(), composite.current_generation()));
            if let Some((extension_id, generation)) = rpc_meta {
                self.session.authorize_privileged_action(
                    method,
                    &params,
                    loom_core::ToolOrigin::extension(extension_id),
                    Some(generation),
                )?;
                return composite
                    .invoke_extension_rpc(
                        method,
                        params,
                        self.session.main_scope(),
                        loom_core::CancellationToken::new(),
                    )
                    .await
                    .map_err(|err| match err {
                        loom_ext::abi::ServiceError::NotFound(_) => {
                            loom_app_server::method_not_found_error(method)
                        }
                        other => other.to_loom_error(),
                    });
            }
        }
        Err(loom_app_server::method_not_found_error(method))
    }
}

/// Builds the backend factory used by `serve`: creates new sessions or
/// resumes persisted ones using explicit paths, config, options, hooks, and an
/// optional provider override.
pub fn app_server_factory(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> BackendFactory {
    app_server_factory_with_default_model(paths, config, options, hooks, provider_override, "")
}

/// Backend factory variant with an explicit fallback model id used when
/// neither the request nor the config selects a model.
pub fn app_server_factory_with_default_model(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: &'static str,
) -> BackendFactory {
    build_app_server_factory(
        paths,
        config,
        options,
        hooks,
        provider_override,
        default_model,
        None,
    )
}

/// Backend factory variant that installs a host-supplied approval recorder on
/// every created backend, for hosts that persist remembered approvals across
/// sessions or processes instead of using [`RuntimeApprovalRecorder`].
pub fn app_server_factory_with_approval_recorder(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    approval_recorder: Arc<dyn ApprovalRecorder>,
) -> BackendFactory {
    build_app_server_factory(
        paths,
        config,
        options,
        hooks,
        provider_override,
        "",
        Some(approval_recorder),
    )
}

fn build_app_server_factory(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: &'static str,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
) -> BackendFactory {
    Arc::new(move |request: BackendRequest| {
        let mut session_config = config.clone();
        let services = SessionServices::new(paths.clone(), options.clone());
        let catalog =
            try_build_catalog_with_base(&session_config, services.base_model_catalog().clone())?;
        let env_store = services.api_key_store();
        let env_keys = hooks
            .env_keys
            .clone()
            .unwrap_or_else(|| EnvKeys::new("", "", ""));
        let env = |key: &str| {
            if key.is_empty() {
                None
            } else {
                env_store.get(key)
            }
        };
        if request.model.is_none()
            && let Some(session_id) = request.session_id.as_deref()
            && let Ok(existing) = services.session_store().load(session_id)
        {
            apply_persisted_model(&mut session_config, &catalog, &existing);
        }
        let resolved = resolve_requested_model(
            &mut session_config,
            &catalog,
            &env_keys,
            default_model,
            request.model.as_deref(),
            &env,
        )?;
        let session = match request.session_id {
            Some(session_id) => RuntimeSession::resume(
                paths.clone(),
                session_config,
                resolved,
                session_id,
                provider_override.clone(),
                options.clone(),
                hooks.clone(),
            ),
            None => RuntimeSession::new(
                paths.clone(),
                session_config,
                resolved,
                provider_override.clone(),
                options.clone(),
                hooks.clone(),
            ),
        }
        .map_err(map_missing_session)?;
        let backend = RuntimeSessionBackend::new(session);
        let backend = match approval_recorder.clone() {
            Some(recorder) => backend.with_approval_recorder(recorder),
            None => backend,
        };
        Ok(Box::new(backend))
    })
}

fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}
