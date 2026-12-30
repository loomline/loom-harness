//! Thin wrapper around a runtime session with embedded-host ergonomics.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use loom_artifacts::BlobStore;
use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError};
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::{
    ResourceSet, ResourceSnapshot, ResourceSnapshotHandle, SkillLoadCache, SkillsMetadataRender,
};
use loom_runtime::{Clock, ResourceReloadReport, RuntimeConfig, RuntimeSession, SessionServices};
use loom_session::SessionStore;

/// Upper bound on wake continuation turns driven from one `run_turn` call so
/// misbehaving extensions cannot spin indefinitely inside a single host turn.
const MAX_SETTLED_WAKE_TURNS: usize = 16;

/// A live session built by an [`crate::EmbeddingBuilder`].
pub struct EmbeddedSession {
    session: RuntimeSession,
}

impl EmbeddedSession {
    pub fn new(session: RuntimeSession) -> Self {
        Self { session }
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

    pub fn session_id(&self) -> &str {
        self.session.session_id()
    }

    pub fn workspace(&self) -> &Path {
        self.session.workspace()
    }

    pub fn config(&self) -> &RuntimeConfig {
        self.session.config()
    }

    pub fn resources(&self) -> &ResourceSet {
        self.session.resources()
    }

    pub fn resource_snapshot(&self) -> Arc<ResourceSnapshot> {
        self.session.resource_snapshot()
    }

    pub fn resource_snapshot_handle(&self) -> ResourceSnapshotHandle {
        self.session.resource_snapshot_handle()
    }

    pub fn swap_resource_snapshot(&mut self, next: Arc<ResourceSnapshot>) -> Arc<ResourceSnapshot> {
        self.session.swap_resource_snapshot(next)
    }

    pub fn reload_resources(&mut self) -> Result<ResourceReloadReport, LoomError> {
        self.session.reload_resources()
    }

    pub fn mark_resources_dirty(&self) {
        self.session.mark_resources_dirty();
    }

    pub fn resources_dirty_handle(&self) -> Arc<AtomicBool> {
        self.session.resources_dirty_handle()
    }

    pub fn skill_load_cache(&self) -> &Arc<dyn SkillLoadCache> {
        self.session.skill_load_cache()
    }

    pub fn render_skills_metadata(&self) -> SkillsMetadataRender {
        self.session.render_skills_metadata()
    }

    pub fn model_catalog(&self) -> &ModelCatalog {
        self.session.model_catalog()
    }

    pub fn model_infos(&self) -> Vec<ModelInfo> {
        self.session.model_infos()
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.session.switch_model(model)
    }

    pub async fn count_tokens(
        &self,
        request: &loom_core::ModelRequest,
    ) -> Result<loom_providers::TokenEstimate, LoomError> {
        self.session.count_tokens(request).await
    }

    pub async fn refresh_model_catalog(
        &mut self,
        url: &str,
    ) -> Result<loom_providers::CatalogRefreshOutcome, LoomError> {
        self.session.refresh_model_catalog(url).await
    }

    pub fn catalog_cache_state(&self) -> &loom_providers::CatalogCacheState {
        self.session.catalog_cache_state()
    }

    pub fn services(&self) -> &SessionServices {
        self.session.services()
    }

    pub fn session_store(&self) -> Arc<dyn SessionStore> {
        self.session.services().session_store()
    }

    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        self.session.blob_store()
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        self.session.services().clock()
    }

    #[cfg(feature = "tasks")]
    pub fn task_registry(&self) -> Option<&Arc<loom_tasks::TaskRegistry>> {
        self.session.task_registry()
    }

    /// Runs async and sync shutdown hooks in reverse registration order under
    /// the configured per-hook timeout. Idempotent and safe to combine with
    /// `Drop`.
    pub async fn shutdown_async(&self) {
        self.session.shutdown_async().await;
    }

    /// Gracefully shuts down this session: awaits async and sync shutdown
    /// hooks once, then shuts down core runtime resources without double-firing
    /// hooks on `Drop`.
    pub async fn close(mut self) {
        self.session.shutdown_async().await;
        self.session.shutdown();
    }

    pub fn model(&self) -> &str {
        self.session.model()
    }

    pub fn provider_name(&self) -> &str {
        self.session.provider_name()
    }

    pub fn model_info(&self) -> &ModelInfo {
        self.session.model_info()
    }

    /// Runs one prompt turn and returns its end reason. Events are delivered to
    /// the caller callback and to any configured session event sink. After the
    /// turn returns, extension session controls are drained and `agent_settled`
    /// handlers run, followed by another control drain.
    pub async fn run_prompt(
        &mut self,
        text: impl Into<String>,
    ) -> Result<AgentEndReason, LoomError> {
        self.run_prompt_with_cancel(text, CancellationToken::new())
            .await
    }

    /// Runs one prompt turn with an explicit cancellation token.
    pub async fn run_prompt_with_cancel(
        &mut self,
        text: impl Into<String>,
        cancel: CancellationToken,
    ) -> Result<AgentEndReason, LoomError> {
        let mut ignore = |_: &AgentEvent| {};
        self.run_turn_with_settled(AgentInput::text(text), cancel, &mut ignore)
            .await
    }

    /// Runs one prompt turn forwarding every event to `on_event` in addition to
    /// the configured session event sink.
    pub async fn run_prompt_with_events<F>(
        &mut self,
        text: impl Into<String>,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        self.run_prompt_with_events_and_cancel(text, CancellationToken::new(), on_event)
            .await
    }

    /// Runs one prompt turn with cancellation and a caller event callback.
    pub async fn run_prompt_with_events_and_cancel<F>(
        &mut self,
        text: impl Into<String>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        self.run_turn_with_settled(AgentInput::text(text), cancel, on_event)
            .await
    }

    /// Runs a turn with an explicit input and cancellation token. After the
    /// turn returns, extension session controls are drained and `agent_settled`
    /// handlers run, followed by another control drain.
    pub async fn run_turn<F>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        self.run_turn_with_settled(input, cancel, on_event).await
    }

    /// Alias for [`Self::run_turn`] naming the cancellation variant explicitly.
    pub async fn run_turn_with_cancel<F>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        self.run_turn_with_settled(input, cancel, on_event).await
    }

    /// Drains pending wake inputs queued by extensions or host background hooks.
    #[cfg(feature = "app-server")]
    pub fn take_wake_inputs(&mut self) -> Vec<loom_app_server::WakeInput> {
        self.session.take_wake_inputs()
    }

    /// Drains pending extension wake inputs when `app-server` is disabled.
    #[cfg(not(feature = "app-server"))]
    pub fn take_wake_inputs(&mut self) -> Vec<loom_ext::abi::ExtensionWakeInput> {
        #[cfg(feature = "extensions")]
        if let Some(controller) = self.session.extension_controller() {
            return controller
                .admitter
                .take_wake_inputs(self.session.session_id());
        }
        Vec::new()
    }

    /// Runs one wake continuation turn for an already-persisted wake input.
    pub async fn run_wake_turn<F>(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        self.session.run_wake_turn(input, cancel, on_event).await
    }

    fn drain_wake_agent_inputs(&mut self) -> Vec<AgentInput> {
        #[cfg(feature = "app-server")]
        {
            self.session
                .take_wake_inputs()
                .into_iter()
                .map(|wake| wake.input)
                .collect()
        }
        #[cfg(not(feature = "app-server"))]
        {
            #[cfg(feature = "extensions")]
            if let Some(controller) = self.session.extension_controller() {
                return controller
                    .admitter
                    .take_wake_inputs(self.session.session_id())
                    .into_iter()
                    .map(|wake| wake.input)
                    .collect();
            }
            Vec::new()
        }
    }

    async fn run_turn_with_settled<F>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        let result = self.session.run_turn(input, cancel.clone(), on_event).await;
        let (reason, error) = match &result {
            Ok(reason) => (Some(reason.clone()), None),
            Err(error) => (Some(AgentEndReason::Error), Some(error.clone())),
        };
        self.drive_settled(reason, error).await;
        let mut wake_queue = VecDeque::from(self.drain_wake_agent_inputs());
        let mut remaining = MAX_SETTLED_WAKE_TURNS;
        let mut wake_failure: Option<LoomError> = None;
        while remaining > 0 && !cancel.is_cancelled() {
            let Some(wake_input) = wake_queue.pop_front() else {
                break;
            };
            remaining -= 1;
            let mut wake_event_error: Option<LoomError> = None;
            let mut forward_wake = |event: &AgentEvent| {
                if let AgentEvent::Error { error, .. } = event {
                    wake_event_error.get_or_insert_with(|| error.clone());
                }
                on_event(event);
            };
            let wake_result = self
                .session
                .run_wake_turn(wake_input, cancel.clone(), &mut forward_wake)
                .await;
            let (wake_reason, wake_error) = match &wake_result {
                Ok(AgentEndReason::Error) => {
                    let error = wake_event_error.unwrap_or_else(|| {
                        LoomError::new(
                            loom_core::ErrorKind::Internal,
                            "embedded wake continuation turn ended with error",
                        )
                    });
                    tracing::warn!(error = %error, "embedded wake continuation turn ended with error");
                    wake_failure.get_or_insert_with(|| error.clone());
                    (Some(AgentEndReason::Error), Some(error))
                }
                Ok(reason) => (Some(reason.clone()), None),
                Err(error) => {
                    tracing::warn!(error = %error, "embedded wake continuation turn failed");
                    wake_failure.get_or_insert_with(|| error.clone());
                    (Some(AgentEndReason::Error), Some(error.clone()))
                }
            };
            self.drive_settled(wake_reason, wake_error).await;
            if wake_failure.is_some() {
                break;
            }
            wake_queue.extend(self.drain_wake_agent_inputs());
        }
        if wake_failure.is_none() && !cancel.is_cancelled() && !wake_queue.is_empty() {
            let error = LoomError::new(
                loom_core::ErrorKind::BudgetExhausted,
                format!(
                    "settled wake continuation limit ({MAX_SETTLED_WAKE_TURNS}) exceeded with {} pending wake input(s)",
                    wake_queue.len()
                ),
            )
            .with_retryable(false);
            tracing::warn!(error = %error, "embedded wake continuation limit exhausted");
            wake_failure = Some(error);
        }
        match (result, wake_failure) {
            (Ok(_), Some(error)) => Err(error),
            (primary, _) => primary,
        }
    }

    async fn drive_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        // Delegate to RuntimeSession::notify_settled so zero-extension sessions
        // avoid allocating a lazy ExtensionRuntime and the central is_session_idle()
        // gate governs dispatch.
        self.session.notify_settled(reason, error).await;
    }
}
