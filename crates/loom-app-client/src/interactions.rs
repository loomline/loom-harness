use std::collections::BTreeMap;

use loom_core::PendingInteraction;
use loom_protocol::{SessionEvent, Snapshot};

/// Pending interactions tracked from a snapshot plus live session events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingInteractions {
    items: BTreeMap<String, PendingInteraction>,
}

impl PendingInteractions {
    /// Seeds the set from a session snapshot.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        let items = snapshot
            .pending_interactions
            .iter()
            .cloned()
            .map(|interaction| (interaction.id.clone(), interaction))
            .collect();
        Self { items }
    }

    /// Applies a session event and reports whether the pending set changed.
    pub fn apply(&mut self, event: &SessionEvent) -> bool {
        match event {
            SessionEvent::InteractionPending { interaction } => {
                let id = interaction.id.clone();
                let changed = self.items.get(&id) != Some(interaction);
                if changed {
                    self.items.insert(id, interaction.clone());
                }
                changed
            }
            SessionEvent::InteractionResolved { interaction_id, .. } => {
                self.items.remove(interaction_id).is_some()
            }
            _ => false,
        }
    }

    pub fn get(&self, interaction_id: &str) -> Option<&PendingInteraction> {
        self.items.get(interaction_id)
    }

    pub fn remove(&mut self, interaction_id: &str) -> Option<PendingInteraction> {
        self.items.remove(interaction_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &PendingInteraction> {
        self.items.values()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Returns every tracked pending interaction in deterministic id order.
    pub fn all(&self) -> Vec<&PendingInteraction> {
        self.items.values().collect()
    }

    /// Returns pending interactions whose authoritative `session_id` matches.
    pub fn for_session(&self, session_id: &str) -> Vec<&PendingInteraction> {
        self.items
            .values()
            .filter(|interaction| interaction.session_id.as_deref() == Some(session_id))
            .collect()
    }

    /// Returns pending interactions bubbled from children of `parent_session_id`.
    pub fn for_parent(&self, parent_session_id: &str) -> Vec<&PendingInteraction> {
        self.items
            .values()
            .filter(|interaction| {
                interaction.parent_session_id.as_deref() == Some(parent_session_id)
            })
            .collect()
    }

    /// Counts pending interactions bubbled from children of `parent_session_id`.
    pub fn count_for_parent(&self, parent_session_id: &str) -> usize {
        self.items
            .values()
            .filter(|interaction| {
                interaction.parent_session_id.as_deref() == Some(parent_session_id)
            })
            .count()
    }
}
