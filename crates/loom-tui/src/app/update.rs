//! Pure state transitions: terminal input, session events, client events, and
//! RPC outcomes.

use loom_app_client::{
    ActiveTurn, ClientError, ClientEvent, ContextUsage, PendingInteractions, SessionCursor,
    SessionEvent, SessionEventParams, SessionStatus, Snapshot, methods,
};
use loom_protocol::SessionListEntry;

use crate::input::TermInput;
use crate::notify::{FocusState, NotificationTrigger};
use crate::transcript::NoticeLevel;

use super::effects::{Activity, AttachmentChip, Effect, OpenedSession, RpcOutcome, SessionTarget};
use super::modals::{Modal, filter_models, model_matches_current};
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
    /// out-of-order event; further gaps while that snapshot is outstanding
    /// request nothing more.
    pub fn handle_session_event(&mut self, params: &SessionEventParams) -> Vec<Effect> {
        if params.session_id != self.session_id {
            return Vec::new();
        }
        if let Some(cursor) = self.cursor.as_mut() {
            let advance = cursor.advance(params);
            if advance.needs_snapshot() {
                return self.request_resync();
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
                self.resumable = false;
                self.persistent_alert = None;
                self.set_activity(Activity::Working);
                self.record_turn_generation_start(std::time::Instant::now());
                self.agent_run = self.agent_run.wrapping_add(1);
            }
            SessionEvent::AgentEnd { reason } => {
                self.running = false;
                if self.status != SessionStatus::Killed {
                    self.status = SessionStatus::Idle;
                }
                self.set_activity(Activity::Idle);
                self.finish_turn_generation();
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
                self.refresh_welcome();
            }
            SessionEvent::TurnStart { turn_id, index } => {
                self.active_turn = Some(ActiveTurn {
                    turn_id: turn_id.clone(),
                    index: *index,
                });
                self.record_turn_generation_start(std::time::Instant::now());
                if self.running && !matches!(self.activity, Activity::Compacting) {
                    self.set_activity(Activity::Working);
                }
            }
            SessionEvent::TurnEnd { context, .. } => {
                if let Some(context) = context {
                    self.set_context(Some(context.clone()));
                }
                self.active_turn = None;
                if self.running && matches!(self.activity, Activity::Retrying { .. }) {
                    self.set_activity(Activity::Working);
                }
            }
            SessionEvent::MessageDelta { delta, .. } => {
                self.record_message_delta(delta, std::time::Instant::now());
            }
            SessionEvent::MessageEnd {
                context: Some(context),
                ..
            } => {
                self.set_context(Some(context.clone()));
            }
            SessionEvent::CompactionStart { .. } => {
                self.set_activity(Activity::Compacting);
            }
            SessionEvent::CompactionEnd { context, .. } => {
                if let Some(context) = context {
                    self.set_context(Some(context.clone()));
                }
                self.set_activity(if self.running {
                    Activity::Working
                } else {
                    Activity::Idle
                });
            }
            SessionEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
                status_code,
                ..
            } => {
                self.record_diagnostic(super::diagnostics_modal::diagnostic_from_loom_error(
                    "Model", reason,
                ));
                self.set_activity(Activity::Retrying {
                    attempt: *attempt,
                    delay_ms: *delay_ms,
                    started_at: std::time::Instant::now(),
                    status_code: *status_code,
                });
            }
            SessionEvent::RetryEnd { .. } => {
                self.set_activity(if self.running {
                    Activity::Working
                } else {
                    Activity::Idle
                });
            }
            SessionEvent::InteractionPending { interaction } => {
                self.pending.apply(event);
                if super::subsessions::is_child_interaction(&self.session_id, interaction) {
                    self.record_child_pending_approval(interaction);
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
            SessionEvent::TaskUpdated { task } => {
                self.apply_task_updated(task.clone());
            }
            SessionEvent::ActiveWorkUpdated { active_work } => {
                self.active_work = Some(*active_work);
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
                self.persistent_alert = Some(error.message.clone());
                self.record_diagnostic(super::diagnostics_modal::diagnostic_from_loom_error(
                    "Model", error,
                ));
            }
            SessionEvent::CacheMissDiagnostic { .. } => {
                if let Some(entry) = super::diagnostics_modal::cache_miss_diagnostic(event) {
                    self.record_diagnostic(entry);
                }
            }
            SessionEvent::Diagnostic { diagnostic } => {
                self.record_diagnostic(diagnostic.clone());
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
            SessionEvent::UiResources { ui_resources } => {
                self.set_ui_resources(ui_resources);
            }
            SessionEvent::ThemesChanged { themes } => {
                self.set_themes(themes.clone());
            }
            SessionEvent::UiPromptStateChanged { active_count, .. } => {
                self.pending_ui_prompt_count = *active_count;
            }
            SessionEvent::QueuedInputsUpdated { items } => {
                self.queued_inputs = items.clone();
            }
            _ => {}
        }
        search_effects
    }

    /// Request one authoritative snapshot for the current session unless one
    /// is already outstanding. Every gap event after the first (including
    /// events replayed from a runner buffer) would otherwise queue another
    /// load whose result re-applies the same state.
    pub fn request_resync(&mut self) -> Vec<Effect> {
        if self.pending_resync {
            return Vec::new();
        }
        self.pending_resync = true;
        vec![Effect::ResyncTranscript]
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
            ClientEvent::ExtensionUiResourceMessage(_) | ClientEvent::Notification { .. } => {
                Vec::new()
            }
            ClientEvent::Disconnected(detail) => {
                let message = match detail {
                    Some(detail) => format!("disconnected: {detail}"),
                    None => "disconnected".to_string(),
                };
                self.transcript.push_error(message.clone());
                self.persistent_alert = Some(message);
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
                    let mut effects = self.apply_reloaded(&result.snapshot);
                    effects.extend(self.file_search.reset());
                    return effects;
                }
                Vec::new()
            }
            RpcOutcome::Reloaded(Err(error)) => {
                self.report_error("reload session", &error);
                Vec::new()
            }
            RpcOutcome::Resynced { session_id, result } => {
                // A resync issued for a session the tab already left neither
                // applies nor releases the current session's outstanding one.
                if session_id != self.session_id {
                    return Vec::new();
                }
                self.pending_resync = false;
                match result {
                    Ok(result) if result.snapshot.session_id == self.session_id => {
                        self.apply_resync(&result.snapshot)
                    }
                    Ok(_) => Vec::new(),
                    Err(error) => {
                        self.report_error("resync session", &error);
                        Vec::new()
                    }
                }
            }
            RpcOutcome::Refreshed(Ok(result)) => {
                let snapshot = &result.snapshot;
                if snapshot.session_id == self.session_id {
                    self.info = snapshot.info.clone();
                    if let Some(out) = snapshot.usage.as_ref().map(|u| u.output_tokens) {
                        self.record_authoritative_output_tokens(out, std::time::Instant::now());
                    }
                    self.usage = snapshot.usage.clone();
                    self.context = snapshot.info.context.clone();
                    self.refresh_welcome();
                    self.active_work = snapshot.active_work;
                    self.tasks = snapshot.tasks.clone();
                    super::task_modal::sort_tasks(&mut self.tasks);
                    self.status = snapshot.status;
                    self.pause_reason = snapshot.pause_reason.clone();
                    self.resumable = snapshot.resumable;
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
                    self.queued_inputs = snapshot.queued_inputs.clone();
                    self.sync_protocol_diagnostics(&snapshot.diagnostics);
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
                        Ok(list) => {
                            self.set_commands(list.commands);
                            self.surface_resource_diagnostics(&list.diagnostics, false);
                            return self.sync_mentions();
                        }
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
            RpcOutcome::ChildSessionHistory {
                session_id,
                load_id,
                result,
            } => {
                self.apply_child_history_outcome(&session_id, load_id, result);
                Vec::new()
            }
            RpcOutcome::Prompt {
                prompt_id,
                result: Ok(result),
            } => {
                self.pending_prompts.remove(&prompt_id);
                if result.queued {
                    self.status_hint = Some("prompt queued behind active turn".to_string());
                }
                Vec::new()
            }
            RpcOutcome::Prompt {
                prompt_id,
                result: Err(error),
            } => {
                self.report_error("prompt", &error);
                if let Some(pending) = self.pending_prompts.remove(&prompt_id) {
                    return self.restore_failed_prompt(pending);
                }
                Vec::new()
            }
            RpcOutcome::InputDequeued {
                session_id,
                input_id,
                result,
            } => self.apply_input_dequeued(&session_id, &input_id, result),
            RpcOutcome::Sessions(Ok(result)) => {
                self.finish_sessions_load(Some(result.sessions));
                Vec::new()
            }
            RpcOutcome::Sessions(Err(error)) => {
                self.finish_sessions_load(None);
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
                    let interaction = self
                        .pending
                        .get(&interaction_id)
                        .or_else(|| self.child_pending_approvals.get(&interaction_id))
                        .cloned();
                    if let Some(interaction) = interaction {
                        self.requeue_interaction_front(&interaction);
                    }
                    Vec::new()
                }
            },
            RpcOutcome::ExtensionUiResolved {
                session_id,
                request_id,
                result,
            } => {
                self.apply_extension_ui_resolved(session_id, request_id, result);
                Vec::new()
            }
            RpcOutcome::CommandRun {
                session_id,
                name,
                result,
            } => self.apply_command_run_outcome(&session_id, &name, result),
            RpcOutcome::Extensions(result) => {
                match result {
                    Ok(list) => {
                        let body = super::diagnostics::extensions_report(&list);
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
                        self.surface_resource_diagnostics(&reloaded.diagnostics, true);
                        if reloaded.reloaded {
                            let mut effects = Vec::new();
                            if self.method_supported(methods::COMMAND_LIST) {
                                effects.push(Effect::RefreshCommands);
                            }
                            if self.method_supported(methods::MODEL_LIST) {
                                effects.push(Effect::LoadModels);
                            }
                            return effects;
                        }
                    }
                    Err(error) => self.report_error("reload extensions", &error),
                }
                Vec::new()
            }
            RpcOutcome::ResourcesReloaded { session_id, result } => {
                self.apply_resources_reloaded(&session_id, result)
            }
            RpcOutcome::Continued { session_id, result } => {
                self.apply_continued(&session_id, result)
            }
            RpcOutcome::TaskList { session_id, result } => {
                self.apply_task_list_outcome(&session_id, result)
            }
            RpcOutcome::TaskOutput {
                session_id,
                task_id,
                result,
            } => {
                self.apply_task_output_outcome(&session_id, &task_id, result);
                Vec::new()
            }
            RpcOutcome::TaskStopped {
                session_id,
                task_id,
                result,
            } => self.apply_task_stop_outcome(&session_id, &task_id, result),
            RpcOutcome::TaskInputSent {
                session_id,
                task_id,
                result,
            } => self.apply_task_send_input_outcome(&session_id, &task_id, result),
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
                if self.file_search.apply_result(&search_id, &query, result) {
                    self.sync_mention_selection();
                }
                Vec::new()
            }
            RpcOutcome::FileSearchCancelled { .. } => Vec::new(),
            RpcOutcome::StatusHint(hint) => {
                self.status_hint = Some(hint);
                Vec::new()
            }
            RpcOutcome::Error { context, error } => {
                self.report_error(context, &error);
                Vec::new()
            }
        }
    }

    fn set_context(&mut self, context: Option<ContextUsage>) {
        self.context = context.clone();
        self.info.context = context;
    }

    fn rebuild_transcript_from_snapshot(&mut self, snapshot: &Snapshot) {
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

    fn apply_opened(&mut self, opened: OpenedSession) -> Vec<Effect> {
        let snapshot = &opened.snapshot;
        let outgoing_session = self.session_id.clone();
        let mut effects = self.cancel_pending_extension_ui(&outgoing_session);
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
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            false,
        );
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.active_work = snapshot.active_work;
        self.pending_ui_prompt_count = snapshot.pending_ui_prompt_count;
        self.queued_inputs = snapshot.queued_inputs.clone();
        self.output_tokens_per_sec = None;
        self.turn_output_tokens_baseline = 0;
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

    /// Adopt an authoritative snapshot after a sequence gap, log epoch
    /// change, or reconnect while preserving local client UI state the
    /// snapshot does not invalidate (composer draft & cursor, scrolled-up
    /// transcript offset, active search/palette, extension UI requests, and
    /// any still-pending active interaction modal). An open side panel
    /// reloads its child history because its forwarded-event gate may belong
    /// to a previous connection. A stale snapshot (older than the applied
    /// cursor in the same log epoch) is ignored.
    pub(crate) fn apply_resync(&mut self, snapshot: &Snapshot) -> Vec<Effect> {
        if self.is_stale_snapshot(snapshot) {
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
        if !same_session {
            self.side_panel = None;
            self.pending_prompts.clear();
            self.search.reset();
            self.search_resume = None;
            self.clear_selection();
            self.modals.clear();
            self.interaction_queue.clear();
            self.palette.reset();
            self.triggers.reset();
            self.command_completion.reset();
            self.seen_diagnostics.clear();
            self.diagnostics.clear();
            self.output_tokens_per_sec = None;
            self.turn_output_tokens_baseline = 0;
            self.finish_turn_generation();
            self.activity_started_at = None;
            effects.extend(self.file_search.reset());
        } else {
            if had_active_search {
                effects.extend(self.search_refresh_preserving());
            }
            effects.extend(self.reload_side_panel());
        }
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.refresh_welcome();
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
        self.resumable = snapshot.resumable;
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.tasks = snapshot.tasks.clone();
        super::task_modal::sort_tasks(&mut self.tasks);
        if !same_session {
            self.dismissed_subsessions.clear();
        }
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            same_session && self.read_only,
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
        let outgoing_session = self.session_id.clone();
        let mut effects = self.cancel_pending_extension_ui(&outgoing_session);
        self.session_id = snapshot.session_id.clone();
        self.hydrate_ui_descriptor_maps(snapshot);
        self.set_themes(snapshot.themes.clone());
        self.rebuild_transcript_from_snapshot(snapshot);
        self.side_panel = None;
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.refresh_welcome();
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
        self.resumable = snapshot.resumable;
        self.subsession = snapshot.subsession.clone();
        self.subsessions = snapshot.subsessions.clone();
        self.tasks = snapshot.tasks.clone();
        super::task_modal::sort_tasks(&mut self.tasks);
        self.read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            self.read_only,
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
        self.modals.clear();
        self.interaction_queue.clear();
        self.connection_lost = false;
        self.reconnect_attempt = 0;
        self.reconnect_detail = None;
        self.sync_protocol_diagnostics(&snapshot.diagnostics);
        self.seed_child_approvals_from_snapshot(&snapshot.pending_interactions);
        for pending in &snapshot.pending_extension_ui {
            effects.extend(self.apply_extension_ui_show(pending.clone()));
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

    fn finish_sessions_load(&mut self, sessions: Option<Vec<SessionListEntry>>) {
        for modal in self.modals.iter_mut() {
            if let Modal::SessionPicker {
                entries,
                loading,
                selected,
                ..
            } = modal
            {
                *loading = false;
                if let Some(list) = &sessions {
                    *entries = list.clone();
                    *selected = 0;
                }
            }
        }
    }

    fn apply_models(&mut self, models: Vec<loom_app_client::ModelSummary>) {
        for modal in self.modals.iter_mut() {
            if let Modal::ModelPicker {
                models: picker_models,
                selected,
                filter,
                current,
                current_provider,
            } = modal
            {
                let old_key = filter_models(picker_models, &filter.expanded_text())
                    .get(*selected)
                    .map(|model| (model.provider.clone(), model.id.clone()));
                *picker_models = models.clone();
                let filtered = filter_models(picker_models, &filter.expanded_text());
                *selected = match old_key {
                    Some((provider, id)) => filtered
                        .iter()
                        .position(|model| model.provider == provider && model.id == id)
                        .unwrap_or(0),
                    None => filtered
                        .iter()
                        .position(|model| {
                            model_matches_current(
                                model,
                                current.as_deref(),
                                current_provider.as_deref(),
                            )
                        })
                        .unwrap_or(0),
                };
            }
        }
        self.models = models;
    }

    /// Whether `snapshot` is older than the cursor this state already applied.
    fn is_stale_snapshot(&self, snapshot: &Snapshot) -> bool {
        self.cursor
            .as_ref()
            .is_some_and(|cursor| cursor.is_stale_snapshot(snapshot))
    }

    pub(crate) fn report_error(&mut self, context: &str, error: &ClientError) {
        let message = format!("{context}: {error}");
        self.transcript.push_error(message.clone());
        if error.is_disconnected() {
            self.persistent_alert = Some(message);
        }
    }
}
