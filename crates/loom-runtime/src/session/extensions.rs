//! Session-scoped extension runtime accessors, settled dispatch, control
//! processing, and session switching for [`RuntimeSession`].

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[cfg(feature = "app-server")]
use loom_app_server::WakeInput;
use loom_core::{AgentEndReason, ErrorKind, LoomError, NestedToolCallRecord};
use loom_ext::extension_session::{ExtensionRuntime, SessionControlRequest};
use loom_ext::{
    BackgroundWorkSummary, ExecutionScope, ExtensionEvent, ExtensionRuntimeHost, TURN_REQUEST,
};
use loom_protocol::results::{
    CommandInfo as ProtocolCommandInfo, CommandKind, CommandOutputAction, ExtensionInfo,
};
use loom_session::ExtensionStateSnapshot as SessionExtensionStateSnapshot;

#[cfg(feature = "app-server")]
use crate::extension_ui::ExtensionUiSlot;

use super::RuntimeSession;
use super::build::session_scope;
pub(crate) use super::extensions_load::{
    ExtensionLoadInputs, append_policy_diagnostics, host_capabilities, load_session_extensions,
    merge_session_resources, model_catalog_json,
};
#[cfg(feature = "packages")]
pub(crate) use super::extensions_load::{discover_package_layer_for, extra_package_dirs};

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

#[cfg(feature = "app-server")]
fn protocol_wake_input(wake: loom_ext::extension_session::ExtensionWakeInput) -> WakeInput {
    let input = WakeInput::entry_backed(wake.input);
    if wake.queue_only {
        input.queue_only()
    } else {
        input
    }
}

#[cfg(feature = "extensions")]
fn protocol_command_output_action(mode: loom_ext::abi::CommandOutputMode) -> CommandOutputAction {
    match mode {
        loom_ext::abi::CommandOutputMode::SubmitToModel => CommandOutputAction::SubmitToModel,
        loom_ext::abi::CommandOutputMode::Display | loom_ext::abi::CommandOutputMode::Silent => {
            CommandOutputAction::Display
        }
    }
}

impl RuntimeSession {
    /// Returns the eagerly constructed extension runtime when an extension
    /// host is active, or `None` when extensions are disabled or no host was
    /// attached (zero abandoned-job scans and zero bus threads).
    pub fn extension_runtime_opt(&self) -> Option<&Arc<ExtensionRuntime>> {
        self.extension_runtime.as_ref()
    }

    pub(crate) fn active_extension_runtime(&self) -> Option<&Arc<ExtensionRuntime>> {
        self.extension_runtime
            .as_ref()
            .or_else(|| self.lazy_extension_runtime.get())
    }

    /// Returns the session's extension runtime, lazily initializing one if
    /// no extension host was attached during session assembly.
    pub fn extension_runtime(&self) -> ExtensionRuntime {
        if let Some(runtime) = &self.extension_runtime {
            return runtime.as_ref().clone();
        }
        self.lazy_extension_runtime
            .get_or_init(|| {
                let runtime = ExtensionRuntime::new(
                    self.store.clone(),
                    self.session_id_shared.clone(),
                    self.config.extension_runtime.clone(),
                );
                let trigger = self
                    .last_trigger
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                runtime.set_last_trigger(trigger);
                Arc::new(runtime)
            })
            .as_ref()
            .clone()
    }

    pub fn last_trigger(&self) -> String {
        if let Some(runtime) = self.active_extension_runtime() {
            return runtime.last_trigger();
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
        if let Some(runtime) = self.active_extension_runtime() {
            runtime.set_last_trigger(trigger);
        }
    }

    #[cfg(feature = "app-server")]
    pub fn extension_ui_slot(&self) -> ExtensionUiSlot {
        self.extension_ui_slot.clone()
    }

    /// Install or clear the app-server protocol UI broker read at call time by
    /// extension UI contexts.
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
        if let Some(provider) = &self.extension_provider {
            for command in provider.commands() {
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
        }
        #[cfg(feature = "extensions")]
        if let Some(composite) = &self.composite_host {
            for command in composite.contributions().commands() {
                let spec = command.spec();
                push(ProtocolCommandInfo {
                    name: spec.name,
                    description: spec.description.unwrap_or_default(),
                    kind: CommandKind::Extension,
                    source: None,
                    argument_hint: spec.argument_hint,
                    output_action: protocol_command_output_action(spec.output_mode),
                    action: None,
                    hidden: spec.hidden,
                    overrides_local: spec.overrides_local,
                });
            }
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
        #[cfg(feature = "mcp")]
        if self.mcp.is_some() {
            push(ProtocolCommandInfo {
                name: "mcp".to_string(),
                description: crate::mcp::MCP_COMMAND_DESCRIPTION.to_string(),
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
        let metadata = self
            .hook_config
            .scope_metadata_provider
            .as_ref()
            .map(|provider| provider())
            .unwrap_or_default();
        let mut scope = session_scope(
            &self.session_id,
            &self.resolved,
            &self.permission_mode,
            metadata,
        );
        scope.trigger = Some(self.last_trigger());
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
        let (ext_active, ext_queued) = self
            .active_extension_runtime()
            .map(|runtime| (runtime.active_job_count(), runtime.queued_wake_count()))
            .unwrap_or((0, 0));
        BackgroundWorkSummary {
            active: ext_active.saturating_add(host.active),
            queued: ext_queued.saturating_add(host.queued),
        }
    }

    pub fn set_wake_notifier(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        if let Some(runtime) = self.active_extension_runtime() {
            runtime.set_waker(Some(notifier));
        }
    }

    pub fn set_extension_user_input_pending_flag(&self, flag: Arc<AtomicBool>) {
        if let Some(runtime) = self.active_extension_runtime() {
            runtime.set_shared_user_input_pending_flag(flag);
        }
    }

    pub fn take_extension_state_updates(&self) -> Vec<loom_protocol::ExtensionStateSnapshot> {
        self.active_extension_runtime()
            .map(|runtime| {
                runtime
                    .take_state_updates()
                    .into_iter()
                    .map(protocol_state_snapshot)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn ui_descriptor_state(
        &self,
    ) -> (
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    ) {
        let (mut descriptors, mut renders) = self
            .hook_config
            .host_ui_descriptors
            .as_ref()
            .map(|provider| provider())
            .unwrap_or_default();
        if let Some(runtime) = self.active_extension_runtime() {
            let (ext_descriptors, ext_renders) = runtime.ui_descriptor_state();
            descriptors.extend(ext_descriptors);
            renders.extend(ext_renders);
        }
        (descriptors, renders)
    }

    pub fn take_ui_descriptor_updates(
        &self,
    ) -> Option<(
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    )> {
        self.active_extension_runtime()?
            .take_ui_descriptor_updates()
    }

    /// Clear every UI descriptor and render descriptor owned by extensions.
    pub fn clear_ui_descriptors(&self) {
        if let Some(runtime) = self.active_extension_runtime() {
            runtime.clear_ui_descriptors();
        }
    }

    #[cfg(feature = "app-server")]
    pub fn take_extension_wake_inputs(&self) -> Vec<WakeInput> {
        self.active_extension_runtime()
            .map(|runtime| {
                runtime
                    .take_wake_inputs()
                    .into_iter()
                    .map(protocol_wake_input)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(feature = "app-server")]
    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        let mut inputs = self.take_extension_wake_inputs();
        if let Some(hook) = &self.hook_config.background_input_hook {
            inputs.extend(hook.take_wake_inputs());
        }
        inputs
    }

    pub fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        self.active_extension_runtime()
            .map(|runtime| runtime.nested_tool_records())
            .unwrap_or_default()
    }

    pub(crate) fn sync_extension_runtime_context(&self) {
        let scope = self.main_scope();
        if let Some(host) = &self.extension_host {
            host.set_session_scope(self.session_id.clone(), scope.clone());
        }
        let Some(runtime) = self.active_extension_runtime() else {
            return;
        };
        runtime.set_configs(self.config.extension_configs());
        runtime.set_plan_mode(self.is_plan_mode());
        runtime.set_usage_observer(self.hook_config.summarizer_budget.clone().map(|budget| {
            Arc::new(move |usage: &loom_core::Usage| {
                budget.record_usage(usage);
            }) as loom_ext::extension_session::UsageObserver
        }));
        runtime.set_model_context(Some(loom_ext::extension_session::ModelRuntimeContext {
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
        runtime.set_steer_target(self.agent.clone());
        runtime.set_nested_agent(self.agent.clone());
        runtime.set_root_scope(Some(scope));
    }

    pub(crate) fn install_extension_event_emitter(&self) {
        let Some(host) = self.extension_host.clone() else {
            return;
        };
        let Some(runtime) = self.active_extension_runtime() else {
            return;
        };
        let emitter_runtime = runtime.as_ref().clone();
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
        runtime.set_event_emitter(Some(emitter));
    }

    /// Dispatch `agent_settled` handlers for the current snapshot and admit
    /// continuation requests through the normal admission gate when idle.
    pub async fn dispatch_settled(
        &mut self,
        trigger: &str,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) -> Result<usize, LoomError> {
        let Some(runtime) = self.active_extension_runtime().cloned() else {
            return Ok(0);
        };
        let Some(snapshot) = runtime.snapshot() else {
            return Ok(0);
        };
        let mut scope = self.main_scope();
        scope.trigger = Some(trigger.to_string());
        runtime.set_root_scope(Some(scope.clone()));
        let branch = self.load_session()?.leaf.clone();
        let event = ExtensionEvent::AgentSettled {
            scope,
            branch,
            reason,
            error,
        };
        runtime.emit(event.clone());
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
                let request_id = runtime.allocate_request_id();
                runtime.emit(ExtensionEvent::ExtensionInputResult {
                    request_id,
                    outcome: loom_ext::InputOutcome::Refused,
                    reason: Some(loom_ext::InputRefusal::CapabilityDenied),
                });
                continue;
            }
            let request_id = runtime.allocate_request_id();
            let mut request = settled.request;
            request.source = format!("extension:{extension_id}");
            let result = runtime.admit_request(&extension_id, generation, request);
            runtime.emit(ExtensionEvent::ExtensionInputResult {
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
                .active_extension_runtime()
                .and_then(|runtime| runtime.take_applyable_session_control_request())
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
                if let Some(runtime) = self.active_extension_runtime() {
                    runtime.set_shutdown();
                    runtime.cancel_all_jobs();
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
    /// emit `agent_settled` and admit continuation requests when idle, then
    /// apply any controls emitted during settlement.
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
        if let Some(snapshot) = self
            .active_extension_runtime()
            .and_then(|runtime| runtime.snapshot())
        {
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
    /// extension lifecycle callbacks are synchronous.
    pub fn switch_session_sync(&mut self, session_id: &str) -> Result<(), LoomError> {
        self.validate_switch_session(session_id)?;
        if let Some(snapshot) = self
            .active_extension_runtime()
            .and_then(|runtime| runtime.snapshot())
        {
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
        let old_trigger = self.last_trigger();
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
        if let Some(runtime) = self.active_extension_runtime() {
            runtime.reset_for_session();
            runtime.clear_ephemeral_ui_descriptors();
        }
        self.set_last_trigger("resume");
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
            if let Some(runtime) = self.active_extension_runtime() {
                runtime.reset_for_session();
            }
            self.set_last_trigger(old_trigger);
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
                if let Some(runtime) = self.active_extension_runtime() {
                    runtime.reset_for_session();
                }
                self.set_last_trigger(old_trigger);
                if let Some(hook) = &self.hook_config.session_switch_hook {
                    hook.on_rollback(&old_id);
                }
                let _ = self.rebuild_agent();
                self.refresh_extension_scope();
                return Err(error);
            }
        }
        self.pending_steering = Arc::new(std::sync::Mutex::new(Vec::new()));
        if let Some(runtime) = self.active_extension_runtime() {
            runtime.mark_local_user_pending(false);
        }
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
