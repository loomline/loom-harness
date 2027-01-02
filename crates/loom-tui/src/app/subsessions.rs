//! Subsession lifecycle state, non-blocking child approvals, side-panel
//! promotion, unified `@` trigger acceptance, and DM submit routing.

use loom_app_client::{
    ClientError, PendingInteraction, PromptContent, SessionEvent, SessionEventParams,
    SessionListResult, SessionStatus, SubsessionDescriptor, SubsessionState, TriggerKind,
    TriggerListResult, methods,
};

use crate::editor::MentionAtom;
use crate::mentions::{DmRoute, MentionEntry, resolve_dm_route};
use crate::notify::NotificationTrigger;
use crate::transcript::NoticeLevel;

use super::effects::{Activity, Effect, SessionTarget};
use super::modals::{Modal, modal_for_interaction};
use super::state::{AppState, PendingPrompt, PendingPromptDraft};
use super::subsession_modal::SubsessionsModalState;

/// Compute whether a tab should be read-only from status, subsession metadata,
/// and whether it was opened via cold `session/read`.
pub(crate) fn compute_read_only(
    status: SessionStatus,
    subsession: Option<&SubsessionDescriptor>,
    opened_read_only: bool,
) -> bool {
    opened_read_only
        || status == SessionStatus::Killed
        || subsession.is_some_and(|desc| !desc.interactive || desc.state.is_killed())
}

/// Convert a [`SubsessionState`] to the closest [`SessionStatus`].
pub(crate) fn session_status_from_subsession(state: SubsessionState) -> SessionStatus {
    match state {
        SubsessionState::Running => SessionStatus::Running,
        SubsessionState::Paused => SessionStatus::Paused,
        SubsessionState::Killed => SessionStatus::Killed,
        _ => SessionStatus::Idle,
    }
}

/// True when `interaction` belongs to a different (child/background) session
/// than the active tab.
///
/// Interactions with `session_id: None` and `parent_session_id: None` are
/// treated as belonging to the active tab so existing hosts/tests that omit
/// `session_id` keep working unchanged.
pub(crate) fn is_child_interaction(
    active_session_id: &str,
    interaction: &PendingInteraction,
) -> bool {
    match interaction.session_id.as_deref() {
        Some(target) => target != active_session_id,
        None => interaction.parent_session_id.is_some(),
    }
}

/// True when `interaction` is a bubbled child approval whose `Always allow`
/// option must be hidden so child grants cannot widen parent/global policy.
pub fn is_child_approval(interaction: &PendingInteraction) -> bool {
    interaction.parent_session_id.is_some()
}

impl AppState {
    /// Human-readable read-only label when prompt submission is disabled.
    pub fn read_only_label(&self) -> Option<&'static str> {
        if !self.read_only {
            return None;
        }
        if self.status == SessionStatus::Killed
            || self
                .subsession
                .as_ref()
                .is_some_and(|desc| desc.state.is_killed())
        {
            Some("read-only (killed)")
        } else {
            Some("read-only")
        }
    }

    /// Count of pending child approvals currently tracked on this tab.
    pub fn child_pending_approval_count(&self) -> usize {
        self.child_pending_approvals.len()
    }

    /// Count of pending child approvals belonging to one child session id.
    pub fn child_pending_approvals_for(&self, child_session_id: &str) -> usize {
        self.child_pending_approvals
            .values()
            .filter(|interaction| interaction.session_id.as_deref() == Some(child_session_id))
            .count()
    }

    /// True when `descriptor` belongs to this session's subagent tree (direct
    /// child, rooted at this session, or descendant of a tracked subsession).
    pub(crate) fn is_in_session_tree(&self, descriptor: &SubsessionDescriptor) -> bool {
        if descriptor.child_session_id == self.session_id {
            return false;
        }
        let expected_root = self
            .subsession
            .as_ref()
            .and_then(|s| s.root_session_id.as_deref())
            .unwrap_or(self.session_id.as_str());
        if let Some(root) = descriptor.root_session_id.as_deref()
            && root != expected_root
        {
            return false;
        }
        descriptor.root_session_id.as_deref() == Some(self.session_id.as_str())
            || descriptor.parent_session_id == self.session_id
            || self
                .subsessions
                .iter()
                .any(|entry| entry.child_session_id == descriptor.parent_session_id)
    }

    /// Hide a finished subsession from the bottom agent strip without killing it.
    pub(crate) fn dismiss_subsession(&mut self, session_id: &str) {
        let is_running = self
            .subsessions
            .iter()
            .find(|desc| desc.child_session_id == session_id)
            .is_some_and(|desc| matches!(desc.state, SubsessionState::Running));
        if is_running || self.child_pending_approvals_for(session_id) > 0 {
            self.status_hint = Some("cannot dismiss active subsession".to_string());
            return;
        }
        self.dismissed_subsessions.insert(session_id.to_string());
        let len = self.agent_strip_entries().len();
        self.agent_strip.clamp(len);
    }

    /// Apply a `SessionEvent::SubsessionUpdated` descriptor.
    pub(crate) fn apply_subsession_updated(&mut self, descriptor: SubsessionDescriptor) {
        if descriptor.child_session_id == self.session_id {
            self.status = session_status_from_subsession(descriptor.state);
            self.pause_reason = descriptor.pause_reason.clone();
            self.resumable = matches!(
                descriptor.state,
                SubsessionState::Paused
                    | SubsessionState::Failed
                    | SubsessionState::TimedOut
                    | SubsessionState::Interrupted
            );
            self.running = matches!(descriptor.state, SubsessionState::Running);
            let next_activity = if self.running {
                Activity::Working
            } else {
                Activity::Idle
            };
            self.set_activity(next_activity);
            self.read_only =
                compute_read_only(self.status, Some(&descriptor), self.opened_read_only);
            self.subsession = Some(descriptor.clone());
        }
        if self.is_in_session_tree(&descriptor) {
            if matches!(descriptor.state, SubsessionState::Running) {
                self.dismissed_subsessions
                    .remove(&descriptor.child_session_id);
            }
            let local_pending = self.child_pending_approvals_for(&descriptor.child_session_id);
            let mut merged = descriptor.clone();
            merged.pending_approvals = merged.pending_approvals.max(local_pending);
            if let Some(existing) = self
                .subsessions
                .iter_mut()
                .find(|entry| entry.child_session_id == merged.child_session_id)
            {
                *existing = merged.clone();
            } else {
                self.subsessions.push(merged.clone());
            }
            for modal in self.modals.iter_mut() {
                if let Modal::Subsessions(state) = modal {
                    state.upsert_descriptor(&merged, local_pending);
                }
            }
        }
    }

    /// Apply a child-envelope session event (approval pending/resolved or
    /// subsession update) routed to this parent tab without touching the
    /// parent's durable `SessionCursor`, transcript, or active turn.
    ///
    /// Returns `true` when the event matched this parent tab and was applied.
    pub fn handle_child_session_event(&mut self, params: &SessionEventParams) -> bool {
        if params.session_id == self.session_id {
            return false;
        }
        match &params.event {
            SessionEvent::InteractionPending { interaction } => {
                if interaction
                    .session_id
                    .as_deref()
                    .is_some_and(|sid| sid != params.session_id)
                {
                    return false;
                }
                let owns_child = interaction.parent_session_id.as_deref()
                    == Some(self.session_id.as_str())
                    || self
                        .subsessions
                        .iter()
                        .any(|desc| desc.child_session_id == params.session_id);
                if !owns_child {
                    return false;
                }
                if let Some(existing) = self.child_pending_approvals.get(&interaction.id)
                    && existing.session_id.as_deref() != Some(params.session_id.as_str())
                {
                    return false;
                }
                let mut owned = interaction.clone();
                if owned.session_id.is_none() {
                    owned.session_id = Some(params.session_id.clone());
                }
                if owned.parent_session_id.is_none() {
                    owned.parent_session_id = Some(self.session_id.clone());
                }
                self.record_child_pending_approval(&owned);
                self.ensure_interaction_modal(&owned);
                let _ = self.reset_file_search();
                let trigger = NotificationTrigger::Interaction {
                    id: owned.id.clone(),
                    kind: owned.kind.clone(),
                };
                self.queue_notification_trigger(&trigger);
                true
            }
            SessionEvent::InteractionResolved { interaction_id, .. } => {
                let matches_child = self
                    .child_pending_approvals
                    .get(interaction_id)
                    .is_some_and(|item| {
                        item.session_id.as_deref() == Some(params.session_id.as_str())
                    });
                if !matches_child {
                    return false;
                }
                self.remove_child_pending_approval(interaction_id);
                self.pending_quick_switch
                    .retain(|item| item.interaction.id != *interaction_id);
                self.remove_interaction_from_ui(interaction_id);
                true
            }
            SessionEvent::SubsessionUpdated { descriptor }
                if descriptor.child_session_id == params.session_id
                    && self.is_in_session_tree(descriptor) =>
            {
                self.apply_subsession_updated(descriptor.clone());
                true
            }
            _ => false,
        }
    }

    /// Store a pending interaction belonging to a child/background session
    /// so badges, lookup, and approval resolution stay in sync.
    pub(crate) fn record_child_pending_approval(&mut self, interaction: &PendingInteraction) {
        if let Some(child_id) = interaction.session_id.as_deref() {
            self.dismissed_subsessions.remove(child_id);
        }
        self.child_pending_approvals
            .insert(interaction.id.clone(), interaction.clone());
        self.refresh_child_pending_badge(interaction.session_id.as_deref());
    }

    /// Remove a resolved interaction from `child_pending_approvals` and update
    /// the matching subsession descriptor badge.
    pub(crate) fn remove_child_pending_approval(&mut self, interaction_id: &str) {
        if let Some(removed) = self.child_pending_approvals.remove(interaction_id) {
            self.refresh_child_pending_badge(removed.session_id.as_deref());
        }
    }

    fn refresh_child_pending_badge(&mut self, child_session_id: Option<&str>) {
        let Some(child_id) = child_session_id else {
            return;
        };
        let count = self.child_pending_approvals_for(child_id);
        if let Some(desc) = self
            .subsessions
            .iter_mut()
            .find(|entry| entry.child_session_id == child_id)
        {
            desc.pending_approvals = count;
        }
        for modal in self.modals.iter_mut() {
            if let Modal::Subsessions(state) = modal
                && let Some(item) = state
                    .entries
                    .iter_mut()
                    .find(|entry| entry.session_id == child_id)
            {
                item.pending_approvals = count;
            }
        }
    }

    /// Open `Modal::Approval` for the next pending child approval (optionally
    /// targeting one child session id).
    pub fn jump_pending_approval(&mut self, target_session_id: Option<&str>) -> Vec<Effect> {
        let next = self
            .child_pending_approvals
            .values()
            .find(|interaction| match target_session_id {
                Some(target) => interaction.session_id.as_deref() == Some(target),
                None => true,
            })
            .cloned();
        let Some(interaction) = next else {
            self.status_hint = Some("no pending child approvals".to_string());
            return Vec::new();
        };
        if !self.modals.has_interaction(&interaction.id) {
            self.modals.push(modal_for_interaction(&interaction));
        }
        self.reset_file_search()
    }

    /// Promote the child session currently previewed in the read-only side
    /// panel into a full `Tab` (interactive unless `Killed`).
    pub fn promote_side_panel(&mut self) -> Vec<Effect> {
        let Some(panel) = self.side_panel.take() else {
            return Vec::new();
        };
        let is_killed = self
            .subsessions
            .iter()
            .find(|desc| desc.child_session_id == panel.session_id)
            .is_some_and(|desc| desc.state.is_killed());
        let target = if is_killed {
            SessionTarget::ReadOnly(panel.session_id)
        } else {
            SessionTarget::Resume(panel.session_id)
        };
        vec![Effect::OpenSessionInNewTab { target }]
    }

    /// Open the generic subsession inspector modal backed by
    /// `CommandActionKind::InspectSubsessions`.
    pub(crate) fn open_subsessions_modal(&mut self) -> Vec<Effect> {
        let profiles = self.triggers.items_of_kind(TriggerKind::Profile);
        let load_sessions = self.method_supported(methods::SESSION_LIST);
        let load_triggers = self.method_supported(methods::TRIGGER_LIST);
        let loading = load_sessions || load_triggers;
        let mut modal = SubsessionsModalState::new(&self.subsessions, profiles, loading);
        modal.fork_supported = !self.read_only
            && self.subsession.is_none()
            && self.method_supported(methods::SESSION_FORK);
        self.seed_inspector_tasks(&mut modal);
        self.modals.push(Modal::Subsessions(modal));
        let mut effects = self.reset_file_search();
        if load_sessions {
            effects.push(Effect::LoadSubsessions {
                parent_session_id: self.session_id.clone(),
            });
        }
        if load_triggers {
            effects.push(Effect::LoadTriggers {
                session_id: self.session_id.clone(),
                query: None,
            });
        }
        effects
    }

    /// Apply a `session/list` result scoped to `parent_session_id`.
    pub(crate) fn apply_subsessions_outcome(
        &mut self,
        parent_session_id: &str,
        result: Result<SessionListResult, ClientError>,
    ) {
        if parent_session_id != self.session_id {
            return;
        }
        match result {
            Ok(list) => {
                let pending_snapshot = self.child_pending_approvals.clone();
                let count_for = |child_id: &str| {
                    pending_snapshot
                        .values()
                        .filter(|interaction| interaction.session_id.as_deref() == Some(child_id))
                        .count()
                };
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.merge_sessions(&list.sessions, &self.subsessions, &count_for);
                    }
                }
            }
            Err(error) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Subsessions(state) = modal {
                        state.loading = false;
                        state.error = Some(error.to_string());
                    }
                }
                self.report_error("list subsessions", &error);
            }
        }
    }

    /// Apply a `trigger/list` response to the unified trigger cache and any
    /// open subsession inspector modal.
    pub(crate) fn apply_triggers_outcome(
        &mut self,
        session_id: &str,
        query: Option<&str>,
        result: Result<TriggerListResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        self.triggers.apply_result(query, result);
        self.sync_mention_selection();
        let profiles = self.triggers.items_of_kind(TriggerKind::Profile);
        let session_list_supported = self.method_supported(methods::SESSION_LIST);
        for modal in self.modals.iter_mut() {
            if let Modal::Subsessions(state) = modal {
                state.set_profiles(profiles.clone());
                if !session_list_supported {
                    state.loading = false;
                }
            }
        }
    }

    /// True when the unified `@` popup should stay visible.
    pub fn mention_popup_open(&self) -> bool {
        self.file_search.is_open()
    }

    /// Synchronize both file search and server-supplied `trigger/list` groups.
    ///
    /// At most one completion palette owns the composer at a time: an active
    /// `@` mention token suspends slash-command argument completion, and an
    /// open modal resets both.
    pub(crate) fn sync_mentions(&mut self) -> Vec<Effect> {
        let mut effects = self.sync_file_search();
        if self.file_search.is_open() {
            self.command_completion.reset();
            if self.method_supported(methods::TRIGGER_LIST) {
                let query = self.file_search.query().to_string();
                if self.triggers.sync_query(&query) {
                    effects.push(Effect::LoadTriggers {
                        session_id: self.session_id.clone(),
                        query: (!query.is_empty()).then_some(query),
                    });
                }
            }
            return effects;
        }
        self.triggers.reset();
        if !self.modals.is_empty() {
            self.command_completion.reset();
            return effects;
        }
        if let Some(ctx) =
            crate::command_complete::parse_command_completion_from_composer(&self.composer)
        {
            let is_mode_cmd = self.commands.iter().any(|entry| {
                matches!(
                    entry.action,
                    Some(loom_app_client::CommandAction {
                        kind: loom_app_client::CommandActionKind::PickPermissionMode,
                        ..
                    })
                ) && (entry.name.eq_ignore_ascii_case(&ctx.command)
                    || entry
                        .aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&ctx.command)))
            });
            if is_mode_cmd {
                let items =
                    super::permission_modes::mode_completion_items(&self.capabilities, &ctx.prefix);
                self.command_completion
                    .apply_local(&ctx.command, &ctx.prefix, items);
                return effects;
            }
        }
        let complete_supported = self.method_supported(methods::COMMAND_COMPLETE);
        if let Some((command, prefix)) = self.command_completion.sync_composer(
            &self.composer,
            &self.commands,
            complete_supported,
        ) {
            effects.push(Effect::CompleteCommand {
                session_id: self.session_id.clone(),
                command,
                prefix,
            });
        }
        effects
    }

    /// Total selectable entries in the unified `@` completion popup.
    pub(crate) fn unified_mention_count(&self) -> usize {
        let (_, total) = self
            .triggers
            .flattened(self.file_search.query(), self.file_search.matches());
        total
    }

    /// Keep trigger and file-search selection indices aligned with the unified
    /// `@` popup item list after navigation or async result updates.
    pub(crate) fn sync_mention_selection(&mut self) {
        let total = self.unified_mention_count();
        self.triggers.clamp_selection(total);
        let file_count = self.file_search.matches().len();
        let trigger_count = total.saturating_sub(file_count);
        let selected = self.triggers.selected_index();
        let file_selected = selected.saturating_sub(trigger_count);
        self.file_search.set_selected(file_selected);
    }

    /// Accept the selected item in the unified `@` popup (typed `Atom::Mention`
    /// for triggers, plain `@path ` text for files).
    pub(crate) fn accept_unified_mention(&mut self) -> Vec<Effect> {
        let Some(token) = self.file_search.token().cloned() else {
            return Vec::new();
        };
        let entry = self
            .triggers
            .selected_entry(self.file_search.query(), self.file_search.matches())
            .or_else(|| {
                self.file_search
                    .selected_match()
                    .cloned()
                    .map(MentionEntry::File)
            });
        let Some(entry) = entry else {
            return Vec::new();
        };
        match entry {
            MentionEntry::Trigger(item) => {
                self.composer.replace_range_with_mention(
                    token.start,
                    token.end,
                    MentionAtom {
                        kind: item.kind,
                        id: item.id,
                        label: item.label,
                        insert_text: item.insert_text,
                    },
                );
            }
            MentionEntry::File(found) => {
                let mention = self.file_search.format_completion(&found.path);
                self.composer
                    .replace_range(token.start, token.end, &mention);
            }
        }
        self.vim.note_non_vim_edit(self.composer.editor_mut());
        let effects = self.reset_file_search();
        self.triggers.reset();
        self.sync_palette();
        effects
    }

    /// Inspect composer contents for DM routing before sending to the parent.
    ///
    /// Returns `Some(effects)` when submission was handled (either routed as a
    /// DM or rejected with a disambiguation/empty-message notice), or `None`
    /// to continue with normal parent submission.
    pub(crate) fn try_route_dm_submit(&mut self, follow_up: bool) -> Option<Vec<Effect>> {
        match resolve_dm_route(self.composer.atoms(), &self.subsessions) {
            DmRoute::None => None,
            DmRoute::Ambiguous { name, suggestions } => {
                let message = format!(
                    "ambiguous mention '@{name}:'; disambiguate with {}",
                    suggestions.join(" or ")
                );
                self.status_hint = Some(message.clone());
                self.transcript.push_notice(message, NoticeLevel::Warning);
                Some(Vec::new())
            }
            DmRoute::Target {
                session_id,
                label,
                message,
            } => {
                if message.is_empty() && self.attachments.is_empty() {
                    let notice = format!("enter a message for @{label}");
                    self.status_hint = Some(notice);
                    return Some(Vec::new());
                }
                let mut content = Vec::new();
                if !message.is_empty() {
                    content.push(PromptContent::Text { text: message });
                }
                let saved_atoms = self.composer.atoms().to_vec();
                let saved_attachments: Vec<_> = self.attachments.drain(..).collect();
                for chip in &saved_attachments {
                    content.push(PromptContent::Attachment {
                        attachment: chip.attachment.clone(),
                    });
                }
                let behavior = self.streaming_behavior(follow_up, true);
                self.composer.push_history_atoms(saved_atoms.clone());
                let prompt_id = self.allocate_prompt_id();
                self.pending_prompts.insert(
                    prompt_id,
                    PendingPrompt {
                        session_id: self.session_id.clone(),
                        draft: Some(PendingPromptDraft {
                            atoms: saved_atoms,
                            attachments: saved_attachments,
                        }),
                    },
                );
                self.composer.set_text("");
                self.vim.after_submit();
                self.palette.reset();
                let mut effects = self.reset_file_search();
                self.triggers.reset();
                self.command_completion.reset();
                effects.push(Effect::PromptTarget {
                    prompt_id,
                    session_id,
                    content,
                    behavior,
                });
                Some(effects)
            }
        }
    }

    /// Re-seed child pending approvals from an authoritative snapshot.
    pub(crate) fn seed_child_approvals_from_snapshot(
        &mut self,
        interactions: &[PendingInteraction],
    ) {
        self.child_pending_approvals.clear();
        let mut own = Vec::new();
        for interaction in interactions {
            if is_child_interaction(&self.session_id, interaction) {
                self.child_pending_approvals
                    .insert(interaction.id.clone(), interaction.clone());
            } else {
                own.push(interaction.clone());
            }
        }
        let counts: std::collections::BTreeMap<String, usize> = self
            .child_pending_approvals
            .values()
            .filter_map(|interaction| interaction.session_id.clone())
            .fold(std::collections::BTreeMap::new(), |mut acc, id| {
                *acc.entry(id).or_insert(0) += 1;
                acc
            });
        for desc in &mut self.subsessions {
            desc.pending_approvals = desc
                .pending_approvals
                .max(counts.get(&desc.child_session_id).copied().unwrap_or(0));
        }
        self.seed_interaction_queue(&own);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{SessionInfo, Snapshot, SubsessionPhase};

    fn empty_state(session_id: &str) -> AppState {
        AppState::from_snapshot(&Snapshot {
            session_id: session_id.to_string(),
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
        })
    }

    fn desc(child_id: &str, parent_id: &str, root_id: &str, depth: usize) -> SubsessionDescriptor {
        SubsessionDescriptor {
            child_session_id: child_id.to_string(),
            parent_session_id: parent_id.to_string(),
            root_session_id: Some(root_id.to_string()),
            label: child_id.to_string(),
            description: String::new(),
            state: SubsessionState::Running,
            pause_reason: None,
            phase: SubsessionPhase::Running,
            started_at_ms: Some(1_000),
            ended_at_ms: None,
            duration_ms: None,
            model: None,
            color: None,
            tool_use_id: None,
            pending_approvals: 0,
            interactive: true,
            depth: Some(depth),
            usage: None,
            last_activity_at_ms: None,
            current_activity: None,
            error: None,
        }
    }

    #[test]
    fn subsession_tree_isolation_uses_root_session_id_and_excludes_self() {
        let mut tab_a = empty_state("tab-a");
        let mut tab_b = empty_state("tab-b");
        let mut tab_c = empty_state("child-c");
        let child_c = desc("child-c", "tab-b", "tab-b", 1);
        let grandchild_d = desc("grand-d", "child-c", "tab-b", 2);

        for item in [child_c.clone(), grandchild_d] {
            tab_a.apply_subsession_updated(item.clone());
            tab_b.apply_subsession_updated(item);
        }
        assert!(tab_a.subsessions.is_empty());
        assert_eq!(tab_b.subsessions.len(), 2);

        tab_c.apply_subsession_updated(child_c);
        assert!(tab_c.subsessions.is_empty());
        assert!(tab_c.activity_started_at.is_some());
    }

    #[test]
    fn is_in_session_tree_rejects_contradictory_root_session_id() {
        let mut parent = empty_state("tab-b");
        let child = desc("child-c", "tab-b", "tab-b", 1);
        parent.apply_subsession_updated(child);
        assert_eq!(parent.subsessions.len(), 1);

        let contradictory = desc("grand-x", "child-c", "other-root", 2);
        assert!(!parent.is_in_session_tree(&contradictory));
        parent.apply_subsession_updated(contradictory);
        assert_eq!(parent.subsessions.len(), 1);
    }

    #[test]
    fn opened_read_only_persists_across_subsession_and_snapshot_updates() {
        let snap = Snapshot {
            session_id: "child-ro".to_string(),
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
        };
        let mut state = empty_state("parent");
        let _ = state.apply_opened(super::super::effects::OpenedSession {
            session_id: "child-ro".to_string(),
            snapshot: Box::new(snap.clone()),
            commands: Vec::new(),
            command_diagnostics: Vec::new(),
            models: Vec::new(),
            capabilities: Default::default(),
            read_only: true,
        });
        assert!(state.opened_read_only);
        assert!(state.read_only);

        // An interactive running SubsessionUpdated must not clear opened_read_only.
        state.apply_subsession_updated(desc("child-ro", "parent", "parent", 1));
        assert!(state.opened_read_only);
        assert!(state.read_only);

        // Same-session refresh, resync, and reload preserve opened_read_only.
        let mut newer = snap.clone();
        newer.seq = 2;
        state.apply_refreshed(&newer);
        assert!(state.read_only);
        let _ = state.apply_resync(&newer);
        assert!(state.read_only);
        let _ = state.apply_reloaded(&newer);
        assert!(state.read_only);

        // Opening interactively clears opened_read_only.
        let _ = state.apply_opened(super::super::effects::OpenedSession {
            session_id: "child-ro".to_string(),
            snapshot: Box::new(newer),
            commands: Vec::new(),
            command_diagnostics: Vec::new(),
            models: Vec::new(),
            capabilities: Default::default(),
            read_only: false,
        });
        assert!(!state.opened_read_only);
        assert!(!state.read_only);
    }
}
