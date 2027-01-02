//! Snapshot adoption (`apply_opened`, `apply_resync`, `apply_authoritative_resync`,
//! `apply_reloaded`, `apply_refreshed`) extracted from `update.rs`.

use loom_app_client::{PendingInteractions, SessionCursor, SessionStatus, Snapshot, methods};

use super::effects::{Activity, Effect, OpenedSession};
use super::state::{AppState, fork_choices_from_snapshot};

impl AppState {
    pub(super) fn rebuild_transcript_from_snapshot(&mut self, snapshot: &Snapshot) {
        let renderers = self.transcript.tool_renderers().clone();
        let item_renderers = self.transcript.item_renderers().clone();
        let markdown_transforms = self.transcript.markdown_transforms().clone();
        let reveal_mode = self.transcript.reveal_mode();
        self.transcript = crate::transcript::Transcript::from_snapshot_with_renderers(
            snapshot,
            item_renderers,
            self.ui_render_descriptors.clone(),
        )
        .with_tool_renderers(renderers)
        .with_markdown_transforms(markdown_transforms);
        self.transcript.set_reveal_mode(reveal_mode);
    }

    pub(super) fn apply_opened(&mut self, opened: OpenedSession) -> Vec<Effect> {
        let snapshot = &opened.snapshot;
        let outgoing_session = self.session_id.clone();
        let mut effects = self.cancel_pending_extension_ui(&outgoing_session);
        // Cancel any in-flight file search using the outgoing session's capabilities
        // before replacing `self.capabilities`.
        effects.extend(self.reset_file_search());
        self.session_id = opened.session_id;
        self.hydrate_ui_descriptor_maps(snapshot);
        self.set_themes(snapshot.themes.clone());
        self.rebuild_transcript_from_snapshot(snapshot);
        self.side_panel = None;
        self.connection_lost = false;
        self.reconnect_attempt = 0;
        self.reconnect_detail = None;
        self.persistent_alert = None;
        self.status_hint = None;
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.context_window_pending_usage = None;
        self.refresh_welcome();
        self.set_extension_states(&snapshot.extension_states);
        // Opening rebuilds every piece of session state from this snapshot,
        // so the cursor must describe exactly that snapshot.
        self.cursor = Some(SessionCursor::from_snapshot(snapshot));
        self.history_cursor = snapshot.history_cursor.clone();
        self.history_loading = false;
        self.search.reset();
        self.search_resume = None;
        self.clear_selection();
        self.pending = PendingInteractions::from_snapshot(snapshot);
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
        self.status = snapshot.status;
        self.pause_reason = snapshot.pause_reason.clone();
        self.resumable = snapshot.resumable;
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.tasks = snapshot.tasks.clone();
        super::task_modal::sort_tasks(&mut self.tasks);
        self.dismissed_subsessions.clear();
        self.opened_read_only = opened.read_only;
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            self.opened_read_only,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.queued_inputs = snapshot.queued_inputs.clone();
        self.output_tokens_per_sec = None;
        self.finish_turn_generation();
        self.activity_started_at = None;
        self.set_activity(if self.running {
            Activity::Working
        } else {
            Activity::Idle
        });
        self.modals.clear();
        self.interaction_queue.clear();
        self.pending_resync = false;
        self.attachments.clear();
        self.pending_prompts.clear();
        self.pending_quick_switch.clear();
        self.composer.set_text("");
        self.vim.after_submit();
        self.palette.reset();
        self.triggers.clear_session_data();
        self.command_completion.reset();
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.notification_policy.clear_dedupe();
        self.notification_queue.clear();
        self.agent_run = 0;
        self.capabilities = opened.capabilities;
        self.set_commands(opened.commands);
        self.seen_diagnostics.clear();
        self.diagnostics.clear();
        self.sync_protocol_diagnostics(&snapshot.diagnostics);
        self.surface_resource_diagnostics(&opened.command_diagnostics, false);
        self.set_models(opened.models);
        self.seed_child_approvals_from_snapshot(&snapshot.pending_interactions);
        for pending in &snapshot.pending_extension_ui {
            effects.extend(self.apply_extension_ui_show(pending.clone()));
        }
        self.notify_pending_interactions();
        effects
    }

    /// Apply a metadata-only refresh snapshot while ignoring stale snapshots
    /// and keeping `self.running` / `self.activity` aligned with `self.status`.
    pub(super) fn apply_refreshed(&mut self, snapshot: &Snapshot) {
        if snapshot.session_id != self.session_id || self.is_stale_snapshot(snapshot) {
            return;
        }
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.context_window_pending_usage = None;
        self.refresh_welcome();
        self.active_work = snapshot.active_work;
        self.tasks = snapshot.tasks.clone();
        super::task_modal::sort_tasks(&mut self.tasks);
        self.status = snapshot.status;
        self.running = snapshot.status == SessionStatus::Running;
        if !self.running && !matches!(self.activity, Activity::Compacting) {
            self.set_activity(Activity::Idle);
        } else if self.running && matches!(self.activity, Activity::Idle) {
            self.set_activity(Activity::Working);
        }
        self.pause_reason = snapshot.pause_reason.clone();
        self.resumable = snapshot.resumable;
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            self.opened_read_only,
        );
        self.set_extension_states(&snapshot.extension_states);
        self.set_ui_descriptors(&snapshot.ui_descriptors, &snapshot.ui_render_descriptors);
        self.set_themes(snapshot.themes.clone());
        self.queued_inputs = snapshot.queued_inputs.clone();
        self.sync_protocol_diagnostics(&snapshot.diagnostics);
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
    }

    /// Adopt an authoritative snapshot after a sequence gap or log epoch
    /// change, ignoring stale snapshots older than the current cursor.
    pub(crate) fn apply_resync(&mut self, snapshot: &Snapshot) -> Vec<Effect> {
        self.apply_resync_inner(snapshot, false)
    }

    /// Force-adopt an authoritative snapshot (used when `session/subscribe`
    /// reports `replayed: false`), bypassing `is_stale_snapshot` and resetting
    /// the cursor to the snapshot's `(log_epoch, seq)`.
    pub(crate) fn apply_authoritative_resync(&mut self, snapshot: &Snapshot) -> Vec<Effect> {
        self.apply_resync_inner(snapshot, true)
    }

    fn apply_resync_inner(&mut self, snapshot: &Snapshot, force: bool) -> Vec<Effect> {
        if !force && self.is_stale_snapshot(snapshot) {
            return Vec::new();
        }
        let same_session = snapshot.session_id == self.session_id;
        let saved_scroll = (same_session && !self.transcript.is_following()).then(|| {
            (
                self.transcript.viewport_offset(),
                self.transcript.viewport_width(),
                self.transcript.viewport_height(),
                self.transcript.has_unseen_output(),
            )
        });
        let had_active_search = same_session && self.search.is_active();
        let outgoing_session = self.session_id.clone();
        let mut effects = if same_session {
            Vec::new()
        } else {
            self.cancel_pending_extension_ui(&outgoing_session)
        };
        self.session_id = snapshot.session_id.clone();
        self.hydrate_ui_descriptor_maps(snapshot);
        self.set_themes(snapshot.themes.clone());
        self.rebuild_transcript_from_snapshot(snapshot);
        if let Some((top, width, height, unseen)) = saved_scroll {
            self.transcript
                .restore_scroll_offset(top, width, height, unseen);
        }
        self.history_cursor = snapshot.history_cursor.clone();
        self.history_loading = false;
        if !same_session {
            self.side_panel = None;
            self.attachments.clear();
            self.child_pending_approvals.clear();
            self.pending_prompts.clear();
            self.pending_quick_switch.clear();
            self.search.reset();
            self.search_resume = None;
            self.clear_selection();
            self.modals.clear();
            self.interaction_queue.clear();
            self.palette.reset();
            self.triggers.clear_session_data();
            self.command_completion.reset();
            self.seen_diagnostics.clear();
            self.diagnostics.clear();
            self.output_tokens_per_sec = None;
            self.finish_turn_generation();
            self.activity_started_at = None;
            effects.extend(self.reset_file_search());
        } else {
            if had_active_search {
                effects.extend(self.search_refresh_preserving());
            }
            effects.extend(self.reload_side_panel());
        }
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.context_window_pending_usage = None;
        self.refresh_welcome();
        self.set_extension_states(&snapshot.extension_states);
        self.output_tokens_per_sec = None;
        self.finish_turn_generation();
        if force {
            self.cursor = Some(SessionCursor::from_snapshot(snapshot));
        } else {
            match self.cursor.as_mut() {
                Some(cursor) if cursor.session_id == snapshot.session_id => {
                    cursor.adopt_snapshot(snapshot);
                }
                _ => self.cursor = Some(SessionCursor::from_snapshot(snapshot)),
            }
        }
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
        self.status = snapshot.status;
        self.pause_reason = snapshot.pause_reason.clone();
        self.resumable = snapshot.resumable;
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.tasks = snapshot.tasks.clone();
        super::task_modal::sort_tasks(&mut self.tasks);
        if !same_session {
            self.dismissed_subsessions.clear();
        }
        if !same_session {
            self.opened_read_only = false;
        }
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            self.opened_read_only,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.queued_inputs = snapshot.queued_inputs.clone();
        self.set_activity(if self.running {
            Activity::Working
        } else {
            Activity::Idle
        });
        self.connection_lost = false;
        self.reconnect_attempt = 0;
        self.reconnect_detail = None;
        self.sync_protocol_diagnostics(&snapshot.diagnostics);
        self.reconcile_interaction_queue(snapshot);
        effects.extend(self.reconcile_pending_extension_ui(&snapshot.pending_extension_ui));
        self.notify_pending_interactions();
        if self.method_supported(methods::COMMAND_LIST) {
            effects.push(Effect::RefreshCommands);
        }
        if self.method_supported(methods::MODEL_LIST) {
            effects.push(Effect::LoadModels);
        }
        effects
    }

    pub(crate) fn apply_reloaded(&mut self, snapshot: &Snapshot) -> Vec<Effect> {
        if self.is_stale_snapshot(snapshot) {
            return Vec::new();
        }
        let same_session = snapshot.session_id == self.session_id;
        let outgoing_session = self.session_id.clone();
        let mut effects = if same_session {
            Vec::new()
        } else {
            self.cancel_pending_extension_ui(&outgoing_session)
        };
        self.session_id = snapshot.session_id.clone();
        self.hydrate_ui_descriptor_maps(snapshot);
        self.set_themes(snapshot.themes.clone());
        self.rebuild_transcript_from_snapshot(snapshot);
        self.side_panel = None;
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.context_window_pending_usage = None;
        self.refresh_welcome();
        self.set_extension_states(&snapshot.extension_states);
        self.output_tokens_per_sec = None;
        self.finish_turn_generation();
        match self.cursor.as_mut() {
            Some(cursor) if cursor.session_id == snapshot.session_id => {
                cursor.adopt_snapshot(snapshot);
            }
            _ => self.cursor = Some(SessionCursor::from_snapshot(snapshot)),
        }
        self.history_cursor = snapshot.history_cursor.clone();
        self.history_loading = false;
        self.search.reset();
        self.search_resume = None;
        self.clear_selection();
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
        self.status = snapshot.status;
        self.pause_reason = snapshot.pause_reason.clone();
        self.resumable = snapshot.resumable;
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.tasks = snapshot.tasks.clone();
        super::task_modal::sort_tasks(&mut self.tasks);
        if !same_session {
            self.opened_read_only = false;
        }
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            self.opened_read_only,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.queued_inputs = snapshot.queued_inputs.clone();
        self.set_activity(if self.running {
            Activity::Working
        } else {
            Activity::Idle
        });
        self.connection_lost = false;
        self.reconnect_attempt = 0;
        self.reconnect_detail = None;
        self.sync_protocol_diagnostics(&snapshot.diagnostics);
        if same_session {
            self.modals.retain(|modal| {
                matches!(modal, super::modals::Modal::ExtensionUi { .. })
                    || modal.interaction().is_some()
            });
            self.reconcile_interaction_queue(snapshot);
            effects.extend(self.reconcile_pending_extension_ui(&snapshot.pending_extension_ui));
        } else {
            self.triggers.clear_session_data();
            self.attachments.clear();
            self.pending_quick_switch.clear();
            self.modals.clear();
            self.interaction_queue.clear();
            self.pending = PendingInteractions::from_snapshot(snapshot);
            self.seed_child_approvals_from_snapshot(&snapshot.pending_interactions);
            for pending in &snapshot.pending_extension_ui {
                effects.extend(self.apply_extension_ui_show(pending.clone()));
            }
        }
        self.notify_pending_interactions();
        if self.method_supported(methods::COMMAND_LIST) {
            effects.push(Effect::RefreshCommands);
        }
        if self.method_supported(methods::MODEL_LIST) {
            effects.push(Effect::LoadModels);
        }
        effects
    }

    /// Whether `snapshot` is older than the cursor this state already applied.
    pub(super) fn is_stale_snapshot(&self, snapshot: &Snapshot) -> bool {
        self.cursor
            .as_ref()
            .is_some_and(|cursor| cursor.is_stale_snapshot(snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{Message, SessionInfo, SnapshotMessage};

    fn snap(seq: u64, cursor: Option<&str>, text: &str) -> Snapshot {
        Snapshot {
            session_id: "s-sync".to_string(),
            log_epoch: 1,
            seq,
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
            messages: vec![SnapshotMessage {
                entry_id: None,
                message: Message::user(text),
            }],
            history_cursor: cursor.map(str::to_string),
            pending_interactions: Vec::new(),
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
    fn resync_updates_history_cursor_before_refreshing_active_search() {
        let mut state = AppState::from_snapshot(&snap(1, None, "hello"));
        state.search.open();
        state.search.set_query("missing");
        state.search.recompute(&state.transcript, true);
        state.history_loading = true;

        let effects = state.apply_resync(&snap(2, Some("cursor-2"), "still absent"));
        assert_eq!(state.history_cursor.as_deref(), Some("cursor-2"));
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::LoadHistory {
                    before_entry_id, ..
                } if before_entry_id.as_deref() == Some("cursor-2")
            )),
            "expected LoadHistory using refreshed cursor, got {effects:?}"
        );
    }
}
