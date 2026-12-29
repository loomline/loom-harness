//! Authoritative tracking for unconsumed user steer and follow-up inputs.

use loom_core::AgentInput;
use loom_protocol::params::StreamingBehavior;
use loom_protocol::results::{AttachmentRef, QueuedInputItem};

use super::state::RuntimeState;

/// One tracked user input awaiting delivery as either a mid-turn steer or a
/// queued follow-up turn.
#[derive(Debug, Clone)]
pub struct TrackedQueuedInput {
    pub item: QueuedInputItem,
    pub input: AgentInput,
    /// Follow-up turn id when this entry sits in `RuntimeState::follow_ups`.
    pub turn_id: Option<String>,
    /// True while buffered in `ActiveTurnState::pending_steers` before the
    /// backend attaches a `SteerSink`.
    pub pre_attach: bool,
    /// Backend correlation id returned by `SteerSink::steer_with_id` once
    /// pushed into the active turn's steer queue.
    pub backend_steer_id: Option<String>,
}

/// Builds a wire [`QueuedInputItem`] from a raw [`AgentInput`], preserving
/// exact text so clients can restore the original draft when dequeued.
pub fn build_queued_input_item(
    id: String,
    input: &AgentInput,
    behavior: StreamingBehavior,
    created_at_ms: u64,
) -> QueuedInputItem {
    let message = input.to_user_message();
    let mut text = String::new();
    let mut attachment_count = 0usize;
    let mut attachments = Vec::new();
    for block in &message.content {
        match block {
            loom_core::ContentBlock::Text { text: part } => {
                text.push_str(part);
            }
            loom_core::ContentBlock::Media {
                kind,
                media_type,
                source: loom_core::MediaSource::Artifact(artifact_ref),
                name,
            } => {
                attachment_count += 1;
                attachments.push(AttachmentRef {
                    artifact_ref: artifact_ref.clone(),
                    name: name.clone().unwrap_or_else(|| "attachment".to_string()),
                    media_type: media_type.clone(),
                    bytes: artifact_ref.bytes,
                    sha256: artifact_ref
                        .sha256
                        .clone()
                        .unwrap_or_else(|| artifact_ref.id.clone()),
                    kind: *kind,
                });
            }
            loom_core::ContentBlock::Media { .. } => {
                attachment_count += 1;
            }
            _ => {}
        }
    }
    QueuedInputItem {
        id,
        text,
        behavior,
        attachment_count,
        attachments,
        created_at_ms,
    }
}

impl RuntimeState {
    fn alloc_queued_input_id(&mut self) -> String {
        let seq = self.next_queued_input_seq;
        self.next_queued_input_seq = self.next_queued_input_seq.wrapping_add(1).max(1);
        format!("q-{seq}")
    }

    pub(crate) fn enqueue_tracked_follow_up(
        &mut self,
        turn_id: String,
        input: AgentInput,
        created_at_ms: u64,
    ) -> QueuedInputItem {
        let id = self.alloc_queued_input_id();
        let item = build_queued_input_item(id, &input, StreamingBehavior::FollowUp, created_at_ms);
        self.queued_inputs.push_back(TrackedQueuedInput {
            item: item.clone(),
            input,
            turn_id: Some(turn_id),
            pre_attach: false,
            backend_steer_id: None,
        });
        item
    }

    pub(crate) fn enqueue_tracked_pre_attach_steer(
        &mut self,
        input: AgentInput,
        created_at_ms: u64,
    ) -> QueuedInputItem {
        let id = self.alloc_queued_input_id();
        let item = build_queued_input_item(id, &input, StreamingBehavior::Steer, created_at_ms);
        self.queued_inputs.push_back(TrackedQueuedInput {
            item: item.clone(),
            input,
            turn_id: None,
            pre_attach: true,
            backend_steer_id: None,
        });
        item
    }

    pub(crate) fn enqueue_tracked_steer(
        &mut self,
        input: AgentInput,
        backend_steer_id: Option<String>,
        created_at_ms: u64,
    ) -> QueuedInputItem {
        let id = self.alloc_queued_input_id();
        let item = build_queued_input_item(id, &input, StreamingBehavior::Steer, created_at_ms);
        self.queued_inputs.push_back(TrackedQueuedInput {
            item: item.clone(),
            input,
            turn_id: None,
            pre_attach: false,
            backend_steer_id,
        });
        item
    }

    /// Snapshot of currently queued items in arrival order.
    pub(crate) fn queued_input_items(&self) -> Vec<QueuedInputItem> {
        self.queued_inputs
            .iter()
            .map(|entry| entry.item.clone())
            .collect()
    }

    /// Binds the next unbound `pre_attach` steer entry to the correlation id
    /// returned by `SteerSink::steer_with_id` when `pending_steers` flushes.
    pub(crate) fn bind_pre_attach_steer_id(&mut self, backend_steer_id: Option<String>) {
        if let Some(entry) = self
            .queued_inputs
            .iter_mut()
            .find(|entry| entry.pre_attach && entry.item.behavior == StreamingBehavior::Steer)
        {
            entry.pre_attach = false;
            entry.backend_steer_id = backend_steer_id;
        }
    }

    /// Prunes tracked steer entries that are no longer present in the active
    /// backend steer queue (consumed, claimed, or discarded). Returns `true`
    /// if any entry was removed.
    pub(crate) fn reconcile_queued_steers(&mut self) -> bool {
        if self.active.is_none() {
            return self.clear_tracked_steers();
        }
        let Some(live_ids) = self
            .active
            .as_ref()
            .and_then(|active| active.steer.as_ref())
            .and_then(|steer| steer.queued_steer_ids())
        else {
            return false;
        };
        let before = self.queued_inputs.len();
        self.queued_inputs.retain(|entry| {
            if entry.item.behavior == StreamingBehavior::FollowUp || entry.pre_attach {
                return true;
            }
            entry
                .backend_steer_id
                .as_deref()
                .is_some_and(|id| live_ids.iter().any(|live| live == id))
        });
        self.queued_inputs.len() != before
    }

    /// Removes a follow-up entry when promoted to run as the active turn.
    pub(crate) fn promote_tracked_follow_up(&mut self, turn_id: &str) -> bool {
        let before = self.queued_inputs.len();
        self.queued_inputs
            .retain(|entry| entry.turn_id.as_deref() != Some(turn_id));
        self.queued_inputs.len() != before
    }

    /// Removes all tracked follow-up entries (for example on cancel or error).
    pub(crate) fn clear_tracked_follow_ups(&mut self) -> bool {
        let before = self.queued_inputs.len();
        self.queued_inputs
            .retain(|entry| entry.item.behavior != StreamingBehavior::FollowUp);
        self.queued_inputs.len() != before
    }

    /// Removes all tracked steer entries when the active turn ends without
    /// promoting them.
    pub(crate) fn clear_tracked_steers(&mut self) -> bool {
        let before = self.queued_inputs.len();
        self.queued_inputs
            .retain(|entry| entry.item.behavior != StreamingBehavior::Steer);
        self.queued_inputs.len() != before
    }

    /// Retags a residual undelivered steer as a queued follow-up turn,
    /// preserving its original `id` and `created_at_ms`. Returns `true` if an
    /// existing tracked steer was updated.
    pub(crate) fn retag_residual_steer_as_follow_up(
        &mut self,
        input: &AgentInput,
        new_turn_id: String,
    ) -> bool {
        let target = input.to_user_message();
        let pos = self.queued_inputs.iter().rposition(|entry| {
            entry.item.behavior == StreamingBehavior::Steer
                && super::state::messages_match(&entry.input.to_user_message(), &target)
        });
        let Some(pos) = pos else {
            return false;
        };
        if let Some(entry) = self.queued_inputs.remove(pos) {
            let mut updated = entry;
            updated.item.behavior = StreamingBehavior::FollowUp;
            updated.turn_id = Some(new_turn_id);
            updated.pre_attach = false;
            updated.backend_steer_id = None;
            self.queued_inputs.push_front(updated);
            return true;
        }
        false
    }

    /// Pushes residual undelivered steers to the front of `follow_ups` in
    /// arrival order, retagging any matching tracked steer entries as
    /// follow-ups and clearing any remaining steer entries. Returns `true` if
    /// the visible queued input list changed.
    pub(crate) fn promote_residual_steers(&mut self, residual_steers: Vec<AgentInput>) -> bool {
        let mut changed = false;
        for input in residual_steers.into_iter().rev() {
            let next_turn_id = uuid::Uuid::new_v4().simple().to_string();
            changed |= self.retag_residual_steer_as_follow_up(&input, next_turn_id.clone());
            self.follow_ups.push_front(super::state::QueuedTurn {
                turn_id: next_turn_id,
                input,
                wake: false,
                entry_backed: false,
            });
        }
        changed | self.clear_tracked_steers()
    }

    /// Atomically removes an unconsumed queued input identified by `input_id`.
    ///
    /// Returns `(removed_item, queue_changed)`. When a steer has already been
    /// consumed by the backend loop (or the backend does not support atomic
    /// steer removal), `removed_item` is `None`.
    pub(crate) fn dequeue_input(&mut self, input_id: &str) -> (Option<QueuedInputItem>, bool) {
        let mut changed = self.reconcile_queued_steers();
        let Some(pos) = self
            .queued_inputs
            .iter()
            .position(|entry| entry.item.id == input_id)
        else {
            return (None, changed);
        };
        let behavior = self.queued_inputs[pos].item.behavior;
        if behavior == StreamingBehavior::FollowUp {
            let removed = self.queued_inputs.remove(pos).expect("position checked");
            if let Some(turn_id) = removed.turn_id.as_deref() {
                self.follow_ups.retain(|turn| turn.turn_id != turn_id);
            }
            return (Some(removed.item), true);
        }
        if self.queued_inputs[pos].pre_attach {
            let pre_attach_index = self
                .queued_inputs
                .iter()
                .take(pos)
                .filter(|entry| entry.pre_attach && entry.item.behavior == StreamingBehavior::Steer)
                .count();
            let removed_from_active = self.active.as_mut().and_then(|active| {
                (pre_attach_index < active.pending_steers.len())
                    .then(|| active.pending_steers.remove(pre_attach_index))
            });
            if removed_from_active.is_some() {
                let removed = self.queued_inputs.remove(pos).expect("position checked");
                crate::turn::remove_matching_pending_user_message(
                    &mut self.pending_user_messages,
                    &removed.input,
                );
                return (Some(removed.item), true);
            }
            return (None, changed);
        }
        let Some(steer_id) = self.queued_inputs[pos].backend_steer_id.clone() else {
            return (None, changed);
        };
        let removed_from_backend = self
            .active
            .as_ref()
            .and_then(|active| active.steer.as_ref())
            .is_some_and(|steer| steer.remove_steer(&steer_id));
        if removed_from_backend {
            let removed = self.queued_inputs.remove(pos).expect("position checked");
            crate::turn::remove_matching_pending_user_message(
                &mut self.pending_user_messages,
                &removed.input,
            );
            changed = true;
            return (Some(removed.item), changed);
        }
        if self.reconcile_queued_steers() {
            changed = true;
        }
        (None, changed)
    }
}
