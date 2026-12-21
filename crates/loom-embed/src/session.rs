//! Thin wrapper around a runtime session with embedded-host ergonomics.

use std::path::Path;
use std::sync::Arc;

use loom_artifacts::BlobStore;
use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError};
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::ResourceSet;
use loom_runtime::{Clock, RuntimeConfig, RuntimeSession, SessionServices};
use loom_session::SessionStore;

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

    pub fn model_catalog(&self) -> &ModelCatalog {
        self.session.model_catalog()
    }

    pub fn model_infos(&self) -> Vec<ModelInfo> {
        self.session.model_infos()
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.session.switch_model(model)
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

    async fn run_turn_with_settled<F>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        let result = self.session.run_turn(input, cancel, on_event).await;
        let (reason, error) = match &result {
            Ok(reason) => (Some(reason.clone()), None),
            Err(error) => (Some(AgentEndReason::Error), Some(error.clone())),
        };
        self.drive_settled(reason, error).await;
        result
    }

    async fn drive_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        if let Err(control) = self.session.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed before settled dispatch"
            );
        }
        let trigger = self.session.extension_runtime().last_trigger();
        if let Err(error) = self.session.dispatch_settled(&trigger, reason, error).await {
            tracing::warn!(error = %error, "extension settled dispatch failed");
        }
        if let Err(control) = self.session.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed after settled dispatch"
            );
        }
    }
}
