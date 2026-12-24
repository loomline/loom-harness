use std::sync::{Arc, Mutex};

use crate::provider::{ModelParams, ModelProvider};

/// Host callback invoked after a [`PendingModelSwitch`] is adopted.
pub type ModelSwitchCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Pending provider/model swap applied cleanly at the next turn boundary
/// without aborting in-flight tool executions.
pub struct PendingModelSwitch {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub params: ModelParams,
    /// Optional host callback invoked after the loop adopts the new model
    /// (for example to refresh compaction/media middleware or record a model
    /// change entry in the session log).
    pub on_applied: Option<ModelSwitchCallback>,
}

impl PendingModelSwitch {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        model: impl Into<String>,
        params: ModelParams,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            params,
            on_applied: None,
        }
    }

    pub fn with_on_applied(mut self, callback: ModelSwitchCallback) -> Self {
        self.on_applied = Some(callback);
        self
    }
}

/// Thread-safe slot holding at most one queued [`PendingModelSwitch`] for an
/// active or idle agent run. Latest write wins so repeated switches before a
/// turn boundary collapse into the newest target model.
#[derive(Clone, Default)]
pub struct ModelSwitchSlot {
    pending: Arc<Mutex<Option<PendingModelSwitch>>>,
}

impl ModelSwitchSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a model switch to be applied at the next turn/model-call boundary.
    pub fn request_switch(&self, switch: PendingModelSwitch) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(switch);
    }

    /// Atomically remove and return the pending model switch, if any.
    pub fn take(&self) -> Option<PendingModelSwitch> {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    }

    /// Returns `true` when a model switch is waiting to be applied.
    pub fn is_pending(&self) -> bool {
        let guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.is_some()
    }
}
