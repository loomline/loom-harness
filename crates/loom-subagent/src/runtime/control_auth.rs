use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;

use loom_core::PendingModelSwitch;
use loom_core::error::{ErrorKind, LoomError};

use crate::contracts::{ChildState, PauseReason};

use super::{
    ModelSwitchOutcome, RuntimeInner, SubagentRuntime, TrackedChild, session_killed_error,
};

impl SubagentRuntime {
    /// Grant explicit peer/cross-layer messaging from `from_session_id` to
    /// `to_session_id` within the same session tree. `caller_session_id` must
    /// be an ancestor of both (or the shared root).
    pub fn grant_peer_messaging(
        &self,
        caller_session_id: &str,
        from_session_id: &str,
        to_session_id: &str,
    ) -> Result<(), LoomError> {
        let children = self.inner.lock_children();
        if !children.contains_key(from_session_id) || !children.contains_key(to_session_id) {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "peer messaging grant requires both sessions to be tracked in the runtime",
            ));
        }
        let from_root = RuntimeInner::root_of_locked(&children, from_session_id);
        let to_root = RuntimeInner::root_of_locked(&children, to_session_id);
        if from_root != to_root {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "peer messaging grant denied across different session trees",
            ));
        }
        let caller_authorized = caller_session_id == from_root
            || (is_descendant_locked(&children, caller_session_id, from_session_id)
                && is_descendant_locked(&children, caller_session_id, to_session_id));
        if !caller_authorized {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session `{caller_session_id}` is not authorized to grant peer messaging between `{from_session_id}` and `{to_session_id}`"
                ),
            ));
        }
        drop(children);
        self.inner
            .peer_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((from_session_id.to_string(), to_session_id.to_string()));
        Ok(())
    }

    /// Revoke a previously registered peer messaging grant.
    pub fn revoke_peer_messaging(&self, from_session_id: &str, to_session_id: &str) {
        self.inner
            .peer_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(from_session_id.to_string(), to_session_id.to_string()));
    }

    /// Verify that `caller_session_id` is authorized to send a message to
    /// `target_session_id` under parent<->child default rules, explicit peer
    /// grants, same-tree confinement, capability dominance, and direct-parent
    /// resume rules for error/interrupted states.
    pub fn authorize_message(
        &self,
        caller_session_id: &str,
        target_session_id: &str,
    ) -> Result<(), LoomError> {
        let peer_grants = self
            .inner
            .peer_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let children = self.inner.lock_children();
        if let Some(target) = children.get(target_session_id) {
            if target.state == ChildState::Killed {
                return Err(session_killed_error(target_session_id));
            }
            // Direct parent -> child is always allowed, including resuming from
            // error or interrupted states.
            if target.parent_session_id == caller_session_id {
                return Ok(());
            }
            // Direct child -> parent reply when the parent is itself a tracked
            // child (depth >= 2 delegation chains).
            if children
                .get(caller_session_id)
                .is_some_and(|sender| sender.parent_session_id == target_session_id)
            {
                return Ok(());
            }
            // Explicit peer grant within the same session tree with capability
            // dominance enforcement (prevents confused-deputy escalation).
            if peer_grants.contains(&(caller_session_id.to_string(), target_session_id.to_string()))
                && let Some(sender) = children.get(caller_session_id)
            {
                let sender_root = RuntimeInner::root_of_locked(&children, caller_session_id);
                let target_root = RuntimeInner::root_of_locked(&children, target_session_id);
                if sender_root != target_root {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        "cross-tree messaging is forbidden",
                    ));
                }
                if !sender.capability.can_dominate(&target.capability) {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "peer `{caller_session_id}` (read_only={}, mode={}) cannot message more-privileged peer `{target_session_id}` (read_only={}, mode={})",
                            sender.capability.read_only,
                            sender.capability.permission_mode,
                            target.capability.read_only,
                            target.capability.permission_mode,
                        ),
                    ));
                }
                // Only the direct parent/user may resume from error or
                // interrupted states; peers may message Running/Idle (and
                // non-error) peers only.
                if matches!(
                    target.state,
                    ChildState::Failed | ChildState::TimedOut | ChildState::Interrupted
                ) {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "only the direct parent may resume child `{target_session_id}` from error/interrupted state"
                        ),
                    ));
                }
                return Ok(());
            }
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session `{caller_session_id}` is not authorized to message `{target_session_id}`"
                ),
            ));
        }
        // Direct child -> parent reply (target is the root parent, not in children table).
        if let Some(sender) = children.get(caller_session_id)
            && sender.parent_session_id == target_session_id
        {
            return Ok(());
        }
        Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "unknown or unauthorized message target `{target_session_id}` from `{caller_session_id}`"
            ),
        ))
    }

    /// Verify direct-parent authorization for lifecycle control operations
    /// (`stop_subagent`, `resume`, `request_model_switch`).
    pub fn authorize_lifecycle_control(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<(), LoomError> {
        let children = self.inner.lock_children();
        let child = children.get(child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::Permission,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        if child.parent_session_id != caller_session_id {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session `{caller_session_id}` is not the direct parent of `{child_session_id}`"
                ),
            ));
        }
        Ok(())
    }

    /// Request a model switch for `child_session_id` (direct parent only).
    ///
    /// - `Killed`: rejected with `session_killed`.
    /// - `Running`: queued in the child's [`ModelSwitchSlot`] for the next turn boundary.
    /// - `Idle` / error terminal: applied immediately (invokes `on_applied` if set).
    /// - `Paused(QuotaExhausted)`: applied immediately and wakes the child.
    pub fn request_model_switch(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        switch: PendingModelSwitch,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        self.authorize_lifecycle_control(caller_session_id, child_session_id)?;
        let (state, slot) = {
            let children = self.inner.lock_children();
            let child = children.get(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if child.state == ChildState::Killed {
                return Err(session_killed_error(child_session_id));
            }
            let slot = self
                .inner
                .model_switch_slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(child_session_id)
                .cloned();
            (child.state, slot)
        };
        if state == ChildState::Running {
            let Some(slot) = slot else {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "child session `{child_session_id}` has no registered model switch slot"
                    ),
                ));
            };
            slot.request_switch(switch);
            return Ok(ModelSwitchOutcome::Queued);
        }
        // Apply immediately for Idle, Paused, or resumable error states.
        // Clear `on_applied` before queuing in the slot so it fires once.
        let model = switch.model.clone();
        let mut stored_switch = switch;
        let on_applied = stored_switch.on_applied.take();
        if let Some(slot) = slot {
            slot.request_switch(stored_switch);
        }
        if let Some(callback) = on_applied {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(move || callback(&model)));
        }
        if state
            == (ChildState::Paused {
                reason: PauseReason::QuotaExhausted,
            })
        {
            let _ = self.send_input_with_outcome(
                child_session_id,
                "Model switched after quota exhaustion; continue.",
            )?;
            return Ok(ModelSwitchOutcome::AppliedAndWoke);
        }
        Ok(ModelSwitchOutcome::Applied)
    }

    /// Returns `true` when `child_session_id` is tracked by this runtime and
    /// `ancestor_session_id` appears in its `parent_session_id` chain.
    pub fn is_descendant_of(&self, ancestor_session_id: &str, child_session_id: &str) -> bool {
        let children = self.inner.lock_children();
        is_descendant_locked(&children, ancestor_session_id, child_session_id)
    }
}

fn is_descendant_locked(
    children: &HashMap<String, TrackedChild>,
    ancestor_session_id: &str,
    child_session_id: &str,
) -> bool {
    let mut cursor = child_session_id;
    let mut visited = HashSet::new();
    while visited.insert(cursor) {
        let Some(child) = children.get(cursor) else {
            return false;
        };
        if child.parent_session_id == ancestor_session_id {
            return true;
        }
        cursor = child.parent_session_id.as_str();
    }
    false
}
