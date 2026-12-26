//! Pure state transitions: terminal input, session events, client events, and
//! RPC outcomes.

use loom_app_client::{
    ActiveTurn, ClientError, ClientEvent, CommandOutputAction, ContextUsage, ExtensionListResult,
    PendingInteractions, PromptContent, SessionCursor, SessionEvent, SessionEventParams,
    SessionStatus, Snapshot, StreamingBehavior, methods,
};
use loom_protocol::SessionListEntry;

use crate::input::TermInput;
use crate::notify::{FocusState, NotificationTrigger};
use crate::transcript::NoticeLevel;

use super::effects::{Activity, AttachmentChip, Effect, OpenedSession, RpcOutcome, SessionTarget};
use super::modals::{Modal, filter_models};
use super::state::{AppState, fork_choices_from_snapshot};

impl AppState {
    /// Apply one terminal input event.
    pub fn handle_term(&mut self, input: TermInput) -> Vec<Effect> {
        match input {
            TermInput::Resize { width, height } => {
                self.set_viewport(width as usize, height as usize);
                Vec::new()
            }
            TermInput::Paste(text) => self.handle_paste(&text),
            TermInput::Key(key) => self.handle_key(key),
            TermInput::Mouse(mouse) => self.handle_mouse(mouse),
            TermInput::FocusGained => {
                self.set_focus(FocusState::Focused);
                Vec::new()
            }
            TermInput::FocusLost => {
                self.set_focus(FocusState::Unfocused);
                // Pending approvals/questions that arrived while focused must
                // still notify when the user leaves the terminal.
                self.notify_pending_interactions();
                self.notify_pending_extension_ui();
                Vec::new()
            }
        }
    }

    /// Apply one session event notification.
    ///
    /// Events for another session id are ignored. Duplicate durable sequence
    /// numbers covered by the cursor are dropped; transient events apply to
    /// live state without advancing the durable cursor. A sequence gap or log
    /// epoch change requests an authoritative snapshot instead of applying the
    /// out-of-order event.
    pub fn handle_session_event(&mut self, params: &SessionEventParams) -> Vec<Effect> {
        if params.session_id != self.session_id {
            return Vec::new();
        }
        if let Some(cursor) = self.cursor.as_mut() {
            let advance = cursor.advance(params);
            if advance.needs_snapshot() {
                self.pending_resync = true;
                return vec![Effect::ReloadTranscript];
            }
            match advance {
                loom_app_client::CursorAdvance::Ignored
                | loom_app_client::CursorAdvance::Duplicate => return Vec::new(),
                loom_app_client::CursorAdvance::Advanced
                | loom_app_client::CursorAdvance::Transient => {}
                _ => {}
            }
        }
        let event = &params.event;
        let transcript_changed = self.transcript.apply_event(event);
        let mut search_effects = if transcript_changed && self.search.is_active() {
            self.search_refresh_preserving()
        } else {
            Vec::new()
        };
        match event {
            SessionEvent::AgentStart => {
                self.running = true;
                self.status = SessionStatus::Running;
                self.activity = Activity::Working;
                self.agent_run = self.agent_run.wrapping_add(1);
            }
            SessionEvent::AgentEnd { reason } => {
                self.running = false;
                if self.status != SessionStatus::Killed {
                    self.status = SessionStatus::Idle;
                }
                self.activity = Activity::Idle;
                self.active_turn = None;
                let run = self.agent_run;
                let trigger = NotificationTrigger::AgentEnd {
                    run,
                    reason: reason.clone(),
                };
                self.queue_notification_trigger(&trigger);
                search_effects.push(Effect::RefreshSnapshot);
                return search_effects;
            }
            SessionEvent::StateChanged { info } => {
                self.info = info.clone();
                self.context = info.context.clone();
            }
            SessionEvent::TurnStart { turn_id, index } => {
                self.active_turn = Some(ActiveTurn {
                    turn_id: turn_id.clone(),
                    index: *index,
                });
                if self.running && !matches!(self.activity, Activity::Compacting) {
                    self.activity = Activity::Working;
                }
            }
            SessionEvent::TurnEnd { context, .. } => {
                if let Some(context) = context {
                    self.set_context(Some(context.clone()));
                }
                self.active_turn = None;
                if self.running && matches!(self.activity, Activity::Retrying { .. }) {
                    self.activity = Activity::Working;
                }
            }
            SessionEvent::MessageEnd {
                context: Some(context),
                ..
            } => {
                self.set_context(Some(context.clone()));
            }
            SessionEvent::CompactionStart { .. } => {
                self.activity = Activity::Compacting;
            }
            SessionEvent::CompactionEnd { context, .. } => {
                self.set_context(context.clone());
                self.activity = if self.running {
                    Activity::Working
                } else {
                    Activity::Idle
                };
            }
            SessionEvent::RetryStart {
                attempt, delay_ms, ..
            } => {
                self.activity = Activity::Retrying {
                    attempt: *attempt,
                    delay_ms: *delay_ms,
                };
            }
            SessionEvent::RetryEnd { .. } => {
                self.activity = if self.running {
                    Activity::Working
                } else {
                    Activity::Idle
                };
            }
            SessionEvent::InteractionPending { interaction } => {
                self.pending.apply(event);
                if super::subsessions::is_child_interaction(&self.session_id, interaction) {
                    self.record_child_pending_approval(interaction);
                    let trigger = NotificationTrigger::Interaction {
                        id: interaction.id.clone(),
                        kind: interaction.kind.clone(),
                    };
                    self.queue_notification_trigger(&trigger);
                    return search_effects;
                }
                self.ensure_interaction_modal(interaction);
                let trigger = NotificationTrigger::Interaction {
                    id: interaction.id.clone(),
                    kind: interaction.kind.clone(),
                };
                self.queue_notification_trigger(&trigger);
                let mut effects = search_effects;
                effects.extend(self.file_search.reset());
                return effects;
            }
            SessionEvent::InteractionResolved { interaction_id, .. } => {
                self.pending.apply(event);
                self.remove_child_pending_approval(interaction_id);
                self.remove_interaction_from_ui(interaction_id);
            }
            SessionEvent::SubsessionUpdated { descriptor } => {
                self.apply_subsession_updated(descriptor.clone());
            }
            SessionEvent::BoardPosted { board_id, post } => {
                self.apply_board_posted_event(board_id, post);
            }
            SessionEvent::CommandsChanged => {
                if self.method_supported(methods::COMMAND_LIST) {
                    search_effects.push(Effect::RefreshCommands);
                }
            }
            SessionEvent::Error { error, .. } => {
                self.status_hint = Some(error.message.clone());
            }
            SessionEvent::ExtensionState {
                extension,
                key,
                revision,
                value,
                status,
            } => {
                self.apply_extension_state(
                    extension,
                    key,
                    *revision,
                    value.clone(),
                    status.clone(),
                );
            }
            SessionEvent::UiDescriptors {
                descriptors,
                render_descriptors,
            } => {
                self.apply_ui_descriptor_event(descriptors, render_descriptors);
            }
            SessionEvent::ThemesChanged { themes } => {
                self.set_themes(themes.clone());
            }
            SessionEvent::UiPromptStateChanged { active_count, .. } => {
                self.pending_ui_prompt_count = *active_count;
            }
            _ => {}
        }
        search_effects
    }

    /// Apply one event from the app client's event stream.
    pub fn handle_client_event(&mut self, event: ClientEvent) -> Vec<Effect> {
        match event {
            ClientEvent::Session(params) => self.handle_session_event(&params),
            ClientEvent::ProtocolError(error) => {
                self.transcript
                    .push_error(format!("protocol error: {}", error.message));
                Vec::new()
            }
            ClientEvent::ExtensionUiShow(params) => self.apply_extension_ui_show(params),
            ClientEvent::ExtensionUiUpdate(params) => self.apply_extension_ui_update(params),
            ClientEvent::ExtensionUiClose(params) => {
                self.apply_extension_ui_close(params);
                Vec::new()
            }
            ClientEvent::Notification { .. } => Vec::new(),
            ClientEvent::Disconnected(detail) => {
                let message = match detail {
                    Some(detail) => format!("disconnected: {detail}"),
                    None => "disconnected".to_string(),
                };
                self.transcript.push_error(message.clone());
                self.status_hint = Some(message);
                self.clear_ui_descriptors();
                Vec::new()
            }
        }
    }

    /// Apply the result of an executed effect.
    pub fn apply_rpc(&mut self, outcome: RpcOutcome) -> Vec<Effect> {
        match outcome {
            RpcOutcome::Opened(Ok(opened)) => {
                let mut effects = self.apply_opened(opened);
                effects.extend(self.file_search.reset());
                effects
            }
            RpcOutcome::Opened(Err(error)) => {
                self.report_error("open session", &error);
                Vec::new()
            }
            RpcOutcome::Reloaded(Ok(result)) => {
                // A stale reload from a session the user already switched away
                // from must not replace the current transcript.
                if result.snapshot.session_id == self.session_id {
                    if self.pending_resync {
                        self.pending_resync = false;
                        return self.apply_resync(&result.snapshot);
                    }
                    let mut effects = self.apply_reloaded(&result.snapshot);
                    effects.extend(self.file_search.reset());
                    return effects;
                }
                Vec::new()
            }
            RpcOutcome::Reloaded(Err(error)) => {
                self.pending_resync = false;
                self.report_error("reload session", &error);
                Vec::new()
            }
            RpcOutcome::Refreshed(Ok(result)) => {
                let snapshot = &result.snapshot;
                if snapshot.session_id == self.session_id {
                    self.info = snapshot.info.clone();
                    self.usage = snapshot.usage.clone();
                    self.context = snapshot.info.context.clone();
                    self.active_work = snapshot.active_work;
                    self.status = snapshot.status;
                    self.pause_reason = snapshot.pause_reason.clone();
                    self.subsession = snapshot.subsession.clone();
                    self.subsessions = snapshot.subsessions.clone();
                    self.read_only = super::subsessions::compute_read_only(
                        snapshot.status,
                        snapshot.subsession.as_ref(),
                        self.read_only,
                    );
                    self.set_extension_states(&snapshot.extension_states);
                    self.set_ui_descriptors(
                        &snapshot.ui_descriptors,
                        &snapshot.ui_render_descriptors,
                    );
                    self.set_themes(snapshot.themes.clone());
                    let item_renderers = self.transcript.item_renderers().clone();
                    self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
                    // Metadata-only refresh keeps the local transcript and
                    // pending interactions; advancing the durable cursor to
                    // snapshot.seq here would drop still-arriving events as
                    // duplicates and skip them on reconnect.
                }
                Vec::new()
            }
            RpcOutcome::Refreshed(Err(error)) => {
                self.report_error("refresh snapshot", &error);
                Vec::new()
            }
            RpcOutcome::Commands { session_id, result } => {
                if session_id == self.session_id {
                    match result {
                        Ok(list) => self.set_commands(list.commands),
                        Err(error) => self.report_error("list commands", &error),
                    }
                }
                Vec::new()
            }
            RpcOutcome::History {
                session_id,
                before_entry_id,
                result,
            } => self.apply_history_outcome(&session_id, before_entry_id, result),
            RpcOutcome::ChildSessionHistory { session_id, result } => {
                self.apply_child_history_outcome(&session_id, result);
                Vec::new()
            }
            RpcOutcome::Prompt(Ok(_)) => Vec::new(),
            RpcOutcome::Prompt(Err(error)) => {
                self.report_error("prompt", &error);
                Vec::new()
            }
            RpcOutcome::Sessions(Ok(result)) => {
                self.apply_sessions(result.sessions);
                Vec::new()
            }
            RpcOutcome::Sessions(Err(error)) => {
                self.report_error("list sessions", &error);
                Vec::new()
            }
            RpcOutcome::Subsessions {
                parent_session_id,
                result,
            } => {
                self.apply_subsessions_outcome(&parent_session_id, result);
                Vec::new()
            }
            RpcOutcome::Triggers {
                session_id,
                query,
                result,
            } => {
                self.apply_triggers_outcome(&session_id, query.as_deref(), result);
                Vec::new()
            }
            RpcOutcome::CommandCompletions {
                session_id,
                command,
                prefix,
                result,
            } => {
                if session_id == self.session_id {
                    self.command_completion
                        .apply_result(&command, &prefix, result);
                }
                Vec::new()
            }
            RpcOutcome::BoardList(result) => self.apply_board_list_outcome(result),
            RpcOutcome::BoardRead(result) => {
                self.apply_board_read_outcome(result);
                Vec::new()
            }
            RpcOutcome::BoardPosted(result) => {
                self.apply_board_post_outcome(result);
                Vec::new()
            }
            RpcOutcome::BoardMarkedRead { board_id, result } => {
                self.apply_board_mark_read_outcome(&board_id, result);
                Vec::new()
            }
            RpcOutcome::ArtifactList(result) => self.apply_artifact_list_outcome(result),
            RpcOutcome::ArtifactPreview {
                artifact_id,
                result,
            } => {
                self.apply_artifact_preview_outcome(&artifact_id, result);
                Vec::new()
            }
            RpcOutcome::Models(Ok(result)) => {
                self.apply_models(result.models);
                Vec::new()
            }
            RpcOutcome::Models(Err(error)) => {
                self.report_error("list models", &error);
                Vec::new()
            }
            RpcOutcome::Mutation { label, result } => {
                match result {
                    Ok(()) => {
                        // Keep an open session picker in sync after a rename.
                        if label == "rename"
                            && self
                                .modals
                                .iter()
                                .any(|modal| matches!(modal, Modal::SessionPicker { .. }))
                        {
                            return vec![Effect::LoadSessions];
                        }
                    }
                    Err(error) => self.report_error(label, &error),
                }
                Vec::new()
            }
            RpcOutcome::Fork(Ok(_)) => {
                self.modals.retain(|modal| {
                    !matches!(modal, Modal::ForkPicker { .. } | Modal::TreePicker { .. })
                });
                vec![Effect::ReloadTranscript]
            }
            RpcOutcome::Fork(Err(error)) => {
                self.report_error("fork", &error);
                Vec::new()
            }
            RpcOutcome::Tree { session_id, result } => self.apply_tree_outcome(session_id, result),
            RpcOutcome::SwitchLeaf { session_id, result } => {
                self.apply_switch_leaf_outcome(session_id, result)
            }
            RpcOutcome::Deleted { session_id, result } => match result {
                Ok(_) => {
                    if session_id == self.session_id {
                        vec![Effect::OpenSession {
                            target: SessionTarget::New { model: None },
                        }]
                    } else if self
                        .modals
                        .iter()
                        .any(|modal| matches!(modal, Modal::SessionPicker { .. }))
                    {
                        vec![Effect::LoadSessions]
                    } else {
                        Vec::new()
                    }
                }
                Err(error) => {
                    self.report_error("delete session", &error);
                    Vec::new()
                }
            },
            RpcOutcome::Resolved {
                interaction_id,
                result,
            } => match result {
                Ok(_) => Vec::new(),
                Err(error) => {
                    self.report_error("resolve interaction", &error);
                    let interaction = self.pending.get(&interaction_id).cloned();
                    if let Some(interaction) = interaction {
                        self.requeue_interaction_front(&interaction);
                    }
                    Vec::new()
                }
            },
            RpcOutcome::ExtensionUiResolved { result, .. } => match result {
                Ok(_) => Vec::new(),
                Err(error) => {
                    self.report_error("resolve extension UI", &error);
                    Vec::new()
                }
            },
            RpcOutcome::CommandRun { name, result } => {
                match result {
                    Ok(outcome) => {
                        if outcome.output_action == CommandOutputAction::SubmitToModel {
                            if !outcome.output.trim().is_empty() {
                                let behavior = if self.running {
                                    StreamingBehavior::Steer
                                } else {
                                    StreamingBehavior::FollowUp
                                };
                                return vec![Effect::Prompt {
                                    content: vec![PromptContent::Text {
                                        text: outcome.output,
                                    }],
                                    behavior,
                                }];
                            }
                            return Vec::new();
                        }
                        let text = if outcome.output.is_empty() {
                            "command completed".to_string()
                        } else {
                            outcome.output
                        };
                        self.transcript.push_notice(text, NoticeLevel::Dim);
                        // Server commands may mutate session metadata (permission
                        // mode, extensions); refresh both the
                        // snapshot and command list so the header, palette, and
                        // dispatch table stay current.
                        let mut effects = vec![Effect::RefreshSnapshot];
                        if self.method_supported(methods::COMMAND_LIST) {
                            effects.push(Effect::RefreshCommands);
                        }
                        return effects;
                    }
                    Err(error) => {
                        self.report_error(&format!("/{name}"), &error);
                    }
                }
                Vec::new()
            }
            RpcOutcome::Extensions(result) => {
                match result {
                    Ok(list) => {
                        let body = extensions_report(&list);
                        self.modals.push(Modal::Info {
                            title: "Extensions".to_string(),
                            body,
                            scroll: 0,
                        });
                        return self.file_search.reset();
                    }
                    Err(error) => self.report_error("list extensions", &error),
                }
                Vec::new()
            }
            RpcOutcome::ExtensionsReloaded(result) => {
                match result {
                    Ok(reloaded) => {
                        let text = if reloaded.reloaded {
                            "extensions reloaded"
                        } else {
                            "extensions unchanged"
                        };
                        self.transcript.push_notice(text, NoticeLevel::Dim);
                        if reloaded.reloaded && self.method_supported(methods::COMMAND_LIST) {
                            return vec![Effect::RefreshCommands];
                        }
                    }
                    Err(error) => self.report_error("reload extensions", &error),
                }
                Vec::new()
            }
            RpcOutcome::Attachment { name, result } => {
                match result {
                    Ok(commit) => self.attachments.push(AttachmentChip {
                        attachment: commit.attachment_ref,
                        name,
                    }),
                    Err(error) => {
                        self.report_error(&format!("attach {name}"), &error);
                    }
                }
                Vec::new()
            }
            RpcOutcome::FileSearch {
                search_id,
                query,
                result,
            } => {
                self.file_search.apply_result(&search_id, &query, result);
                Vec::new()
            }
            RpcOutcome::FileSearchCancelled { .. } => Vec::new(),
            RpcOutcome::Error { context, error } => {
                self.report_error(context, &error);
                Vec::new()
            }
        }
    }

    fn handle_paste(&mut self, text: &str) -> Vec<Effect> {
        self.quit_armed = false;
        self.status_hint = None;
        if let Some(modal) = self.modals.top_mut() {
            modal.handle_paste(text);
            return Vec::new();
        }
        if self.search.is_active() {
            return self.search_push_str(text);
        }
        self.vim.prepare_paste(self.composer.editor_mut());
        self.composer.insert_str(text);
        self.vim.note_paste(self.composer.editor_mut(), text);
        self.sync_palette();
        self.sync_mentions()
    }

    fn set_context(&mut self, context: Option<ContextUsage>) {
        self.context = context.clone();
        self.info.context = context;
    }

    fn apply_opened(&mut self, opened: OpenedSession) -> Vec<Effect> {
        let snapshot = &opened.snapshot;
        let outgoing_session = self.session_id.clone();
        let effects = self.cancel_pending_extension_ui(&outgoing_session);
        self.session_id = opened.session_id;
        self.hydrate_ui_descriptor_maps(snapshot);
        self.set_themes(snapshot.themes.clone());
        let renderers = self.transcript.tool_renderers().clone();
        let item_renderers = self.transcript.item_renderers().clone();
        self.transcript = crate::transcript::Transcript::from_snapshot_with_render_descriptors(
            snapshot,
            self.ui_render_descriptors.clone(),
        )
        .with_tool_renderers(renderers)
        .with_item_renderers(item_renderers);
        self.side_panel = None;
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.set_extension_states(&snapshot.extension_states);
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
        self.pending = PendingInteractions::from_snapshot(snapshot);
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
        self.status = snapshot.status;
        self.pause_reason = snapshot.pause_reason.clone();
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            false,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.activity = if self.running {
            Activity::Working
        } else {
            Activity::Idle
        };
        self.modals.clear();
        self.interaction_queue.clear();
        self.pending_resync = false;
        self.attachments.clear();
        self.composer.set_text("");
        self.vim.after_submit();
        self.palette.reset();
        self.triggers.reset();
        self.command_completion.reset();
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.notification_policy.clear_dedupe();
        self.notification_queue.clear();
        self.agent_run = 0;
        self.capabilities = opened.capabilities;
        self.set_commands(opened.commands);
        self.set_models(opened.models);
        self.seed_child_approvals_from_snapshot(&snapshot.pending_interactions);
        self.notify_pending_interactions();
        effects
    }

    /// Adopt an authoritative snapshot after a sequence gap or log epoch
    /// change while preserving local client UI state (composer draft & cursor,
    /// scrolled-up transcript offset, active search/palette, and any still-
    /// pending active interaction modal).
    pub(crate) fn apply_resync(&mut self, snapshot: &Snapshot) -> Vec<Effect> {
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
        let renderers = self.transcript.tool_renderers().clone();
        let item_renderers = self.transcript.item_renderers().clone();
        self.transcript = crate::transcript::Transcript::from_snapshot_with_render_descriptors(
            snapshot,
            self.ui_render_descriptors.clone(),
        )
        .with_tool_renderers(renderers)
        .with_item_renderers(item_renderers);
        if let Some((top, width, height, unseen)) = saved_scroll {
            self.transcript
                .restore_scroll_offset(top, width, height, unseen);
        }
        if !same_session {
            self.side_panel = None;
            self.search.reset();
            self.search_resume = None;
            self.clear_selection();
            self.modals.clear();
            self.interaction_queue.clear();
            self.palette.reset();
            effects.extend(self.file_search.reset());
        } else if had_active_search {
            effects.extend(self.search_refresh_preserving());
        }
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.set_extension_states(&snapshot.extension_states);
        match self.cursor.as_mut() {
            Some(cursor) if cursor.session_id == snapshot.session_id => {
                cursor.adopt_snapshot(snapshot);
            }
            _ => self.cursor = Some(SessionCursor::from_snapshot(snapshot)),
        }
        self.history_cursor = snapshot.history_cursor.clone();
        self.history_loading = false;
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
        self.status = snapshot.status;
        self.pause_reason = snapshot.pause_reason.clone();
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            same_session && self.read_only,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.activity = if self.running {
            Activity::Working
        } else {
            Activity::Idle
        };
        self.reconcile_interaction_queue(snapshot);
        self.notify_pending_interactions();
        if self.method_supported(methods::COMMAND_LIST) {
            effects.push(Effect::RefreshCommands);
        }
        effects
    }

    pub(crate) fn apply_reloaded(&mut self, snapshot: &Snapshot) -> Vec<Effect> {
        let outgoing_session = self.session_id.clone();
        let mut effects = self.cancel_pending_extension_ui(&outgoing_session);
        self.session_id = snapshot.session_id.clone();
        self.hydrate_ui_descriptor_maps(snapshot);
        self.set_themes(snapshot.themes.clone());
        let renderers = self.transcript.tool_renderers().clone();
        let item_renderers = self.transcript.item_renderers().clone();
        self.transcript = crate::transcript::Transcript::from_snapshot_with_render_descriptors(
            snapshot,
            self.ui_render_descriptors.clone(),
        )
        .with_tool_renderers(renderers)
        .with_item_renderers(item_renderers);
        self.side_panel = None;
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.set_extension_states(&snapshot.extension_states);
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
        self.pending = PendingInteractions::from_snapshot(snapshot);
        let item_renderers = self.transcript.item_renderers().clone();
        self.fork_choices = fork_choices_from_snapshot(snapshot, &item_renderers);
        self.status = snapshot.status;
        self.pause_reason = snapshot.pause_reason.clone();
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            self.read_only,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.activity = if self.running {
            Activity::Working
        } else {
            Activity::Idle
        };
        self.modals.clear();
        self.interaction_queue.clear();
        self.pending_resync = false;
        self.seed_child_approvals_from_snapshot(&snapshot.pending_interactions);
        self.notify_pending_interactions();
        if self.method_supported(methods::COMMAND_LIST) {
            effects.push(Effect::RefreshCommands);
        }
        effects
    }

    fn apply_sessions(&mut self, sessions: Vec<SessionListEntry>) {
        for modal in self.modals.iter_mut() {
            if let Modal::SessionPicker {
                entries, selected, ..
            } = modal
            {
                *entries = sessions.clone();
                *selected = 0;
            }
        }
    }

    fn apply_models(&mut self, models: Vec<loom_app_client::ModelSummary>) {
        for modal in self.modals.iter_mut() {
            if let Modal::ModelPicker {
                models: picker_models,
                selected,
                filter,
                ..
            } = modal
            {
                let old_id = filter_models(picker_models, &filter.expanded_text())
                    .get(*selected)
                    .map(|model| model.id.clone());
                *picker_models = models.clone();
                let filtered = filter_models(picker_models, &filter.expanded_text());
                *selected = old_id
                    .and_then(|id| filtered.iter().position(|model| model.id == id))
                    .unwrap_or(0);
            }
        }
        self.models = models;
    }

    pub(crate) fn report_error(&mut self, context: &str, error: &ClientError) {
        let message = format!("{context}: {error}");
        self.transcript.push_error(message.clone());
        if error.is_disconnected() {
            self.status_hint = Some(message);
        }
    }
}

fn extensions_report(list: &ExtensionListResult) -> String {
    let mut lines = vec![format!("generation: {}", list.generation)];
    if list.extensions.is_empty() {
        lines.push("no extensions loaded".to_string());
    }
    for extension in &list.extensions {
        let mut header = extension.name.clone();
        if !extension.version.is_empty() {
            header.push_str(&format!(" {}", extension.version));
        }
        if let Some(api_version) = &extension.api_version {
            header.push_str(&format!(" (api v{api_version})"));
        }
        if let Some(source) = &extension.source {
            header.push_str(&format!(" — {source}"));
        }
        lines.push(header);
        if !extension.capabilities.is_empty() {
            lines.push(format!(
                "  capabilities: {}",
                extension.capabilities.join(", ")
            ));
        }
        for error in &extension.errors {
            lines.push(format!("  error: {error}"));
        }
    }
    lines.join("\n")
}
