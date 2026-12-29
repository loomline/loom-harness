use std::collections::BTreeSet;

use loom_protocol::SessionEvent;

use super::{RuntimeShared, RuntimeState};

impl RuntimeShared {
    pub async fn has_interaction_waiter(&self, interaction_id: &str) -> bool {
        let state = self.state.lock().await;
        state.waiters.contains_key(interaction_id)
            || state.input_waiters.contains_key(interaction_id)
    }

    pub fn pending_ui_prompt_count(&self) -> usize {
        self.pending_ui_prompt_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn seed_pending_ui_prompts(&self, ids: impl IntoIterator<Item = String>) {
        let mut set = self
            .pending_ui_prompt_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in ids {
            set.insert(id);
        }
    }

    pub(super) async fn register_ui_prompt_locked(&self, state: &mut RuntimeState, id: String) {
        let next_count = {
            let mut set = self
                .pending_ui_prompt_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if set.insert(id) {
                Some(set.len())
            } else {
                None
            }
        };
        if let Some(active_count) = next_count {
            self.emit_raw_locked(
                state,
                SessionEvent::UiPromptStateChanged {
                    active_count,
                    depth: active_count,
                    waiting_for_input: active_count > 0,
                },
                false,
            )
            .await;
        }
    }

    pub(super) async fn unregister_ui_prompt_locked(&self, state: &mut RuntimeState, id: &str) {
        let next_count = {
            let mut set = self
                .pending_ui_prompt_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if set.remove(id) {
                Some(set.len())
            } else {
                None
            }
        };
        if let Some(active_count) = next_count {
            self.emit_raw_locked(
                state,
                SessionEvent::UiPromptStateChanged {
                    active_count,
                    depth: active_count,
                    waiting_for_input: active_count > 0,
                },
                false,
            )
            .await;
        }
    }

    pub async fn open_ui_prompt(&self, id: String) -> bool {
        if self.is_deleted() || self.is_deleting() || self.is_unsubscribed() {
            return false;
        }
        let mut state = self.state.lock().await;
        if self.is_deleted() || self.is_deleting() || self.is_unsubscribed() {
            return false;
        }
        self.register_ui_prompt_locked(&mut state, id).await;
        true
    }

    pub async fn close_ui_prompt(&self, id: &str) {
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        let mut state = self.state.lock().await;
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        self.unregister_ui_prompt_locked(&mut state, id).await;
    }

    /// Synchronously removes a tracked UI prompt ID without emitting an async
    /// event. Used by cancellation `Drop` guards to prevent orphaned entries
    /// when a `show` future is dropped mid-await.
    pub fn unregister_ui_prompt_sync(&self, id: &str) -> Option<usize> {
        let mut set = self
            .pending_ui_prompt_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if set.remove(id) {
            Some(set.len())
        } else {
            None
        }
    }

    /// Reconciles tracked `interaction:*` UI prompt IDs against the persisted
    /// session store and live in-memory waiters, removing stale entries (for
    /// example cold-loaded suspensions abandoned at turn start) and emitting
    /// `UiPromptStateChanged` when the active count drops.
    pub async fn reconcile_interaction_ui_prompts(&self) {
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        let Ok(session) = self.store.load(&self.session_id) else {
            return;
        };
        let mut live_ids: BTreeSet<String> = BTreeSet::new();
        if let Ok(ephemeral) = loom_session::pending_ephemeral_interactions(&session) {
            for interaction in ephemeral {
                live_ids.insert(format!("interaction:{}", interaction.id));
            }
        }
        if let Ok(suspensions) = loom_session::pending_suspensions(&session) {
            for (_, req) in suspensions {
                live_ids.insert(format!("interaction:{}", req.interaction_id()));
            }
        }
        let mut state = self.state.lock().await;
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        for id in state.waiters.keys() {
            live_ids.insert(format!("interaction:{id}"));
        }
        for id in state.input_waiters.keys() {
            live_ids.insert(format!("interaction:{id}"));
        }
        let next_count = {
            let mut set = self
                .pending_ui_prompt_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = set.len();
            set.retain(|id| !id.starts_with("interaction:") || live_ids.contains(id));
            (set.len() != before).then_some(set.len())
        };
        if let Some(active_count) = next_count {
            self.emit_raw_locked(
                &mut state,
                SessionEvent::UiPromptStateChanged {
                    active_count,
                    depth: active_count,
                    waiting_for_input: active_count > 0,
                },
                false,
            )
            .await;
        }
    }
}
