use std::sync::{Arc, Mutex};

use super::RuntimeSession;
use crate::context::{
    CapabilityHealthSnapshot, ErrorEvidenceConfig, ErrorEvidenceStore, FailureLoopConfig,
    FailureLoopState, FailureLoopStats, RuntimeRequestProjector,
};

pub(super) fn wire_loop_guard_callbacks(
    projector: &RuntimeRequestProjector,
    state: &Arc<Mutex<FailureLoopState>>,
) {
    let accept_state = Arc::clone(state);
    projector.set_loop_nudge_accepted_hook(Some(Arc::new(move |tail, meta| {
        accept_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_nudge_sent(tail, meta);
    })));
    let reader_state = Arc::clone(state);
    projector.set_loop_counters_reader(Some(Arc::new(move || {
        let stats = reader_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats();
        (
            stats.nudges_emitted as usize,
            stats.escalations_triggered as usize,
        )
    })));
}

impl RuntimeSession {
    /// Current [`FailureLoopConfig`] for the runtime failure-loop guard.
    pub fn loop_guard(&self) -> FailureLoopConfig {
        *self.loop_guard.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Update the [`FailureLoopConfig`] enforced on subsequent requests and
    /// tool calls (pass [`FailureLoopConfig::disabled`] to disable it).
    pub fn set_loop_guard(&self, config: FailureLoopConfig) {
        *self.loop_guard.lock().unwrap_or_else(|e| e.into_inner()) = config;
    }

    /// Snapshot of runtime loop-guard counters.
    pub fn loop_guard_stats(&self) -> FailureLoopStats {
        self.loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats()
    }

    /// Clear runtime loop-guard window and escalation counters.
    pub fn clear_loop_guard(&self) {
        self.loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn error_evidence(&self) -> ErrorEvidenceConfig {
        self.error_evidence.config()
    }

    pub fn set_error_evidence(&self, config: ErrorEvidenceConfig) {
        self.error_evidence.set_config(config);
    }

    pub fn error_evidence_store(&self) -> &ErrorEvidenceStore {
        &self.error_evidence
    }

    pub fn capability_health_snapshot(&self) -> CapabilityHealthSnapshot {
        self.capability_health
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}
