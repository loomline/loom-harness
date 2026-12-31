//! Pure state transitions: terminal input, session events, client events, and
//! RPC outcomes.

use loom_app_client::{
    ActiveTurn, ClientError, ClientEvent, ContextUsage, SessionEvent, SessionEventParams,
    SessionStatus, methods,
};

use crate::input::TermInput;
use crate::notify::{FocusState, NotificationTrigger};
use crate::transcript::NoticeLevel;

use super::effects::{Activity, Effect, RpcOutcome, SessionTarget};
use super::modals::Modal;
use super::state::AppState;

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
                if matches!(
                    self.status_hint.as_deref(),
                    Some("cancelling turn..." | "cancelling...")
                ) {
                    self.status_hint = None;
                }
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
                let mut next_info = info.clone();
                if let Some(context) = info.context.clone() {
                    self.apply_context_update(context);
                } else if self.context_window_pending_usage.is_some() {
                    next_info.context = self.context.clone();
                }
                self.info = next_info;
                self.refresh_welcome();
            }
            SessionEvent::TurnStart { turn_id, index } => {
                if self.status_hint.as_deref() == Some("prompt queued behind active turn") {
                    self.status_hint = None;
                }
                self.active_turn = Some(ActiveTurn {
                    turn_id: turn_id.clone(),
                    index: *index,
                });
                self.record_turn_generation_start(std::time::Instant::now());
                if self.running && !matches!(self.activity, Activity::Compacting) {
                    self.set_activity(Activity::Working);
                }
            }
            SessionEvent::TurnEnd { context, usage, .. } => {
                self.finish_turn_generation_with_tokens(
                    usage.as_ref().map(|u| u.output_tokens),
                    std::time::Instant::now(),
                );
                if let Some(context) = context {
                    self.apply_context_update(context.clone());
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
                self.apply_context_update(context.clone());
            }
            SessionEvent::CompactionStart { .. } => {
                self.set_activity(Activity::Compacting);
            }
            SessionEvent::CompactionEnd {
                outcome, context, ..
            } => {
                let reported_usage = context.as_ref().is_some_and(|c| c.prompt_tokens > 0);
                if !reported_usage
                    && matches!(outcome, loom_app_client::CompactionOutcome::Compacted)
                {
                    let window = context
                        .as_ref()
                        .map(|c| c.context_window)
                        .filter(|w| *w > 0)
                        .or_else(|| {
                            self.context
                                .as_ref()
                                .map(|c| c.context_window)
                                .filter(|w| *w > 0)
                        });
                    match window {
                        Some(window) => {
                            self.context_window_pending_usage = Some(window);
                            self.set_context(Some(ContextUsage {
                                prompt_tokens: 0,
                                context_window: window,
                                cache_read_input_tokens: None,
                                cache_creation_input_tokens: None,
                                session_cache_read_tokens: context
                                    .as_ref()
                                    .and_then(|c| c.session_cache_read_tokens),
                                session_prompt_tokens: context
                                    .as_ref()
                                    .and_then(|c| c.session_prompt_tokens),
                                prev_prompt_tokens: None,
                                missed_cache_tokens: None,
                                session_missed_cache_tokens: context
                                    .as_ref()
                                    .and_then(|c| c.session_missed_cache_tokens),
                            }));
                        }
                        None => self.set_context(None),
                    }
                } else if let Some(context) = context {
                    self.apply_context_update(context.clone());
                }
                if self.status_hint.as_deref() == Some("cancelling...") {
                    self.status_hint = None;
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
                effects.extend(self.reset_file_search());
                return effects;
            }
            SessionEvent::InteractionResolved { interaction_id, .. } => {
                self.pending.apply(event);
                self.remove_child_pending_approval(interaction_id);
                self.pending_quick_switch
                    .retain(|item| item.interaction.id != *interaction_id);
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
                effects.extend(self.reset_file_search());
                effects
            }
            RpcOutcome::Opened(Err(error)) => {
                self.report_error("open session", &error);
                Vec::new()
            }
            RpcOutcome::Reloaded { session_id, result } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(result) => {
                        // A stale reload from a session the user already switched away
                        // from must not replace the current transcript.
                        if result.snapshot.session_id == self.session_id {
                            let mut effects = self.apply_reloaded(&result.snapshot);
                            effects.extend(self.reset_file_search());
                            return effects;
                        }
                    }
                    Err(error) => self.report_error("reload session", &error),
                }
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
            RpcOutcome::Refreshed { session_id, result } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(result) => self.apply_refreshed(&result.snapshot),
                    Err(error) => self.report_error("refresh snapshot", &error),
                }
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
                session_id,
                prompt_id,
                result,
            } => {
                let pending = self.pending_prompts.remove(&prompt_id);
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(result) => {
                        if result.queued {
                            self.status_hint = Some("prompt queued behind active turn".to_string());
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        self.report_error("prompt", &error);
                        if let Some(pending) = pending {
                            return self.restore_failed_prompt(pending);
                        }
                        Vec::new()
                    }
                }
            }
            RpcOutcome::InputDequeued {
                session_id,
                input_id,
                result,
            } => self.apply_input_dequeued(&session_id, &input_id, result),
            RpcOutcome::Sessions {
                session_id,
                request_id,
                result,
            } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(result) => {
                        self.finish_sessions_load(request_id, Some(result.sessions));
                    }
                    Err(error) => {
                        if self.finish_sessions_load(request_id, None) {
                            self.report_error("list sessions", &error);
                        }
                    }
                }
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
            RpcOutcome::BoardList {
                session_id,
                modal_id,
                request_id,
                result,
            } => self.apply_board_list_outcome(&session_id, modal_id, request_id, result),
            RpcOutcome::BoardRead {
                session_id,
                modal_id,
                request_id,
                result,
            } => {
                self.apply_board_read_outcome(&session_id, modal_id, request_id, result);
                Vec::new()
            }
            RpcOutcome::BoardPosted {
                session_id,
                modal_id,
                result,
            } => {
                self.apply_board_post_outcome(&session_id, modal_id, result);
                Vec::new()
            }
            RpcOutcome::BoardMarkedRead {
                session_id,
                modal_id,
                board_id,
                result,
            } => {
                self.apply_board_mark_read_outcome(&session_id, modal_id, &board_id, result);
                Vec::new()
            }
            RpcOutcome::ArtifactList {
                session_id,
                modal_id,
                request_id,
                result,
            } => self.apply_artifact_list_outcome(&session_id, modal_id, request_id, result),
            RpcOutcome::ArtifactPreview {
                session_id,
                modal_id,
                request_id,
                artifact_id,
                result,
            } => {
                self.apply_artifact_preview_outcome(
                    &session_id,
                    modal_id,
                    request_id,
                    &artifact_id,
                    result,
                );
                Vec::new()
            }
            RpcOutcome::Models { session_id, result } => {
                if session_id == self.session_id {
                    match result {
                        Ok(result) => self.apply_models(result.models),
                        Err(error) => self.report_error("list models", &error),
                    }
                }
                Vec::new()
            }
            RpcOutcome::Mutation {
                session_id,
                label,
                result,
            } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(()) => {
                        // Keep an open session picker in sync after a rename.
                        if label == "rename"
                            && self
                                .modals
                                .iter()
                                .any(|modal| matches!(modal, Modal::SessionPicker { .. }))
                        {
                            return self.request_sessions_reload();
                        }
                    }
                    Err(error) => self.report_error(label, &error),
                }
                Vec::new()
            }
            RpcOutcome::PermissionModeSet {
                session_id,
                quick_switch_id,
                result,
            } => {
                if session_id == self.session_id {
                    return self.apply_permission_mode_set_outcome(
                        &session_id,
                        quick_switch_id,
                        result,
                    );
                }
                Vec::new()
            }
            RpcOutcome::Fork { session_id, result } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(_) => {
                        self.modals.retain(|modal| {
                            !matches!(modal, Modal::ForkPicker { .. } | Modal::TreePicker { .. })
                        });
                        vec![Effect::ReloadTranscript]
                    }
                    Err(error) => {
                        self.report_error("fork", &error);
                        Vec::new()
                    }
                }
            }
            RpcOutcome::Tree { session_id, result } => self.apply_tree_outcome(session_id, result),
            RpcOutcome::SwitchLeaf { session_id, result } => {
                self.apply_switch_leaf_outcome(session_id, result)
            }
            RpcOutcome::Deleted {
                origin_session_id,
                session_id,
                result,
            } => match result {
                Ok(_) => {
                    if session_id == self.session_id {
                        vec![Effect::OpenSession {
                            target: SessionTarget::New { model: None },
                        }]
                    } else if origin_session_id == self.session_id
                        && self
                            .modals
                            .iter()
                            .any(|modal| matches!(modal, Modal::SessionPicker { .. }))
                    {
                        self.request_sessions_reload()
                    } else {
                        Vec::new()
                    }
                }
                Err(error) => {
                    if origin_session_id == self.session_id {
                        self.report_error("delete session", &error);
                    }
                    Vec::new()
                }
            },
            RpcOutcome::Resolved {
                session_id,
                interaction_id,
                result,
            } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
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
                }
            }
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
            RpcOutcome::Extensions { session_id, result } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
                match result {
                    Ok(list) => {
                        let body = super::diagnostics::extensions_report(&list);
                        self.modals.push(Modal::Info {
                            title: "Extensions".to_string(),
                            body,
                            scroll: 0,
                        });
                        return self.reset_file_search();
                    }
                    Err(error) => self.report_error("list extensions", &error),
                }
                Vec::new()
            }
            RpcOutcome::ExtensionsReloaded { session_id, result } => {
                if session_id != self.session_id {
                    return Vec::new();
                }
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
            RpcOutcome::Attachment {
                session_id,
                name,
                result,
            } => {
                self.apply_attachment_outcome(&session_id, name, result);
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
            RpcOutcome::StatusHint { session_id, hint } => {
                if session_id == self.session_id {
                    self.status_hint = Some(hint);
                }
                Vec::new()
            }
            RpcOutcome::Error {
                session_id,
                context,
                error,
            } => {
                if session_id.as_deref().is_none_or(|id| id == self.session_id) {
                    self.report_error(context, &error);
                }
                Vec::new()
            }
        }
    }

    fn set_context(&mut self, context: Option<ContextUsage>) {
        self.context = context.clone();
        self.info.context = context;
    }

    fn apply_context_update(&mut self, context: ContextUsage) {
        self.context_window_pending_usage = None;
        self.set_context(Some(context));
    }

    pub(crate) fn report_error(&mut self, context: &str, error: &ClientError) {
        let message = format!("{context}: {error}");
        self.transcript.push_error(message.clone());
        if error.is_disconnected() {
            self.persistent_alert = Some(message);
        }
    }
}
