//! Session turns, compaction, and branching delegated to the runtime host.

use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError};
use loom_session::{SessionEntry, SessionTree};

use super::CodingSession;

impl CodingSession {
    /// Drive one user turn.
    pub async fn run_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let result = self.host.run_turn(input, cancel, on_event).await;
        self.sync_config();
        result
    }

    /// Drive a wake turn for a background-child notification. The notification
    /// entry is already persisted, so no user message is appended; the agent
    /// consumes the updated projection with an empty input.
    pub async fn run_wake_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let result = self.host.run_wake_turn(input, cancel, on_event).await;
        self.sync_config();
        result
    }

    pub async fn compact(&mut self, force: bool) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_cancel(force, CancellationToken::new())
            .await
    }

    pub async fn compact_with_cancel(
        &mut self,
        force: bool,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_options_and_cancel(force, None, cancel)
            .await
    }

    pub(crate) async fn compact_with_options_and_cancel(
        &mut self,
        force: bool,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.host
            .session_mut()
            .compact_with_options_and_cancel(force, instructions, cancel)
            .await
    }

    /// Read the session entry tree with the active path marked.
    pub fn tree(&self) -> Result<SessionTree, LoomError> {
        self.host.session().tree()
    }

    /// Switch the active leaf to `entry_id` without generating a branch summary.
    pub async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.switch_leaf_with_cancel(entry_id, summarize, CancellationToken::new())
            .await
    }

    /// Switch the active leaf append-only. When `summarize` is true the
    /// abandoned branch is summarized; when false no provider request is made.
    pub async fn switch_leaf_with_cancel(
        &mut self,
        entry_id: &str,
        summarize: bool,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        let result = self
            .host
            .session_mut()
            .switch_leaf_with_cancel(entry_id, summarize, cancel)
            .await;
        self.sync_config();
        result
    }

    pub async fn fork(&mut self, entry_id: &str) -> Result<Option<String>, LoomError> {
        self.fork_with_cancel(entry_id, CancellationToken::new())
            .await
    }

    pub async fn fork_with_cancel(
        &mut self,
        entry_id: &str,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        let result = self
            .host
            .session_mut()
            .fork_with_cancel(entry_id, cancel)
            .await;
        self.sync_config();
        result
    }
}
