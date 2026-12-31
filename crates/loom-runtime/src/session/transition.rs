//! Unified state-reset coordinator for [`RuntimeSession`] lifecycle transitions.
//!
//! Centralizes every transient subsystem reset across session switches, branch
//! navigation, model changes, extension reloads, agent rebuilds, Tier 4
//! security erasure, and shutdown so individual call sites cannot drift or
//! miss a required invalidation.

use crate::context::EpochSwitchReason;

use super::RuntimeSession;
use super::context_controls::seed_projector_cache_from_session;

/// Authoritative lifecycle transition categories governing transient state
/// resets on [`RuntimeSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionTransition {
    /// Reset runtime to a freshly created persisted session.
    NewSession,
    /// Switch runtime to a different existing persisted session.
    SwitchSession,
    /// Navigate to a different leaf or fork branch within the current session.
    SwitchLeaf,
    /// Active model or provider changed.
    ModelChanged,
    /// Extension generation reloaded; clears skill cache only when resources
    /// changed.
    #[cfg_attr(not(feature = "extensions"), allow(dead_code))]
    ExtensionsReloaded { resources_changed: bool },
    /// Agent graph rebuilt cleanly.
    AgentRebuilt,
    /// Tier 4 security erasure purged blobs and/or canonical session entries.
    SecurityErasure,
    /// Session is shutting down.
    Shutdown,
}

impl RuntimeSession {
    /// Apply every subsystem reset required for `transition`.
    ///
    /// Preserves state that must remain continuous across the transition (for
    /// example `CacheMissTracker` across `AgentRebuilt`, `ModelChanged`, and
    /// `ExtensionsReloaded`, and process-level `CapabilityHealthSnapshot`
    /// entries across session switches and security erasure).
    pub(crate) fn apply_transition(&mut self, transition: SessionTransition) {
        match transition {
            SessionTransition::NewSession => {
                self.permission_mode = self.live_permission_mode();
                self.skill_load_cache.clear();
                self.error_evidence.clear();
                self.clear_loop_guard();
                self.compaction_thrash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_all();
                self.capability_health
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .purge_session_bound();
                self.steer_router.reset();
                let _ = self.model_switch_slot.take();
                self.settled_wake_continuations = 0;
                self.prompt_capture.reset();
                self.request_projector.reset_for_session_switch();
                self.set_last_trigger("user");
            }
            SessionTransition::SwitchSession => {
                self.permission_mode = self.live_permission_mode();
                self.prompt_capture.reset();
                self.request_projector.reset_for_session_switch();
                match self.load_session() {
                    Ok(session) => {
                        seed_projector_cache_from_session(&self.request_projector, &session);
                        self.error_evidence.reload_from_session(&session);
                    }
                    Err(_) => {
                        self.error_evidence.clear();
                    }
                }
                self.clear_loop_guard();
                self.compaction_thrash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_all();
                self.capability_health
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .purge_session_bound();
                self.skill_load_cache.clear();
                self.steer_router.reset();
                let _ = self.model_switch_slot.take();
                self.settled_wake_continuations = 0;
            }
            SessionTransition::SwitchLeaf => {
                self.skill_load_cache.clear();
                self.loop_guard_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_with_baseline();
                self.compaction_thrash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_streaks();
                self.prompt_capture.reset();
                self.reset_context_epoch(EpochSwitchReason::BranchSwitch);
                // Clear stale branch telemetry before reloading so a store
                // load failure cannot retain the previous branch's state.
                self.error_evidence.clear();
                self.request_projector
                    .seed_cache_tracker(loom_session::CacheMissTracker::new());
                // Replay the full cache-miss tracker from the target branch
                // rather than snapshotting penultimate `prev_prompt_tokens`.
                if let Ok(session) = self.load_session() {
                    self.error_evidence.reload_from_session(&session);
                    seed_projector_cache_from_session(&self.request_projector, &session);
                }
            }
            SessionTransition::ModelChanged => {
                self.request_projector.clear_epoch_anchor();
                self.request_projector.discard_staged();
                self.request_projector.clear_stale_s3_estimate();
                self.prompt_capture.reset();
                let _ = self.model_switch_slot.take();
            }
            SessionTransition::ExtensionsReloaded { resources_changed } => {
                self.permission_mode = self.live_permission_mode();
                if resources_changed {
                    self.skill_load_cache.clear();
                }
            }
            SessionTransition::AgentRebuilt => {
                self.permission_mode = self.live_permission_mode();
                self.prompt_capture.reset();
            }
            SessionTransition::SecurityErasure => {
                self.skill_load_cache.clear();
                self.error_evidence.clear();
                self.clear_loop_guard();
                self.compaction_thrash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_all();
                self.request_projector.reset_all_error_telemetry();
                self.capability_health
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .purge_session_bound();
                self.prompt_capture.reset();
                self.reset_context_epoch(EpochSwitchReason::SecurityErasure);
                // Re-seed cache tracker from the redacted session log so
                // pre-erasure token counters do not linger; fall back to an
                // empty tracker if the store cannot be loaded.
                self.request_projector
                    .seed_cache_tracker(loom_session::CacheMissTracker::new());
                if let Ok(session) = self.load_session() {
                    seed_projector_cache_from_session(&self.request_projector, &session);
                }
            }
            SessionTransition::Shutdown => {
                // Always clear skill cache on shutdown even when shared across
                // handles so stale skill reads never leak past session end.
                self.skill_load_cache.clear();
                self.prompt_capture.reset();
                self.request_projector.discard_staged();
                self.steer_router.reset();
                let _ = self.model_switch_slot.take();
            }
        }
    }
}

#[cfg(test)]
#[path = "transition_tests.rs"]
mod tests;
