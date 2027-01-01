//! Effect dispatch, tab lifecycle, and outcome routing for the shell runner.

use std::collections::VecDeque;
use std::path::PathBuf;

use loom_app_client::ClientError;

use crate::app::{
    ClassifiedEffect, CloseTabChoice, Effect, Modal, OpenedSession, RpcEffect, RpcOutcome,
    RunnerEffect, SessionTarget,
};
use crate::error::TuiError;
use crate::term::TerminalMode;

use super::super::effects::{failure_outcome, open_session};
use super::super::shell::{Tab, UnsubscribeTask, build_state_from_opened, execute_unsubscribe};
use super::{EffectRequest, OutcomeEnvelope, Runner, ShellOutcome};

#[path = "dispatch_external_editor.rs"]
mod external_editor;

use external_editor::{
    EXTERNAL_EDITOR_SCROLLBACK_LINES, apply_external_editor_target, external_editor_target,
    recent_transcript_lines, write_scrollback_snapshot,
};

impl Runner<'_> {
    pub(super) fn handle_close_action(&mut self) -> Result<(), TuiError> {
        if self.shell.tabs.is_empty() {
            return Ok(());
        }
        let active = self.shell.active;
        let tab = &mut self.shell.tabs[active];
        if matches!(tab.state.modals.top(), Some(Modal::CloseTabConfirm { .. })) {
            return Ok(());
        }
        if tab.state.needs_close_confirm() {
            tab.state.modals.push(Modal::CloseTabConfirm {
                selected: CloseTabChoice::CancelRunAndClose,
            });
            self.coalescer.request_immediate(self.start.elapsed());
            return Ok(());
        }
        let tab_id = tab.id;
        self.close_tab(tab_id, None)
    }

    pub(super) fn close_tab(
        &mut self,
        tab_id: u64,
        choice: Option<CloseTabChoice>,
    ) -> Result<(), TuiError> {
        let Some(index) = self.shell.tab_index_by_id(tab_id) else {
            return Ok(());
        };
        let busy = self.shell.tabs[index].state.session_busy();
        let connection_id = self.shell.tabs[index].connection_id.clone();
        let session_id = self.shell.tabs[index].state.session_id.clone();
        self.shell.remove_tab(tab_id);
        self.sync_active_transcript_pager();
        self.effects.close_lane(tab_id);
        let (cancel, wait_on_busy) = match choice {
            Some(CloseTabChoice::CancelRunAndClose) => (busy, true),
            Some(CloseTabChoice::LeaveRunning) => (false, false),
            None => (false, true),
        };
        self.spawn_unsubscribe(UnsubscribeTask {
            connection_id,
            session_id,
            is_watcher: false,
            wait_on_busy,
            cancel,
        });
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    pub(super) fn request_open_in_new_tab(
        &mut self,
        origin_tab_id: u64,
        connection_id: String,
        target: SessionTarget,
    ) -> Result<(), TuiError> {
        if let SessionTarget::Resume(session_id) | SessionTarget::ReadOnly(session_id) = &target {
            if matches!(target, SessionTarget::Resume(_)) {
                self.shell.drop_watcher(&connection_id, session_id);
            }
            if self.shell.focus_session(&connection_id, session_id) {
                self.sync_active_transcript_pager();
                self.coalescer.request_immediate(self.start.elapsed());
                return Ok(());
            }
        }
        if let Some(error) = self.shell.connection_effect_error(&connection_id) {
            self.report_open_tab_error(origin_tab_id, error)?;
            return Ok(());
        }
        self.spawn_open_tab(origin_tab_id, connection_id, target);
        Ok(())
    }

    fn spawn_open_tab(&mut self, origin_tab_id: u64, connection_id: String, target: SessionTarget) {
        let client = self.shell.connection_client(&connection_id);
        let tx = self.shell_tx.clone();
        let read_only = matches!(target, SessionTarget::ReadOnly(_));
        let target_session_id = match &target {
            SessionTarget::Resume(sid) | SessionTarget::ReadOnly(sid) => {
                self.shell.register_pending_open(&connection_id, sid);
                Some(sid.clone())
            }
            _ => None,
        };
        self.pending_opens += 1;
        self.open_tasks.spawn(async move {
            let result = match client {
                Some(client) => open_session(&client, &target).await,
                None => Err(ClientError::Protocol(format!(
                    "connection unavailable: {connection_id}"
                ))),
            };
            let _ = tx.send(ShellOutcome::OpenTab {
                origin_tab_id,
                connection_id,
                target_session_id,
                read_only,
                result,
            });
        });
    }

    pub(in crate::run) fn spawn_unsubscribe(&mut self, task: UnsubscribeTask) {
        let client = self.shell.unsubscribe_client(&task.connection_id);
        let tx = self.shell_tx.clone();
        self.pending_unsubscribes += 1;
        self.unsubscribe_tasks.spawn(async move {
            let outcome = execute_unsubscribe(client.as_ref(), task).await;
            let _ = tx.send(ShellOutcome::Unsubscribe(outcome));
        });
    }

    pub(super) fn handle_rpc_outcome(&mut self, envelope: OutcomeEnvelope) -> Result<(), TuiError> {
        let OutcomeEnvelope {
            tab_id,
            connection_id,
            read_only_open,
            outcome,
        } = envelope;
        if self.shell.tab_index_by_id(tab_id).is_none() {
            if let RpcOutcome::Opened(Ok(opened)) = &outcome
                && let Some(task) = self.shell.orphan_open_unsubscribe(
                    &connection_id,
                    &opened.session_id,
                    read_only_open,
                )
            {
                self.spawn_unsubscribe(task);
            }
            return Ok(());
        }
        let Some(applied) = self.shell.apply_tab_rpc(tab_id, outcome) else {
            return Ok(());
        };
        if let Some(task) = applied.unsubscribe {
            self.spawn_unsubscribe(task);
        }
        self.shell.refresh_tab_bar();
        self.dispatch_effects(tab_id, applied.effects)?;
        self.coalescer.request(self.start.elapsed());
        Ok(())
    }

    pub(super) async fn handle_shell_outcome(
        &mut self,
        outcome: ShellOutcome,
    ) -> Result<(), TuiError> {
        match outcome {
            ShellOutcome::OpenTab {
                origin_tab_id,
                connection_id,
                target_session_id,
                read_only,
                result,
            } => {
                self.pending_opens = self.pending_opens.saturating_sub(1);
                match result {
                    Ok(opened) => self.add_tab_from_opened(&connection_id, opened, read_only)?,
                    Err(error) => {
                        if let Some(sid) = target_session_id {
                            self.shell.release_pending_open(&connection_id, &sid);
                        }
                        self.report_open_tab_error(origin_tab_id, error)?;
                    }
                }
            }
            ShellOutcome::Unsubscribe(outcome) => {
                self.pending_unsubscribes = self.pending_unsubscribes.saturating_sub(1);
                let keep_watching =
                    outcome.wait_on_busy || !self.shell.tabs.is_empty() || self.pending_opens > 0;
                self.shell.apply_unsubscribe_outcome(outcome, keep_watching);
                self.coalescer.request(self.start.elapsed());
            }
            ShellOutcome::Reconnected(outcome) => self.handle_reconnected(outcome).await?,
            ShellOutcome::ReconnectFailed {
                connection_id,
                attempt,
                detail,
            } => {
                self.shell
                    .apply_reconnect_failed(&connection_id, attempt, detail);
                self.coalescer.request_immediate(self.start.elapsed());
            }
            ShellOutcome::Resubscribed(outcome) => self.handle_resubscribed(*outcome).await?,
        }
        Ok(())
    }

    fn add_tab_from_opened(
        &mut self,
        connection_id: &str,
        opened: OpenedSession,
        read_only: bool,
    ) -> Result<(), TuiError> {
        let session_id = opened.session_id.clone();
        self.shell.drop_watcher(connection_id, &session_id);
        if let Some(index) = self.shell.tab_for_session(connection_id, &session_id) {
            self.shell.release_pending_open(connection_id, &session_id);
            self.shell.set_active(index);
            self.sync_active_transcript_pager();
            self.coalescer.request_immediate(self.start.elapsed());
            return Ok(());
        }
        let Some(connection) = self.shell.connection(connection_id) else {
            self.shell.release_pending_open(connection_id, &session_id);
            return Ok(());
        };
        let workspace = connection.workspace.clone();
        let disconnected = !connection.connected;
        let template_index = self.shell.active;
        let mut state = {
            let template = self.shell.tabs.get(template_index).map(|tab| &tab.state);
            build_state_from_opened(
                opened,
                workspace,
                &self.options,
                self.mouse_settings,
                self.options.notifications.clone(),
                template,
            )
        };
        if read_only {
            state.read_only = true;
        }
        state.terminal_mode = self.session.mode();
        let (width, height) = self.session.size()?;
        state.set_viewport(width as usize, height as usize);
        let tab_id = self.shell.next_tab_id();
        let new_index = self.shell.tabs.len();
        self.shell.tabs.push(Tab {
            id: tab_id,
            connection_id: connection_id.to_string(),
            state,
            unread: false,
            errored: false,
            disconnected,
            resubscribing: false,
            pending_switches: 0,
            buffered_events: Default::default(),
            copy_requests: VecDeque::new(),
        });
        let buffered = self.shell.take_pending_open(connection_id, &session_id);
        self.shell.set_active(new_index);
        self.sync_active_transcript_pager();
        let mut replay_effects = Vec::new();
        for notification in buffered {
            match notification {
                crate::run::pending_open::PendingOpenNotification::Session(params) => {
                    replay_effects.extend(
                        self.shell.tabs[new_index]
                            .state
                            .handle_session_event(&params),
                    );
                }
                crate::run::pending_open::PendingOpenNotification::ExtensionUiShow(params) => {
                    replay_effects.extend(self.shell.tabs[new_index].state.handle_client_event(
                        loom_app_client::ClientEvent::ExtensionUiShow(params),
                    ));
                }
                crate::run::pending_open::PendingOpenNotification::ExtensionUiUpdate(params) => {
                    replay_effects.extend(self.shell.tabs[new_index].state.handle_client_event(
                        loom_app_client::ClientEvent::ExtensionUiUpdate(params),
                    ));
                }
            }
        }
        if !replay_effects.is_empty() {
            self.dispatch_effects(tab_id, replay_effects)?;
        }
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    fn report_open_tab_error(
        &mut self,
        origin_tab_id: u64,
        error: ClientError,
    ) -> Result<(), TuiError> {
        let Some(index) = self.shell.tab_index_by_id(origin_tab_id) else {
            return Ok(());
        };
        let active = self.shell.active;
        let effects = self.shell.tabs[index]
            .state
            .apply_rpc(RpcOutcome::Opened(Err(error)));
        if index != active {
            self.shell.tabs[index].unread = true;
            self.shell.tabs[index].errored = true;
        }
        self.shell.refresh_tab_bar();
        self.dispatch_effects(origin_tab_id, effects)?;
        self.coalescer.request(self.start.elapsed());
        Ok(())
    }

    pub(in crate::run) fn dispatch_effects(
        &mut self,
        tab_id: u64,
        effects: Vec<Effect>,
    ) -> Result<(), TuiError> {
        for effect in effects {
            let Some(index) = self.shell.tab_index_by_id(tab_id) else {
                continue;
            };
            match effect.into_classified() {
                ClassifiedEffect::Runner(runner_effect) => match runner_effect {
                    RunnerEffect::Quit => {
                        self.quit_requested = true;
                    }
                    RunnerEffect::OpenSessionInNewTab { target } => {
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        self.request_open_in_new_tab(tab_id, connection_id, target)?;
                    }
                    RunnerEffect::CloseTab { choice } => {
                        self.close_tab(tab_id, Some(choice))?;
                    }
                    RunnerEffect::SetTerminalMode(mode) => {
                        self.apply_set_terminal_mode(tab_id, mode)?
                    }
                    RunnerEffect::SetTranscriptPager(active) => {
                        if let Err(error) = self.session.set_transcript_pager(active)
                            && let Some(tab) = self
                                .shell
                                .tab_index_by_id(tab_id)
                                .and_then(|index| self.shell.tabs.get_mut(index))
                        {
                            tab.state.transcript_pager_active = false;
                            tab.state.status_hint =
                                Some(format!("failed to toggle transcript viewer: {error}"));
                        }
                        self.coalescer.request_immediate(self.start.elapsed());
                    }
                    RunnerEffect::Suspend => {
                        self.term_events.pause();
                        let res = self.session.suspend();
                        let resumed = self.term_events.resume();
                        res?;
                        resumed?;
                        let (width, height) = self.session.size()?;
                        for tab in &mut self.shell.tabs {
                            tab.state.set_viewport(width as usize, height as usize);
                        }
                        self.coalescer.request_immediate(self.start.elapsed());
                    }
                    RunnerEffect::OpenExternalEditor => {
                        self.term_events.pause();
                        let res = self.open_external_editor(tab_id);
                        let resumed = self.term_events.resume();
                        res?;
                        resumed?;
                    }
                    RunnerEffect::CopySelection(text) => {
                        self.shell.tabs[index].copy_requests.push_back(text);
                        self.coalescer.request_immediate(self.start.elapsed());
                    }
                    RunnerEffect::PasteClipboardImage => {
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        let session_id = self.shell.tabs[index].state.session_id.clone();
                        let Some(provider) = self.options.clipboard_provider.clone() else {
                            self.shell.tabs[index].state.status_hint =
                                Some("clipboard image paste is disabled".to_string());
                            self.coalescer.request_immediate(self.start.elapsed());
                            continue;
                        };
                        if let Some(error) = self.shell.tab_effect_error(tab_id, &connection_id) {
                            let outcome = RpcOutcome::Attachment {
                                session_id: session_id.clone(),
                                name: "clipboard.png".to_string(),
                                result: Err(error),
                            };
                            self.outcome_tx
                                .send(OutcomeEnvelope {
                                    tab_id,
                                    connection_id,
                                    read_only_open: false,
                                    outcome,
                                })
                                .map_err(|_| TuiError::terminal("effect worker stopped"))?;
                            continue;
                        }
                        let client = self.shell.connection_client(&connection_id);
                        let tx = self.outcome_tx.clone();
                        self.search_tasks.spawn(async move {
                            let outcome = match client {
                                Some(client) => {
                                    crate::run::clipboard_attach::attach_clipboard_image(
                                        &client,
                                        &session_id,
                                        provider,
                                    )
                                    .await
                                }
                                None => RpcOutcome::Attachment {
                                    session_id: session_id.clone(),
                                    name: "clipboard.png".to_string(),
                                    result: Err(ClientError::Protocol(format!(
                                        "connection unavailable: {connection_id}"
                                    ))),
                                },
                            };
                            let _ = tx.send(OutcomeEnvelope {
                                tab_id,
                                connection_id,
                                read_only_open: false,
                                outcome,
                            });
                        });
                    }
                },
                ClassifiedEffect::Local(_) => {
                    self.shell.tabs[index].state.status_hint =
                        Some("local effect must be handled by AppState".to_string());
                    self.coalescer.request_immediate(self.start.elapsed());
                }
                ClassifiedEffect::Rpc(rpc_effect) => match rpc_effect {
                    RpcEffect::OpenSession { target } => {
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        if let SessionTarget::Resume(session_id) = &target {
                            if let Some(existing) =
                                self.shell.tab_for_session(&connection_id, session_id)
                                && existing != index
                            {
                                self.shell.drop_watcher(&connection_id, session_id);
                                self.shell.set_active(existing);
                                self.sync_active_transcript_pager();
                                self.coalescer.request_immediate(self.start.elapsed());
                                continue;
                            }
                            self.shell.drop_watcher(&connection_id, session_id);
                        }
                        let session_id = self.shell.tabs[index].state.session_id.clone();
                        self.shell.tabs[index].pending_switches += 1;
                        self.send_effect(
                            tab_id,
                            connection_id,
                            session_id,
                            RpcEffect::OpenSession { target },
                        )?;
                    }
                    RpcEffect::ReloadTranscript | RpcEffect::ResyncTranscript => {
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        let session_id = self.shell.tabs[index].state.session_id.clone();
                        self.shell.drop_watcher(&connection_id, &session_id);
                        self.shell.tabs[index].pending_switches += 1;
                        self.send_effect(tab_id, connection_id, session_id, rpc_effect)?;
                    }
                    RpcEffect::FileSearch { .. }
                    | RpcEffect::FileSearchCancel { .. }
                    | RpcEffect::LoadTriggers { .. }
                    | RpcEffect::CompleteCommand { .. } => {
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        let session_id = self.shell.tabs[index].state.session_id.clone();
                        if let Some(error) = self.shell.tab_effect_error(tab_id, &connection_id) {
                            let outcome = failure_outcome(rpc_effect, &session_id, error);
                            self.outcome_tx
                                .send(OutcomeEnvelope {
                                    tab_id,
                                    connection_id,
                                    read_only_open: false,
                                    outcome,
                                })
                                .map_err(|_| TuiError::terminal("effect worker stopped"))?;
                        } else {
                            self.spawn_search_effect(tab_id, &connection_id, rpc_effect);
                        }
                    }
                    RpcEffect::Prompt {
                        prompt_id,
                        content,
                        behavior,
                        record_history,
                    } => {
                        if record_history && let Some(store) = &self.options.history_store {
                            let mut text = String::new();
                            for block in &content {
                                if let loom_protocol::PromptContent::Text { text: part } = block {
                                    text.push_str(part);
                                }
                            }
                            if !text.trim().is_empty() {
                                let entry = self
                                    .shell
                                    .tabs
                                    .get(index)
                                    .and_then(|tab| tab.state.composer.history().last())
                                    .filter(|last| last.plain_text() == text)
                                    .cloned()
                                    .unwrap_or_else(|| {
                                        crate::editor::HistoryEntry::from_plain_text(&text)
                                    });
                                store.append(&entry);
                            }
                        }
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        let session_id = self.shell.tabs[index].state.session_id.clone();
                        self.send_effect(
                            tab_id,
                            connection_id,
                            session_id,
                            RpcEffect::Prompt {
                                prompt_id,
                                content,
                                behavior,
                                record_history,
                            },
                        )?;
                    }
                    other => {
                        let connection_id = self.shell.tabs[index].connection_id.clone();
                        let session_id = self.shell.tabs[index].state.session_id.clone();
                        self.send_effect(tab_id, connection_id, session_id, other)?;
                    }
                },
            }
        }
        Ok(())
    }

    fn apply_set_terminal_mode(&mut self, tab_id: u64, mode: TerminalMode) -> Result<(), TuiError> {
        let session = &mut self.session;
        apply_terminal_mode_change_with(&mut self.shell, tab_id, mode, |target| {
            session
                .set_mode(target)
                .map(|()| session.mode())
                .map_err(|e| e.to_string())
        });
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    fn open_external_editor(&mut self, tab_id: u64) -> Result<(), TuiError> {
        let (initial, target, scrollback_lines) = match self.shell.tab_index_by_id(tab_id) {
            Some(index) => {
                let state = &self.shell.tabs[index].state;
                let (initial, target) = external_editor_target(state);
                let scrollback_lines = if self.session.mode() == TerminalMode::Fullscreen {
                    recent_transcript_lines(
                        state.transcript.cells(),
                        EXTERNAL_EDITOR_SCROLLBACK_LINES,
                    )
                } else {
                    Vec::new()
                };
                (initial, target, scrollback_lines)
            }
            None => return Ok(()),
        };
        self.session.restore()?;
        if !scrollback_lines.is_empty() {
            let mut stdout = std::io::stdout();
            let _ = write_scrollback_snapshot(&scrollback_lines, &mut stdout);
        }
        let outcome = crate::external_editor::edit_text_from_env(&initial);
        let reentered = self.session.reenter();
        let size = self.session.size();
        if let Ok((width, height)) = &size {
            for tab in &mut self.shell.tabs {
                tab.state.set_viewport(*width as usize, *height as usize);
            }
        }
        reentered?;
        size?;
        let result = outcome.map_err(|error| format!("external editor: {error}"));
        let effects = match self.shell.tab_index_by_id(tab_id) {
            Some(index) => {
                apply_external_editor_target(&mut self.shell.tabs[index].state, target, result)
            }
            None => Vec::new(),
        };
        if !effects.is_empty() {
            self.dispatch_effects(tab_id, effects)?;
        }
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    fn send_effect(
        &mut self,
        tab_id: u64,
        connection_id: String,
        session_id: String,
        effect: RpcEffect,
    ) -> Result<(), TuiError> {
        if let Some(error) = self.shell.tab_effect_error(tab_id, &connection_id) {
            let outcome = failure_outcome(effect, &session_id, error);
            return self
                .outcome_tx
                .send(OutcomeEnvelope {
                    tab_id,
                    connection_id,
                    read_only_open: false,
                    outcome,
                })
                .map_err(|_| TuiError::terminal("effect worker stopped"));
        }
        let workspace = self
            .shell
            .tab_index_by_id(tab_id)
            .and_then(|index| self.shell.tabs[index].state.workspace.as_deref())
            .filter(|workspace| !workspace.is_empty())
            .map(PathBuf::from);
        let connection_gen = self
            .shell
            .connection(&connection_id)
            .map(|connection| connection.generation);
        self.effects.submit(EffectRequest {
            tab_id,
            connection_id,
            session_id,
            workspace,
            connection_gen,
            effect,
        });
        Ok(())
    }

    fn spawn_search_effect(&mut self, tab_id: u64, connection_id: &str, effect: RpcEffect) {
        let connection_id = connection_id.to_string();
        let client = self.shell.connection_client(&connection_id);
        let tx = self.outcome_tx.clone();
        match effect {
            RpcEffect::FileSearch { search_id, query } => {
                self.search_tasks.spawn(async move {
                    let result = match client {
                        Some(client) => client.files_search(&search_id, &query, None).await,
                        None => Err(ClientError::Protocol(format!(
                            "connection unavailable: {connection_id}"
                        ))),
                    };
                    let _ = tx.send(OutcomeEnvelope {
                        tab_id,
                        connection_id,
                        read_only_open: false,
                        outcome: RpcOutcome::FileSearch {
                            search_id,
                            query,
                            result,
                        },
                    });
                });
            }
            RpcEffect::FileSearchCancel { search_id } => {
                self.search_tasks.spawn(async move {
                    let result = match client {
                        Some(client) => client.files_search_cancel(&search_id).await,
                        None => Err(ClientError::Protocol(format!(
                            "connection unavailable: {connection_id}"
                        ))),
                    };
                    let _ = tx.send(OutcomeEnvelope {
                        tab_id,
                        connection_id,
                        read_only_open: false,
                        outcome: RpcOutcome::FileSearchCancelled { search_id, result },
                    });
                });
            }
            RpcEffect::LoadTriggers { session_id, query } => {
                self.search_tasks.spawn(async move {
                    let result = match client {
                        Some(client) => {
                            client
                                .trigger_list(loom_app_client::TriggerListParams {
                                    session_id: session_id.clone(),
                                    prefix: Some("@".to_string()),
                                    query: query.clone(),
                                })
                                .await
                        }
                        None => Err(ClientError::Protocol(format!(
                            "connection unavailable: {connection_id}"
                        ))),
                    };
                    let _ = tx.send(OutcomeEnvelope {
                        tab_id,
                        connection_id,
                        read_only_open: false,
                        outcome: RpcOutcome::Triggers {
                            session_id,
                            query,
                            result,
                        },
                    });
                });
            }
            RpcEffect::CompleteCommand {
                session_id,
                command,
                prefix,
            } => {
                self.search_tasks.spawn(async move {
                    let result = match client {
                        Some(client) => {
                            client
                                .command_complete(&session_id, &command, &prefix, None)
                                .await
                        }
                        None => Err(ClientError::Protocol(format!(
                            "connection unavailable: {connection_id}"
                        ))),
                    };
                    let _ = tx.send(OutcomeEnvelope {
                        tab_id,
                        connection_id,
                        read_only_open: false,
                        outcome: RpcOutcome::CommandCompletions {
                            session_id,
                            command,
                            prefix,
                            result,
                        },
                    });
                });
            }
            _ => {}
        }
    }
}

pub(super) fn apply_terminal_mode_change_with<F>(
    shell: &mut crate::run::shell::Shell,
    tab_id: u64,
    mode: TerminalMode,
    set_mode: F,
) where
    F: FnOnce(TerminalMode) -> Result<TerminalMode, String>,
{
    let blocked = match shell.active_tab() {
        Some(tab) => {
            !tab.state
                .modals
                .iter()
                .all(|m| matches!(m, Modal::Settings(_)))
                || tab.state.running
                || tab.state.transcript.has_unfinalized_cells()
        }
        None => true,
    };
    if blocked {
        if let Some(tab) = shell
            .tab_index_by_id(tab_id)
            .and_then(|index| shell.tabs.get_mut(index))
        {
            tab.state.status_hint =
                Some("cannot switch display mode during a dialog or active turn".to_string());
            tab.state.sync_settings_display_mode();
        }
        return;
    }
    match set_mode(mode) {
        Ok(terminal_mode) => {
            for tab in &mut shell.tabs {
                tab.state.terminal_mode = terminal_mode;
                tab.state.scrollbar_timer_armed = false;
                tab.state.scrollbar_rect = None;
                tab.state.scrollbar_hover = false;
                tab.state.scrollbar_dragging = false;
                tab.state.clear_selection();
                tab.state.sync_settings_display_mode();
            }
            if let Some(tab) = shell
                .tab_index_by_id(tab_id)
                .and_then(|index| shell.tabs.get_mut(index))
            {
                tab.state.mark_preferences_dirty();
                tab.state.status_hint = Some(format!("display mode: {}", terminal_mode.as_str()));
            }
        }
        Err(error) => {
            if let Some(tab) = shell
                .tab_index_by_id(tab_id)
                .and_then(|index| shell.tabs.get_mut(index))
            {
                tab.state.status_hint = Some(format!("failed to switch display mode: {error}"));
                tab.state.sync_settings_display_mode();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppState, SettingId, SettingsModalState};
    use crate::run::shell::{Shell, Tab};
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};
    use std::cell::Cell;
    use std::collections::VecDeque;

    fn test_shell() -> (Shell, u64) {
        let mut state = AppState::from_snapshot(&Snapshot {
            session_id: "s-mode".to_string(),
            log_epoch: 1,
            seq: 0,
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
        });
        state.terminal_mode = TerminalMode::Fullscreen;
        let tab = Tab {
            id: 1,
            connection_id: "c1".to_string(),
            state,
            unread: false,
            errored: false,
            disconnected: false,
            resubscribing: false,
            pending_switches: 0,
            buffered_events: Default::default(),
            copy_requests: VecDeque::new(),
        };
        let shell = Shell::new(Vec::new(), vec![tab]);
        let id = shell.tabs[0].id;
        (shell, id)
    }

    fn settings_display_value(state: &AppState) -> String {
        state
            .modals
            .iter()
            .find_map(|m| match m {
                Modal::Settings(s) => s
                    .items
                    .iter()
                    .find(|i| i.id == SettingId::DisplayMode)
                    .map(|i| i.value.clone()),
                _ => None,
            })
            .expect("settings modal present")
    }

    #[test]
    fn settings_display_mode_switch_never_diverges_from_session_mode() {
        let (mut shell, tab_id) = test_shell();
        let session_mode = Cell::new(TerminalMode::Fullscreen);

        // Open /settings and toggle DisplayMode to inline.
        let settings_modal = SettingsModalState::from_app_state(&shell.tabs[0].state);
        shell.tabs[0]
            .state
            .modals
            .push(Modal::Settings(settings_modal));
        shell.tabs[0].state.scrollbar_timer_armed = true;
        shell.tabs[0].state.scrollbar_rect = Some(ratatui::layout::Rect::new(79, 0, 1, 10));
        shell.tabs[0].state.scrollbar_hover = true;
        shell.tabs[0].state.scrollbar_dragging = true;
        if let Some(Modal::Settings(modal)) = shell.tabs[0].state.modals.top_mut() {
            modal.cycle_selected(true);
        }
        let effects = shell.tabs[0].state.apply_pending_settings_changes();
        assert_eq!(effects, vec![Effect::SetTerminalMode(TerminalMode::Inline)]);
        // Before runner applies effect, AppState still matches session mode.
        assert_eq!(shell.tabs[0].state.terminal_mode, session_mode.get());
        assert!(!shell.tabs[0].state.take_preferences_dirty());

        // Allowed path: only Modal::Settings is open -> switch succeeds & clears scrollbar state.
        apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Inline, |target| {
            session_mode.set(target);
            Ok(session_mode.get())
        });
        assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
        assert_eq!(session_mode.get(), TerminalMode::Inline);
        assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
        assert!(shell.tabs[0].state.take_preferences_dirty());
        assert!(!shell.tabs[0].state.scrollbar_timer_armed);
        assert_eq!(shell.tabs[0].state.scrollbar_rect, None);
        assert!(!shell.tabs[0].state.scrollbar_hover);
        assert!(!shell.tabs[0].state.scrollbar_dragging);

        // Failure path: session.set_mode errors -> state & modal stay synced with session mode.
        if let Some(Modal::Settings(modal)) = shell.tabs[0].state.modals.top_mut() {
            modal.cycle_selected(true);
        }
        let _ = shell.tabs[0].state.apply_pending_settings_changes();
        apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Fullscreen, |_| {
            Err("tty busy".to_string())
        });
        assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
        assert_eq!(session_mode.get(), TerminalMode::Inline);
        assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
        assert!(!shell.tabs[0].state.take_preferences_dirty());

        // Blocked path: active turn blocks switch and reverts modal display value.
        shell.tabs[0].state.running = true;
        if let Some(Modal::Settings(modal)) = shell.tabs[0].state.modals.top_mut() {
            modal.cycle_selected(true);
        }
        let _ = shell.tabs[0].state.apply_pending_settings_changes();
        apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Fullscreen, |target| {
            session_mode.set(target);
            Ok(target)
        });
        assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
        assert_eq!(session_mode.get(), TerminalMode::Inline);
        assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
        assert!(!shell.tabs[0].state.take_preferences_dirty());

        // Blocked path: another modal stacked above Settings also blocks switch.
        shell.tabs[0].state.running = false;
        shell.tabs[0].state.modals.push(Modal::Info {
            title: "Notice".to_string(),
            body: "blocking modal".to_string(),
            scroll: 0,
        });
        apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Fullscreen, |target| {
            session_mode.set(target);
            Ok(target)
        });
        assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
        assert_eq!(session_mode.get(), TerminalMode::Inline);
        assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
    }
}
