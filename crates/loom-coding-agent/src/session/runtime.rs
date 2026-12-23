//! CodingSession integration with the shared extension runtime: execution
//! scope, admission, state updates, settled dispatch, and background summary.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use loom_app_server::WakeInput;
use loom_core::{AgentEndReason, LoomError, NestedToolCallRecord};
use loom_ext::abi::{AbiExecutionScope, BackgroundWorkSummary};
use loom_ui_contract::{UiDescriptor, UiRenderDescriptor};

use super::CodingSession;

impl CodingSession {
    /// Build the root execution scope for main-agent extension callbacks.
    pub fn main_scope(&self) -> AbiExecutionScope {
        self.host.session().main_scope()
    }

    /// In-flight background subagent/model-job work and queued wake counts.
    pub fn background_work_summary(&self) -> BackgroundWorkSummary {
        self.host.session().background_work_summary()
    }

    /// Install the shared user-input pending flag owned by the app-server.
    pub fn set_extension_user_input_pending_flag(&self, flag: Arc<AtomicBool>) {
        self.host
            .session()
            .set_extension_user_input_pending_flag(flag);
    }

    /// Drain extension state updates appended since the last call.
    pub fn take_extension_state_updates(&self) -> Vec<loom_protocol::ExtensionStateSnapshot> {
        self.host.session().take_extension_state_updates()
    }

    /// Current declarative UI descriptors and render descriptors for this
    /// session, sorted deterministically by their state keys.
    pub fn ui_descriptor_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        self.host.session().ui_descriptor_state()
    }

    /// Alias returning the same descriptor state pair as
    /// [`CodingSession::ui_descriptor_state`].
    pub fn ui_descriptors(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        self.host.session().ui_descriptor_state()
    }

    /// Drains a full descriptor replacement when state changed since the last
    /// call.
    pub fn take_ui_descriptor_updates(
        &self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        self.host.session().take_ui_descriptor_updates()
    }

    /// Clears every descriptor and render descriptor owned by extensions.
    pub fn clear_ui_descriptors(&self) {
        self.host.session().clear_ui_descriptors();
    }

    /// Drain extension wake inputs in delivery order.
    pub fn take_extension_wake_inputs(&self) -> Vec<WakeInput> {
        self.host.session().take_extension_wake_inputs()
    }

    /// Drain queued wake inputs: admitted extension inputs first, then
    /// background child notifications.
    pub fn take_all_wake_inputs(&self) -> Vec<WakeInput> {
        self.host.session().take_wake_inputs()
    }

    /// Bounded history of nested extension tool calls executed by this session.
    pub fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        self.host.session().nested_tool_records()
    }

    /// Most recent per-request context projection report, if any model request
    /// has been projected in this session.
    pub fn last_context_report(&self) -> Option<loom_runtime::ContextReport> {
        self.host.session().last_context_report()
    }

    /// Current context projection epoch id (`0` before the first request).
    pub fn context_epoch(&self) -> u64 {
        self.host.session().context_epoch()
    }

    /// Install or clear an observer notified after every request projection.
    pub fn set_context_report_observer(
        &self,
        observer: Option<Arc<dyn loom_runtime::ContextReportObserver>>,
    ) {
        self.host.session().set_context_report_observer(observer);
    }

    /// Dispatch `agent_settled` handlers for the current generation and admit
    /// continuation requests through the normal admission gate. Returns how
    /// many wake inputs were queued.
    pub async fn dispatch_settled(
        &mut self,
        trigger: &str,
        reason: Option<AgentEndReason>,
        error: Option<LoomError>,
    ) -> Result<usize, LoomError> {
        let result = self
            .host
            .session_mut()
            .dispatch_settled(trigger, reason, error)
            .await;
        self.sync_config();
        result
    }
}
