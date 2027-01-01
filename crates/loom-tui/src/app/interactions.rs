//! Interaction queue, notification triggers, tick progression, and reconnect
//! status helpers on [`AppState`].

use std::collections::VecDeque;

use loom_app_client::{PendingInteraction, PendingInteractions, Snapshot};

use crate::notify::{
    AppNotification, FocusState, NotificationContext, NotificationSettings, NotificationTrigger,
};

use super::effects::Effect;
use super::modals::{Modal, modal_for_interaction_at};
use super::state::{AppState, QUIT_ARM_HINT};

impl AppState {
    /// Advance the spinner animation tick, smooth streaming reveal (for the
    /// active tab only), flush any expired Vim escape-sequence prefix, and emit
    /// any due file-search effect.
    pub fn handle_tick(&mut self) -> Vec<Effect> {
        self.handle_tick_reporting_reveal().0
    }

    /// Like [`Self::handle_tick`], also reporting whether smooth reveal emitted
    /// new transcript text on this tick.
    pub(crate) fn handle_tick_reporting_reveal(&mut self) -> (Vec<Effect>, bool) {
        self.handle_tick_at(std::time::Instant::now())
    }

    /// Like [`Self::handle_tick_reporting_reveal`] with an explicit clock
    /// instant for deterministic timeout testing.
    pub(crate) fn handle_tick_at(&mut self, now: std::time::Instant) -> (Vec<Effect>, bool) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
        if !self.background {
            self.transcript.set_spinner_tick(self.spinner_tick);
        }
        let reveal_changed = if self.background {
            false
        } else {
            self.transcript.advance_reveal(now)
        };
        let files_supported = self.method_supported(loom_app_client::methods::FILES_SEARCH);
        let triggers_supported = self.method_supported(loom_app_client::methods::TRIGGER_LIST);
        let mut effects = if files_supported {
            let ticked = self.file_search.on_tick(self.spinner_tick);
            self.filter_file_search_cancel(ticked)
        } else if triggers_supported {
            Vec::new()
        } else {
            self.reset_file_search()
        };
        if self.quit_armed && !self.quit_arm_active_at(now) {
            self.disarm_quit();
            if self.status_hint.as_deref() == Some(QUIT_ARM_HINT) {
                self.status_hint = None;
            }
        }
        let toasts_pruned = self.prune_expired_toasts(now);
        for modal in self.modals.iter_mut() {
            if let Modal::Approval { guard_until, .. } = modal
                && guard_until.is_some_and(|until| now >= until)
            {
                *guard_until = None;
            }
        }
        let flushed = {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            composer.edit_editor(|editor| vim.flush_expired_escape(editor, now))
        };
        if flushed {
            self.sync_palette();
            effects.extend(self.sync_mentions());
        }
        (effects, reveal_changed || toasts_pruned)
    }

    /// Queue position `(1-based current, total)` for the active or queued
    /// interaction id when present.
    pub fn interaction_queue_position(&self, interaction_id: &str) -> Option<(usize, usize)> {
        let active = self.modals.active_interaction_id();
        let total = usize::from(active.is_some()) + self.interaction_queue.len();
        if active == Some(interaction_id) {
            return Some((1, total.max(1)));
        }
        let offset = usize::from(active.is_some());
        self.interaction_queue
            .iter()
            .position(|item| item.id == interaction_id)
            .map(|index| (offset + index + 1, total))
    }

    /// Seed the FIFO interaction queue from a snapshot slice, deduplicating by id,
    /// and open the first interaction if no interaction modal is active.
    pub(crate) fn seed_interaction_queue(&mut self, interactions: &[PendingInteraction]) {
        self.interaction_queue.clear();
        for interaction in interactions {
            self.enqueue_interaction(interaction);
        }
    }

    /// Record normal composer keystroke timing for the approval idle guard.
    pub(crate) fn record_composer_key_at(&mut self, now: std::time::Instant) {
        self.last_key_input_at = Some(now);
    }

    /// Enqueue a pending interaction in FIFO order deduplicated by id.
    ///
    /// Opens its modal immediately when no interaction modal is active;
    /// otherwise keeps it queued behind the active modal.
    pub(crate) fn enqueue_interaction(&mut self, interaction: &PendingInteraction) {
        self.enqueue_interaction_at(interaction, std::time::Instant::now());
    }

    /// Like [`Self::enqueue_interaction`] with an explicit clock instant for
    /// deterministic idle-guard testing.
    pub(crate) fn enqueue_interaction_at(
        &mut self,
        interaction: &PendingInteraction,
        now: std::time::Instant,
    ) {
        if let Some(modal) = self.modals.interaction_modal_mut(&interaction.id) {
            modal.replace_interaction(interaction.clone());
            return;
        }
        if let Some(existing) = self
            .interaction_queue
            .iter_mut()
            .find(|item| item.id == interaction.id)
        {
            *existing = interaction.clone();
            return;
        }
        if self.modals.active_interaction_id().is_some() {
            self.interaction_queue.push_back(interaction.clone());
        } else {
            self.modals.push(modal_for_interaction_at(
                interaction,
                self.last_key_input_at,
                now,
            ));
        }
    }

    /// Re-insert an interaction whose RPC resolution failed so it is shown
    /// immediately (when no other interaction modal is active) or placed at
    /// the front of the queue.
    pub(crate) fn requeue_interaction_front(&mut self, interaction: &PendingInteraction) {
        if self.modals.has_interaction(&interaction.id) {
            return;
        }
        self.interaction_queue
            .retain(|item| item.id != interaction.id);
        if self.modals.active_interaction_id().is_some() {
            self.interaction_queue.push_front(interaction.clone());
        } else {
            self.modals.push(modal_for_interaction_at(
                interaction,
                self.last_key_input_at,
                std::time::Instant::now(),
            ));
        }
    }

    /// Remove an interaction from both the modal stack and the waiting queue,
    /// preserving any unsubmitted `AskUser` draft, then advance the queue so
    /// the next pending interaction opens.
    pub(crate) fn remove_interaction_from_ui(&mut self, interaction_id: &str) {
        let removed: Vec<_> = self
            .modals
            .iter()
            .filter(|modal| modal.interaction().is_some_and(|i| i.id == interaction_id))
            .cloned()
            .collect();
        for modal in &removed {
            self.preserve_ask_user_draft(modal);
        }
        self.modals.remove_interaction(interaction_id);
        self.interaction_queue
            .retain(|item| item.id != interaction_id);
        self.advance_interaction_queue();
    }

    /// Pop and display the next queued pending interaction when no interaction
    /// modal is currently active.
    pub(crate) fn advance_interaction_queue(&mut self) {
        self.advance_interaction_queue_at(std::time::Instant::now());
    }

    /// Like [`Self::advance_interaction_queue`] with an explicit clock instant.
    pub(crate) fn advance_interaction_queue_at(&mut self, now: std::time::Instant) {
        if self.modals.active_interaction_id().is_some() {
            return;
        }
        while let Some(next) = self.interaction_queue.pop_front() {
            if self.pending.get(&next.id).is_some()
                || self.child_pending_approvals.contains_key(&next.id)
            {
                self.modals
                    .push(modal_for_interaction_at(&next, self.last_key_input_at, now));
                break;
            }
        }
    }

    /// Reconcile the active modal and waiting queue against an authoritative
    /// snapshot while preserving the active modal (and any local selection or
    /// feedback draft) when that interaction is still pending on the server.
    /// Child-owned approvals live independently from parent-only snapshots and
    /// are never wiped by a same-session parent resync/reload.
    pub(crate) fn reconcile_interaction_queue(&mut self, snapshot: &Snapshot) {
        self.pending = PendingInteractions::from_snapshot(snapshot);
        if let Some(active_id) = self.modals.active_interaction_id().map(str::to_string) {
            if let Some(updated) = self.pending.get(&active_id).cloned() {
                if let Some(modal) = self.modals.interaction_modal_mut(&active_id) {
                    modal.replace_interaction(updated);
                }
            } else if !self.child_pending_approvals.contains_key(&active_id) {
                if let Some(modal) = self.modals.interaction_modal_mut(&active_id).cloned() {
                    self.preserve_ask_user_draft(&modal);
                }
                self.modals.remove_interaction(&active_id);
            }
        }
        let mut retained = VecDeque::new();
        for queued in self.interaction_queue.drain(..) {
            if let Some(updated) = self.pending.get(&queued.id).cloned() {
                if self.modals.has_interaction(&updated.id) {
                    continue;
                }
                if !retained
                    .iter()
                    .any(|item: &PendingInteraction| item.id == updated.id)
                {
                    retained.push_back(updated);
                }
            } else if super::subsessions::is_child_interaction(&self.session_id, &queued)
                || self.child_pending_approvals.contains_key(&queued.id)
            {
                if self.modals.has_interaction(&queued.id) {
                    continue;
                }
                if !retained
                    .iter()
                    .any(|item: &PendingInteraction| item.id == queued.id)
                {
                    retained.push_back(queued);
                }
            }
        }
        self.interaction_queue = retained;
        for interaction in &snapshot.pending_interactions {
            if super::subsessions::is_child_interaction(&self.session_id, interaction) {
                self.record_child_pending_approval(interaction);
            }
            self.enqueue_interaction(interaction);
        }
        self.advance_interaction_queue();
    }

    /// Open a modal for one interaction or enqueue it if another interaction
    /// modal is already active.
    pub(crate) fn ensure_interaction_modal(&mut self, interaction: &PendingInteraction) {
        self.enqueue_interaction(interaction);
    }

    /// Record that the tab's connection was lost and is being reconnected.
    ///
    /// Unlike [`AppState::handle_client_event`] with
    /// `ClientEvent::Disconnected`, this keeps the transcript intact and only
    /// surfaces a reconnect hint; reconnectable connections recover their
    /// session by resubscribing.
    pub fn mark_connection_lost(&mut self, detail: Option<String>) {
        self.record_connection_lost(detail);
    }

    /// Clear the reconnect hint after a successful resubscribe.
    pub fn mark_reconnected(&mut self) {
        self.clear_connection_lost();
    }

    /// Replace notification settings and update the trigger/dedupe policy.
    pub fn set_notification_settings(&mut self, settings: NotificationSettings) {
        self.notification_settings = settings.clone();
        self.notification_policy.set_settings(settings);
    }

    /// Record the latest terminal focus state.
    pub fn set_focus(&mut self, focus: FocusState) {
        self.focus = focus;
    }

    /// Notification context for this tab; background tabs count as unfocused.
    pub fn notification_context(&self) -> NotificationContext {
        self.tab_notification_context()
    }

    pub(crate) fn workspace_label(&self) -> String {
        self.workspace.clone().unwrap_or_default()
    }

    /// Evaluate a trigger against the active-tab context and queue any
    /// resulting notification.
    pub fn queue_notification_trigger(
        &mut self,
        trigger: &NotificationTrigger,
    ) -> Option<AppNotification> {
        let context = self.notification_context();
        self.notify_with_context(trigger, &context)
    }

    /// Reusable policy hook for callers that supply their own context, such as
    /// background tabs or extension-hosted waits. Applies mode, focus, and
    /// dedupe policy and queues the notification for the runner.
    pub fn notify_with_context(
        &mut self,
        trigger: &NotificationTrigger,
        context: &NotificationContext,
    ) -> Option<AppNotification> {
        let notification = self.notification_policy.trigger(trigger, context)?;
        self.notification_queue.push_back(notification.clone());
        Some(notification)
    }

    /// Reusable hook for a pending extension UI wait; deduplicated by `id`.
    pub fn notify_extension_ui_wait(
        &mut self,
        id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Option<AppNotification> {
        let trigger = NotificationTrigger::ExtensionUiWait {
            id: id.into(),
            prompt: prompt.into(),
        };
        self.queue_notification_trigger(&trigger)
    }

    /// Drain notifications queued for the runner to emit between frames.
    pub fn take_notifications(&mut self) -> Vec<AppNotification> {
        self.notification_queue.drain(..).collect()
    }

    /// Queue triggers for pending interactions that arrived via a snapshot.
    pub fn notify_pending_interactions(&mut self) {
        let pending: Vec<(String, loom_app_client::InteractionKind)> = self
            .pending
            .iter()
            .map(|interaction| (interaction.id.clone(), interaction.kind.clone()))
            .collect();
        for (id, kind) in pending {
            self.queue_notification_trigger(&NotificationTrigger::Interaction { id, kind });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{SessionInfo, SessionStatus};

    fn empty_snapshot(pending_interactions: Vec<PendingInteraction>) -> Snapshot {
        Snapshot {
            session_id: "s1".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions,
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn reconcile_interaction_queue_preserves_ask_user_draft_when_dropped() {
        let interaction = PendingInteraction::user_input("ask-1", "What next?");
        let mut state = AppState::from_snapshot(&empty_snapshot(vec![interaction]));
        if let Some(Modal::AskUser { composer, .. }) = state.modals.interaction_modal_mut("ask-1") {
            composer.set_text("keep my draft");
        } else {
            panic!("expected active AskUser modal");
        }

        // Authoritative snapshot drops `ask-1`.
        state.reconcile_interaction_queue(&empty_snapshot(Vec::new()));
        assert!(state.modals.is_empty());
        assert_eq!(
            state.ask_user_drafts.get("ask-1").map(String::as_str),
            Some("keep my draft"),
            "dropping active AskUser modal during reconcile must preserve its draft"
        );
        assert_eq!(state.composer.expanded_text(), "keep my draft");
    }
}
