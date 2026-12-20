//! CodingSession integration with the shared extension runtime: execution
//! scope, admission, state updates, settled dispatch, and background summary.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use loom_app_server::WakeInput;
use loom_core::{AgentEndReason, LoomError, NestedToolCallRecord};
use loom_ext::extension_session::{ExtensionRuntime, ExtensionWakeInput, ModelRuntimeContext};
use loom_ext::{AgentKind, BackgroundWorkSummary, ExecutionScope, ExtensionEvent, TURN_REQUEST};

use super::CodingSession;

fn protocol_state_snapshot(
    snapshot: loom_session::ExtensionStateSnapshot,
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

impl CodingSession {
    pub(crate) fn extension_runtime(&self) -> ExtensionRuntime {
        self.extension_runtime.clone()
    }

    /// Build the root execution scope for main-agent extension callbacks.
    pub fn main_scope(&self) -> ExecutionScope {
        ExecutionScope {
            session_id: self.session_id.clone(),
            agent_id: self.session_id.clone(),
            parent_session_id: None,
            agent_kind: AgentKind::Main,
            model: Some(self.resolved.model.clone()),
            trigger: Some(self.extension_runtime.last_trigger()),
            background_work: self.background_work_summary(),
            host: BTreeMap::from([
                (
                    "permission_mode".to_string(),
                    serde_json::Value::String(self.permission_mode.as_str().to_string()),
                ),
                (
                    "plan_mode".to_string(),
                    serde_json::Value::Bool(self.plan.is_active()),
                ),
            ]),
        }
    }

    /// In-flight background subagent/model-job work and queued wake counts.
    pub fn background_work_summary(&self) -> BackgroundWorkSummary {
        BackgroundWorkSummary {
            active: self
                .subagent
                .background_active_count()
                .saturating_add(self.extension_runtime.active_job_count()),
            queued: self
                .notifications
                .pending_wake_count()
                .saturating_add(self.extension_runtime.queued_wake_count()),
        }
    }

    /// Install the shared user-input pending flag owned by the app-server.
    pub fn set_extension_user_input_pending_flag(&self, flag: Arc<AtomicBool>) {
        self.extension_runtime
            .set_shared_user_input_pending_flag(flag);
    }

    /// Drain extension state updates appended since the last call.
    pub fn take_extension_state_updates(&self) -> Vec<loom_protocol::ExtensionStateSnapshot> {
        self.extension_runtime
            .take_state_updates()
            .into_iter()
            .map(protocol_state_snapshot)
            .collect()
    }

    /// Current declarative UI descriptors and render descriptors for this
    /// session, sorted deterministically by their state keys.
    pub fn ui_descriptor_state(
        &self,
    ) -> (
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    ) {
        self.extension_runtime.ui_descriptor_state()
    }

    /// Alias returning the same descriptor state pair as
    /// [`CodingSession::ui_descriptor_state`].
    pub fn ui_descriptors(
        &self,
    ) -> (
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    ) {
        self.ui_descriptor_state()
    }

    /// Drains a full descriptor replacement when state changed since the last
    /// call.
    pub fn take_ui_descriptor_updates(
        &self,
    ) -> Option<(
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    )> {
        self.extension_runtime.take_ui_descriptor_updates()
    }

    /// Clears every descriptor and render descriptor owned by extensions.
    pub fn clear_ui_descriptors(&self) {
        self.extension_runtime.clear_ui_descriptors();
    }

    /// Drain extension wake inputs in delivery order.
    pub fn take_extension_wake_inputs(&self) -> Vec<WakeInput> {
        self.extension_runtime
            .take_wake_inputs()
            .into_iter()
            .map(protocol_wake_input)
            .collect()
    }

    /// Drain queued wake inputs: admitted extension inputs first, then
    /// background child notifications.
    pub fn take_all_wake_inputs(&self) -> Vec<WakeInput> {
        let mut inputs = self.take_extension_wake_inputs();
        inputs.extend(self.notifications.take_wake_inputs());
        inputs
    }

    /// Refresh runtime projections of the session's current scope, model, plan
    /// mode, extension snapshot, and background source.
    pub(crate) fn sync_extension_runtime_context(&self) {
        let runtime = &self.extension_runtime;
        runtime.set_plan_mode(self.plan.is_active());
        runtime.set_usage_observer(self.budget.clone().map(|budget| {
            Arc::new(move |usage: &loom_core::Usage| {
                budget.record_usage(usage);
            }) as Arc<dyn Fn(&loom_core::Usage) + Send + Sync>
        }));
        runtime.set_model_context(Some(ModelRuntimeContext {
            provider: self.provider.clone(),
            model: self.resolved.model.clone(),
            params: self.resolved.params.clone(),
            max_output_tokens: u32::try_from(self.resolved.info.effective.max_output_tokens)
                .ok()
                .filter(|limit| *limit > 0),
        }));
        let subagent = self.subagent.clone();
        let notifications = self.notifications.clone();
        runtime.set_background_source(Some(Arc::new(move || BackgroundWorkSummary {
            active: subagent.background_active_count(),
            queued: notifications.pending_wake_count(),
        })));
        runtime.set_snapshot(self.extensions.as_ref().map(|host| host.snapshot()));
        let scope = self.main_scope();
        if let Some(host) = self.extensions.as_ref() {
            host.set_session_scope(self.session_id.clone(), scope);
        }
        runtime.set_steer_target(self.agent.clone());
        runtime.set_nested_agent(self.agent.clone());
        runtime.set_root_scope(Some(self.main_scope()));
    }

    /// Bounded history of nested extension tool calls executed by this session.
    pub fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        self.extension_runtime.nested_tool_records()
    }

    /// Install the host event emitter used by host-originated extension events
    /// (`extension_input_result`, `model_complete`).
    pub(crate) fn install_extension_event_emitter(&self) {
        if let Some(host) = self.extensions.clone() {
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
            runtime.set_event_emitter(Some(emitter));
        }
    }

    /// Dispatch `agent_settled` handlers for the current snapshot and admit
    /// continuation requests through the normal admission gate. Returns how
    /// many requests were admitted (`Started` or `Queued`).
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
}
