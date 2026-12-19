//! Thin wrapper around a coding-agent session with embedded-host ergonomics.

use std::path::Path;
use std::sync::Arc;

use loom_artifacts::BlobStore;
use loom_coding_agent::session::Clock;
use loom_coding_agent::{CodingSession, Config, SessionServices};
use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError};
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::ResourceSet;
use loom_session::SessionStore;

/// A live session built by an [`crate::EmbeddingBuilder`].
pub struct EmbeddedSession {
    session: CodingSession,
}

impl EmbeddedSession {
    pub fn new(session: CodingSession) -> Self {
        Self { session }
    }

    pub fn session(&self) -> &CodingSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut CodingSession {
        &mut self.session
    }

    pub fn into_session(self) -> CodingSession {
        self.session
    }

    pub fn session_id(&self) -> &str {
        self.session.session_id()
    }

    pub fn workspace(&self) -> &Path {
        self.session.workspace()
    }

    pub fn config(&self) -> &Config {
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
        self.session.store()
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
    /// the caller callback and to any configured session event sink.
    pub async fn run_prompt(
        &mut self,
        text: impl Into<String>,
    ) -> Result<AgentEndReason, LoomError> {
        let mut ignore = |_: &AgentEvent| {};
        self.session
            .run_turn(
                AgentInput::text(text),
                CancellationToken::new(),
                &mut ignore,
            )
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
        self.session
            .run_turn(AgentInput::text(text), CancellationToken::new(), on_event)
            .await
    }

    /// Runs a turn with an explicit input and cancellation token.
    pub async fn run_turn<F>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError>
    where
        F: FnMut(&AgentEvent) + ?Sized,
    {
        self.session.run_turn(input, cancel, on_event).await
    }
}
