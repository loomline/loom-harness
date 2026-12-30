//! Session-scoped extension runtime accessors, settled dispatch, control
//! processing, and session switching for [`RuntimeSession`].

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[cfg(feature = "app-server")]
use loom_app_server::WakeInput;
use loom_core::{AgentEndReason, ErrorKind, LoomError, NestedToolCallRecord};
use loom_ext::abi::{AbiExecutionScope, BackgroundWorkSummary, SessionControlRequest};
#[cfg(feature = "extensions")]
use loom_ext::abi::{LifecycleEvent, SessionMutation, SessionStartReason};
use loom_protocol::results::ExtensionInfo;
#[cfg(feature = "extensions")]
use loom_session::ExtensionStateSnapshot as SessionExtensionStateSnapshot;

#[cfg(feature = "app-server")]
use crate::extension_ui::ExtensionUiSlot;

use super::RuntimeSession;
use super::build::session_scope;
pub(crate) use super::extensions_load::{ExtensionLoadInputs, load_session_extensions};

#[path = "background.rs"]
mod background;
#[path = "live_state.rs"]
mod live_state;
pub(crate) use live_state::LiveSessionState;

/// Lock-free callback draining client-visible extension content updates for
/// the live session without locking [`RuntimeSession`].
pub type ExtensionContentDrainer = Arc<dyn Fn() -> Vec<(String, loom_core::Message)> + Send + Sync>;

pub(crate) fn protocol_resource_diagnostic(
    diag: loom_resources::ResourceDiagnostic,
) -> loom_protocol::results::ResourceDiagnosticInfo {
    use loom_protocol::results::{DiagnosticSeverity, ResourceDiagnosticInfo};
    use loom_resources::ResourceDiagnosticSeverity;
    ResourceDiagnosticInfo {
        code: diag.code.as_str().to_string(),
        severity: match diag.severity {
            ResourceDiagnosticSeverity::Error => DiagnosticSeverity::Error,
            ResourceDiagnosticSeverity::Warning => DiagnosticSeverity::Warning,
            ResourceDiagnosticSeverity::Info => DiagnosticSeverity::Info,
        },
        kind: diag.kind.map(|kind| kind.as_str().to_string()),
        name: diag.name,
        path: diag.path.display().to_string(),
        replaced_path: diag.replaced_path.map(|path| path.display().to_string()),
        message: diag.message,
    }
}

#[cfg(feature = "extensions")]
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

#[cfg(all(feature = "app-server", feature = "extensions"))]
fn protocol_wake_input(wake: loom_ext::abi::ExtensionWakeInput) -> WakeInput {
    let input = WakeInput::entry_backed(wake.input);
    if wake.queue_only {
        input.queue_only()
    } else {
        input
    }
}

impl RuntimeSession {
    pub fn last_trigger(&self) -> String {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller.admitter.last_trigger(&self.session_id);
        }
        self.last_trigger
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn set_last_trigger(&self, trigger: impl Into<String>) {
        let trigger = trigger.into();
        *self
            .last_trigger
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = trigger.clone();
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            controller
                .admitter
                .set_last_trigger(&self.session_id, trigger);
        }
    }

    #[cfg(feature = "app-server")]
    pub fn extension_ui_slot(&self) -> ExtensionUiSlot {
        self.extension_ui_slot.clone()
    }

    /// Install or clear the app-server protocol UI broker read at call time by
    /// extension UI services.
    #[cfg(feature = "app-server")]
    pub fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        *self
            .extension_ui_slot
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = broker;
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
    #[cfg(feature = "app-server")]
    pub fn set_child_event_serializer(
        &self,
        serializer: Arc<dyn loom_app_server::ChildEventSerializer>,
    ) {
        *self
            .child_event_serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(serializer);
    }

    #[cfg(feature = "app-server")]
    pub fn child_event_serializer(&self) -> Option<Arc<dyn loom_app_server::ChildEventSerializer>> {
        self.child_event_serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Run one child event's persistence and forwarding critical section under
    /// the installed serializer when present.
    pub fn serialize_child_event<T>(&self, run: impl FnOnce() -> T) -> T {
        #[cfg(feature = "app-server")]
        if let Some(serializer) = self.child_event_serializer() {
            let mut run = Some(run);
            let mut result: Option<T> = None;
            serializer.serialize(&mut || {
                if result.is_none()
                    && let Some(run) = run.take()
                {
                    result = Some(run());
                }
            });
            return result.expect("child event serializer must invoke the callback");
        }
        run()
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
        #[cfg(feature = "extensions")]
        if let Some(host) = &self.composite_host {
            let generation = host.current_generation();
            let infos = host
                .extension_infos()
                .into_iter()
                .map(|info| ExtensionInfo {
                    name: info.name,
                    version: info.version,
                    source: info.source,
                    api_version: info.api_version,
                    capabilities: info.capabilities,
                    errors: info
                        .errors
                        .into_iter()
                        .map(|error| {
                            format!(
                                "{} ({}): {}",
                                error.extension_id, error.runtime_kind, error.message
                            )
                        })
                        .collect(),
                })
                .collect();
            return (generation, infos);
        }
        (0, Vec::new())
    }

    /// Effective byte budget for skill metadata rendering and truncation
    /// diagnostics.
    pub fn skills_metadata_budget(&self) -> Option<usize> {
        self.hook_config
            .skills_metadata_max_bytes
            .unwrap_or(self.resource_snapshot.resources().metadata_budget_bytes)
    }

    /// Combined, deduplicated, deterministically sorted resource diagnostics
    /// (discovery diagnostics, unrepresented load errors, metadata truncation
    /// warnings, command registration diagnostics, and any before-turn reload
    /// failure warnings).
    pub fn resource_diagnostics(&self) -> Vec<loom_resources::ResourceDiagnostic> {
        let mut diagnostics = self.resource_snapshot().diagnostics.clone();
        let command_diagnostics = self.command_registry_diagnostics();
        let has_extra =
            !command_diagnostics.is_empty() || !self.reload_warning_diagnostics.is_empty();
        if has_extra {
            diagnostics.extend(command_diagnostics);
            diagnostics.extend(self.reload_warning_diagnostics.iter().cloned());
            loom_resources::sort_diagnostics(&mut diagnostics);
            diagnostics.dedup();
        }
        diagnostics
    }

    /// Resource diagnostics shaped for wire protocol responses and
    /// `SessionInfo.metadata`.
    pub fn protocol_resource_diagnostics(
        &self,
    ) -> Vec<loom_protocol::results::ResourceDiagnosticInfo> {
        self.resource_diagnostics()
            .into_iter()
            .map(protocol_resource_diagnostic)
            .collect()
    }

    pub fn main_scope(&self) -> AbiExecutionScope {
        let metadata = self
            .hook_config
            .scope_metadata_provider
            .as_ref()
            .map(|provider| provider())
            .unwrap_or_default();
        let trigger = self.last_trigger();
        let permission_mode = self.live_permission_mode();
        let mut scope = session_scope(
            &self.session_id,
            &self.workspace,
            self.services.config_dir(),
            &self.resolved,
            &permission_mode,
            &trigger,
            metadata,
        );
        scope.background_work = self.background_work_summary();
        scope
    }

    /// Whether the session has no active turn, jobs, tasks, or queued background work.
    pub fn is_session_idle(&self) -> bool {
        let turn_idle = self
            .active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
        #[cfg(feature = "extensions")]
        let ext_idle = self
            .composite_host
            .as_ref()
            .is_none_or(|host| host.is_idle(&self.session_id));
        #[cfg(not(feature = "extensions"))]
        let ext_idle = true;
        #[cfg(feature = "tasks")]
        let tasks_idle = self
            .task_registry
            .as_ref()
            .is_none_or(|registry| registry.active_count(&self.session_id) == 0);
        #[cfg(not(feature = "tasks"))]
        let tasks_idle = true;
        let bg_idle = self
            .hook_config
            .background_input_hook
            .as_ref()
            .is_none_or(|hook| {
                let summary = hook.summary_for_session(&self.session_id);
                summary.active == 0 && summary.queued == 0
            });
        turn_idle && ext_idle && tasks_idle && bg_idle
    }

    pub fn background_work_summary(&self) -> BackgroundWorkSummary {
        let host = self
            .hook_config
            .background_input_hook
            .as_ref()
            .map(|hook| hook.summary_for_session(&self.session_id))
            .unwrap_or_default();
        #[cfg(feature = "extensions")]
        let (ext_active, ext_queued) = self
            .extension_controller
            .as_ref()
            .map(|controller| {
                (
                    controller.jobs.active_job_count(&self.session_id),
                    controller.admitter.queued_wake_count(&self.session_id),
                )
            })
            .unwrap_or((0, 0));
        #[cfg(not(feature = "extensions"))]
        let (ext_active, ext_queued) = (0usize, 0usize);
        BackgroundWorkSummary {
            active: ext_active.saturating_add(host.active),
            queued: ext_queued.saturating_add(host.queued),
        }
    }

    pub fn set_extension_user_input_pending_flag(&self, flag: Arc<AtomicBool>) {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            controller.admitter.set_user_input_pending_flag(Some(flag));
        }
        #[cfg(not(feature = "extensions"))]
        let _ = flag;
    }

    pub fn take_extension_state_updates(&self) -> Vec<loom_protocol::ExtensionStateSnapshot> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller
                .session_log
                .take_state_updates()
                .into_iter()
                .map(protocol_state_snapshot)
                .collect();
        }
        Vec::new()
    }

    pub fn take_extension_content_updates(&self) -> Vec<(String, loom_core::Message)> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller
                .session_log
                .take_content_updates_for_session(&self.session_id);
        }
        Vec::new()
    }

    /// Returns a lock-free drainer for client-visible extension content updates
    /// scoped to the session's live id (so it stays valid across session
    /// switches and while a turn holds the backend lock).
    pub fn extension_content_drainer(&self) -> Option<ExtensionContentDrainer> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            let session_log = Arc::clone(&controller.session_log);
            let session_id_shared = self.session_id_shared();
            return Some(Arc::new(move || {
                let session_id = session_id_shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                session_log.take_content_updates_for_session(&session_id)
            }));
        }
        None
    }

    pub fn ui_descriptor_state(
        &self,
    ) -> (
        Vec<loom_ui_contract::UiDescriptor>,
        Vec<loom_ui_contract::UiRenderDescriptor>,
    ) {
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let (mut descriptors, mut renders) = self.hook_config.collect_host_ui_descriptors();
        #[cfg(feature = "extensions")]
        if let Some(ui) = self.composite_host.as_ref().and_then(|host| host.ui()) {
            descriptors.extend(ui.descriptors_for_session(&self.session_id));
            renders.extend(ui.render_descriptors_for_session(&self.session_id));
        }
        (descriptors, renders)
    }

    pub fn take_ui_descriptor_updates(
        &self,
    ) -> Option<(
        Vec<loom_ui_contract::UiDescriptor>,
        Vec<loom_ui_contract::UiRenderDescriptor>,
    )> {
        #[cfg(feature = "extensions")]
        {
            self.composite_host
                .as_ref()
                .and_then(|host| host.ui())
                .and_then(|ui| ui.take_updates_for_session(&self.session_id))
        }
        #[cfg(not(feature = "extensions"))]
        None
    }

    /// Clear every UI descriptor and render descriptor owned by extensions.
    pub fn clear_ui_descriptors(&self) {
        #[cfg(feature = "extensions")]
        if let Some(ui) = self.composite_host.as_ref().and_then(|host| host.ui()) {
            ui.clear_descriptors_for_session(&self.session_id);
        }
    }

    /// Declared `ui://` resources owned by the active extension generation for
    /// this session.
    pub fn ui_resources(&self) -> Vec<loom_ui_contract::UiResourceDeclaration> {
        #[cfg(feature = "extensions")]
        if let Some(ui) = self.composite_host.as_ref().and_then(|host| host.ui()) {
            return ui.resources_for_session(&self.session_id);
        }
        Vec::new()
    }

    #[cfg(feature = "app-server")]
    pub fn take_extension_wake_inputs(&self) -> Vec<WakeInput> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller
                .admitter
                .take_wake_inputs(&self.session_id)
                .into_iter()
                .map(protocol_wake_input)
                .collect();
        }
        Vec::new()
    }

    #[cfg(feature = "app-server")]
    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        let mut inputs = self.take_extension_wake_inputs();
        if let Some(hook) = &self.hook_config.background_input_hook {
            inputs.extend(hook.take_wake_inputs(&self.session_id));
        }
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry {
            inputs.extend(
                registry
                    .take_wake_inputs(&self.session_id)
                    .into_iter()
                    .map(|wake| WakeInput {
                        input: wake.input,
                        entry_backed: wake.entry_backed,
                        reserved_slot: wake.reserved_slot,
                        queue_only: wake.queue_only,
                    }),
            );
        }
        inputs
    }

    pub fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller.nested_tool.nested_tool_records();
        }
        Vec::new()
    }

    pub(crate) fn sync_extension_runtime_context(&self) {
        let scope = self.main_scope();
        #[cfg(feature = "extensions")]
        {
            if let Some(host) = &self.composite_host {
                host.set_active_scope(scope);
            }
            if let Some(controller) = &self.extension_controller {
                controller.job_executor.set_usage_observer(
                    self.hook_config.summarizer_budget.clone().map(|budget| {
                        Arc::new(move |usage: &loom_core::Usage| {
                            budget.record_usage(usage);
                        }) as crate::extensions::UsageObserver
                    }),
                );
                controller.job_executor.set_model_context(Some(
                    crate::extensions::ModelRuntimeContext {
                        provider: self.provider.clone(),
                        model: self.resolved.model.clone(),
                        params: self.resolved.params.clone(),
                        max_output_tokens: u32::try_from(
                            self.resolved.info.effective.max_output_tokens,
                        )
                        .ok()
                        .filter(|limit| *limit > 0),
                        execution: Some(
                            loom_core::ExecutionRef::new(&self.session_id, "runtime", "session")
                                .with_branch(Some(self.branch_id.clone())),
                        ),
                    },
                ));
                let background_hook = self.hook_config.background_input_hook.clone();
                let bg_session_id = self.session_id.clone();
                controller
                    .admitter
                    .set_background_source(background_hook.map(|hook| {
                        Arc::new(move || hook.summary_for_session(&bg_session_id))
                            as Arc<dyn Fn() -> BackgroundWorkSummary + Send + Sync>
                    }));
                controller
                    .admitter
                    .set_steer_target(&self.session_id, Some(self.steering_handle()));
                controller
                    .nested_tool
                    .register_agent(&self.session_id, self.agent.clone());
                controller.model_control.update_snapshot(
                    &self.session_id,
                    crate::extensions::ModelControlSnapshot {
                        model: self.resolved.model.clone(),
                        provider: self.resolved.provider.clone(),
                        thinking_level: self.config.thinking.clone(),
                        context_window: self.resolved.info.effective.context_window as u64,
                        catalog: self.catalog.clone(),
                    },
                );
                super::tool_control::sync_tool_control_toolkit(
                    Some(controller),
                    &self.session_id,
                    &self.toolkit,
                    self.store.as_ref(),
                    false,
                );
            }
        }
        #[cfg(not(feature = "extensions"))]
        let _ = scope;
    }

    /// Note explicit user input on the extension admission gate (resets
    /// consecutive extension turns, settled wake budget, and interrupted state).
    pub fn note_user_prompt(&mut self) {
        self.settled_wake_continuations = 0;
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            controller.admitter.note_user_prompt(&self.session_id);
        }
    }

    /// Number of consecutive post-settle wake continuations consumed since
    /// the last user turn.
    pub fn settled_wake_continuations(&self) -> usize {
        self.settled_wake_continuations
    }

    /// Configured maximum consecutive post-settle wake continuations.
    pub fn max_settled_wake_continuations(&self) -> usize {
        self.services.max_settled_wake_continuations()
    }

    /// Dispatch `agent_settled` handlers when idle and return how many new wake
    /// inputs were queued.
    pub async fn dispatch_settled(
        &mut self,
        trigger: &str,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) -> Result<usize, LoomError> {
        let max_wakes = self.services.max_settled_wake_continuations();
        if self.settled_wake_continuations >= max_wakes {
            tracing::debug!(
                session_id = %self.session_id,
                used = self.settled_wake_continuations,
                max = max_wakes,
                "skipping agent_settled dispatch: cross-wake settle budget exhausted"
            );
            return Ok(0);
        }
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let before_queued = self.extension_controller.as_ref().map_or(0, |controller| {
                controller.admitter.queued_wake_count(&self.session_id)
            });
            let mut scope = self.main_scope();
            scope.trigger = Some(trigger.to_string());
            let branch = self.load_session()?.leaf.clone();
            host.dispatch_lifecycle(
                LifecycleEvent::AgentSettled {
                    branch,
                    reason,
                    error,
                },
                scope,
            )
            .await?;
            let after_queued = self.extension_controller.as_ref().map_or(0, |controller| {
                controller.admitter.queued_wake_count(&self.session_id)
            });
            let newly_queued = after_queued.saturating_sub(before_queued);
            if newly_queued > 0 {
                self.settled_wake_continuations = self.settled_wake_continuations.saturating_add(1);
            }
            return Ok(newly_queued);
        }
        #[cfg(not(feature = "extensions"))]
        let _ = (trigger, reason, error);
        Ok(0)
    }

    /// Apply queued extension session controls in order. Stale controls or
    /// controls targeting another session are dropped at apply time.
    pub async fn process_extension_control_requests(&mut self) -> Result<(), LoomError> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = self.extension_controller.clone() {
            let requests = controller.session_control.take_control_requests();
            for item in requests {
                let current_generation = controller.host.current_generation();
                if item.generation != current_generation || item.session_id != self.session_id {
                    tracing::debug!(
                        extension = %item.extension_id,
                        generation = item.generation,
                        current_generation,
                        session_id = %item.session_id,
                        "dropping stale extension session control request"
                    );
                    continue;
                }
                self.apply_extension_control_request(item.extension_id, item.request)
                    .await?;
            }
            let model_requests = controller.model_control.take_requests();
            for item in model_requests {
                let current_generation = controller.host.current_generation();
                if item.generation != current_generation || item.session_id != self.session_id {
                    tracing::debug!(
                        extension = %item.extension_id,
                        generation = item.generation,
                        current_generation,
                        session_id = %item.session_id,
                        "dropping stale extension model control request"
                    );
                    continue;
                }
                match item.request {
                    crate::extensions::ModelControlRequest::SetModel { model } => {
                        self.switch_model(&model)?;
                    }
                    crate::extensions::ModelControlRequest::SetThinkingLevel { thinking_level } => {
                        self.set_thinking_level(&thinking_level)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Apply one validated extension session control request.
    pub async fn apply_extension_control_request(
        &mut self,
        extension_id: String,
        request: SessionControlRequest,
    ) -> Result<(), LoomError> {
        match request {
            SessionControlRequest::Compact { instructions } => {
                if let Err(error) = self
                    .compact_with_options_and_cancel(
                        true,
                        instructions,
                        loom_core::CancellationToken::new(),
                    )
                    .await
                {
                    tracing::warn!(
                        extension = %extension_id,
                        error = %error,
                        "extension compact request failed"
                    );
                }
            }
            SessionControlRequest::Fork { entry_id } => {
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
            SessionControlRequest::SwitchSession { session_id } => {
                self.switch_session(&session_id).await?;
            }
            SessionControlRequest::NavigateTree { entry_id } => {
                let _ = self.switch_leaf(&entry_id, false).await?;
            }
            SessionControlRequest::Rename { title } => {
                let _ = self.set_session_name(&title)?;
            }
            SessionControlRequest::Reload => {
                self.reload_extensions();
            }
            SessionControlRequest::Shutdown => {
                #[cfg(feature = "extensions")]
                if let Some(controller) = &self.extension_controller {
                    controller.clear_session(&self.session_id).await;
                    controller.admitter.set_shutdown(&self.session_id, true);
                }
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
    /// emit `agent_settled` when idle, then apply any controls emitted during
    /// settlement.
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
        if !self.is_session_idle() {
            return;
        }
        let trigger = self.last_trigger();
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
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            host.check_session_mutation(
                &SessionMutation::Switch {
                    target_entry_id: session_id.to_string(),
                },
                &scope,
            )
            .await?;
        }
        let old_id = self.session_id.clone();
        self.apply_switch_session(session_id)?;
        if session_id != old_id {
            self.notify_branch_changed(&old_id, None).await;
        }
        Ok(())
    }

    /// Synchronous variant of [`Self::switch_session`] for hosts whose
    /// extension lifecycle callbacks are synchronous.
    pub fn switch_session_sync(&mut self, session_id: &str) -> Result<(), LoomError> {
        self.validate_switch_session(session_id)?;
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            let target = session_id.to_string();
            crate::extensions::spec::block_on_runtime(async move {
                host.check_session_mutation(
                    &SessionMutation::Switch {
                        target_entry_id: target,
                    },
                    &scope,
                )
                .await
            })?;
        }
        let old_id = self.session_id.clone();
        self.apply_switch_session(session_id)?;
        if session_id != old_id {
            self.notify_branch_changed_sync(&old_id, None);
        }
        Ok(())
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
        self.permission_mode = self.live_permission_mode();
        let old_id = self.session_id.clone();
        let target_session = self.store.load(session_id)?;
        let new_branch_id = if target_session.branch_id.is_empty() {
            loom_session::DEFAULT_BRANCH_ID.to_string()
        } else {
            target_session.branch_id.clone()
        };
        let old_branch_id = self.branch_id.clone();
        let old_lease = self
            .writer_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let new_lease = if session_id == old_id {
            old_lease.clone()
        } else {
            super::recovery::acquire_session_lease(
                self.raw_store.as_ref(),
                session_id,
                self.services.acquire_writer_lease(),
                false,
            )?
        };
        let old_trigger = self.last_trigger();
        let old_groups = self.activated_groups.clone();
        let old_tools = self.activated_tools.clone();
        let old_toolkit = self.toolkit.clone();
        let old_settled_wake_continuations = self.settled_wake_continuations;
        if let Some(hook) = &self.hook_config.session_switch_hook {
            hook.before_switch(&old_id, session_id);
        }
        self.session_id = session_id.to_string();
        self.branch_id = new_branch_id;
        *self.writer_lease.lock().unwrap_or_else(|e| e.into_inner()) = new_lease.clone();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = self.session_id.clone();
        self.set_last_trigger("resume");
        if session_id != old_id {
            let (target_groups, target_tools) =
                super::activation::read_persisted_activation(&target_session);
            self.activated_groups = target_groups;
            self.activated_tools = target_tools;
            self.toolkit = loom_core::Toolkit::new(Vec::new(), Vec::new());
            self.settled_wake_continuations = 0;
        }
        if let Err(error) = self.rebuild_agent() {
            self.session_id = old_id.clone();
            self.branch_id = old_branch_id;
            *self.writer_lease.lock().unwrap_or_else(|e| e.into_inner()) = old_lease;
            if session_id != old_id
                && let Some(lease) = new_lease
            {
                let _ = self.raw_store.release_writer(&lease);
            }
            *self
                .session_id_shared
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = old_id.clone();
            self.activated_groups = old_groups;
            self.activated_tools = old_tools;
            self.toolkit = old_toolkit;
            self.settled_wake_continuations = old_settled_wake_continuations;
            self.set_last_trigger(old_trigger);
            if let Some(hook) = &self.hook_config.session_switch_hook {
                hook.on_rollback(&old_id);
            }
            let _ = self.rebuild_agent();
            self.refresh_extension_scope();
            return Err(error);
        }
        if session_id != old_id {
            self.prompt_capture.reset();
            self.request_projector.reset_for_session_switch();
            super::context_controls::seed_projector_cache(
                &self.request_projector,
                self.store.as_ref(),
                session_id,
            );
            self.error_evidence.reload_from_session(&target_session);
            self.clear_loop_guard();
            self.compaction_thrash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_all();
            if let Some(lease) = old_lease {
                let _ = self.raw_store.release_writer(&lease);
            }
        }
        #[cfg(feature = "mcp")]
        if let Some(mcp) = &mut self.mcp
            && mcp.shutdown_extension_servers()
        {
            let _ = self.rebuild_agent();
        }
        #[cfg(feature = "extensions")]
        {
            if let Some(controller) = &self.extension_controller {
                if session_id != old_id {
                    let controller_owned = Arc::clone(controller);
                    let old_id_owned = old_id.clone();
                    crate::extensions::spec::block_on_runtime(async move {
                        controller_owned.clear_session(&old_id_owned).await;
                    });
                    controller
                        .ui
                        .reset_descriptors_for_session(&self.session_id);
                }
                controller.admitter.set_local_user_pending(false);
            }
            if let Some(host) = &self.composite_host {
                let host = Arc::clone(host);
                let scope = self.main_scope();
                let target_id = self.session_id.clone();
                let _ = crate::extensions::spec::block_on_runtime(async move {
                    host.dispatch_lifecycle(
                        LifecycleEvent::SessionStart {
                            reason: SessionStartReason::Switch,
                            session_id: Some(target_id),
                        },
                        scope,
                    )
                    .await
                });
            }
        }
        self.skill_load_cache.clear();
        self.steer_router.reset();
        let _ = self.model_switch_slot.take();
        self.sync_extension_runtime_context();
        self.refresh_extension_scope();
        Ok(())
    }

    /// Build a scope provider closure that reads live session id, model,
    /// provider, and permission mode on every invocation.
    #[cfg(feature = "extensions")]
    pub(crate) fn live_scope_provider(
        &self,
        trigger: &'static str,
    ) -> Arc<dyn Fn() -> AbiExecutionScope + Send + Sync> {
        let session_id_shared = Arc::clone(&self.session_id_shared);
        let live_state = self.live_state.clone();
        let workspace = self.workspace.clone();
        let config_dir = self.services.config_dir().map(std::path::Path::to_path_buf);
        let metadata_provider = self.hook_config.scope_metadata_provider.clone();
        Arc::new(move || {
            let current_id = session_id_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (resolved, permission_mode) = live_state.scope_fields();
            let metadata = metadata_provider
                .as_ref()
                .map(|provider| provider())
                .unwrap_or_default();
            session_scope(
                &current_id,
                &workspace,
                config_dir.as_deref(),
                &resolved,
                &permission_mode,
                trigger,
                metadata,
            )
        })
    }

    /// Refresh runtime projections after a session rebuild.
    pub(crate) fn sync_after_rebuild(&self) {
        let permission_mode = self.live_permission_mode();
        self.live_state.update(
            &self.config,
            &self.catalog,
            &self.resolved,
            &permission_mode,
            &self.hooks,
        );
        self.sync_extension_runtime_context();
    }

    #[cfg(all(feature = "extensions", feature = "tasks"))]
    pub(crate) fn install_task_lifecycle_bridge(&mut self) {
        let (Some(registry), Some(host)) = (&self.task_registry, &self.composite_host) else {
            return;
        };
        let scope_provider = self.live_scope_provider("task");
        let guard = registry.register_observer(Arc::new(
            crate::extensions::abi_services::tasks::TaskLifecycleBridgeHook::new(
                Arc::downgrade(host),
                Arc::clone(&self.session_id_shared),
                scope_provider,
            ),
        ));
        self.task_observer_guard = Some(guard);
    }

    #[cfg(feature = "extensions")]
    pub(crate) fn shutdown_extensions(&self) {
        if self.composite_host.is_none() && self.extension_controller.is_none() {
            return;
        }
        let scope = self.main_scope();
        let host = self
            .owns_extension_host
            .then(|| self.composite_host.clone())
            .flatten();
        let controller = self.extension_controller.clone();
        let session_id = self.session_id.clone();
        crate::extensions::spec::block_on_runtime(async move {
            if let Some(host) = host {
                let _ = host.shutdown(scope).await;
            }
            if let Some(controller) = controller {
                controller.clear_session(&session_id).await;
            }
        });
    }
}
