//! Runtime rebuild hook keeping the coding subagent host synchronized with
//! candidate and committed runtime agent state.

use loom_core::LoomError;
use loom_runtime::session::{RebuildHook, RebuildView};

use super::state::CodingHostState;

/// Validates the candidate subagent context before a runtime rebuild commits
/// and refreshes the host context after commit.
pub struct CodingRebuildHook {
    state: CodingHostState,
}

impl CodingRebuildHook {
    pub fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

impl RebuildHook for CodingRebuildHook {
    fn before_commit(&self, view: &RebuildView<'_>) -> Result<(), LoomError> {
        let candidate = self.state.subagent_context_from_view(view);
        self.state.subagent().validate_context(&candidate)
    }

    fn after_commit(&self, view: &RebuildView<'_>) {
        self.state.update_from_view(view);
        let context = self.state.subagent_context_from_view(view);
        if let Err(error) = self.state.subagent().update_context(context) {
            tracing::warn!(
                error = %error,
                "failed to refresh subagent context after runtime rebuild"
            );
        }
    }
}
