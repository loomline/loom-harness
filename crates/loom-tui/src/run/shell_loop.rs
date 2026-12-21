//! Event loop for the multi-tab shell runner.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::EventStream as TermEventStream;
use futures::StreamExt;
use loom_app_client::{
    AppClient, ClientError, ClientEvent, EventStream as ClientEventStream, ExtensionUiAction,
    SessionSubscribeResult,
};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval_at, sleep_until};

use crate::action::Action;
use crate::app::{CloseTabChoice, Effect, Modal, OpenedSession, RpcOutcome, SessionTarget};
use crate::error::TuiError;
use crate::frame::FrameCoalescer;
use crate::input::{KeyStroke, TermInput, convert_event};
use crate::mouse::MouseSettings;
use crate::term::{TerminalMode, TerminalSession};
use crate::theme::Theme;

use super::effects::{execute_effect, failure_outcome, open_session};
use super::shell::{
    Shell, ShellEventResult, Tab, TabEffects, UnsubscribeOutcome, UnsubscribeTask,
    build_state_from_opened, execute_unsubscribe,
};
use super::{
    FRAME_INTERVAL, RunOptions, TICK_INTERVAL, WORKER_SHUTDOWN_TIMEOUT, drain_copy_requests,
};

struct EffectRequest {
    tab_id: u64,
    connection_id: String,
    session_id: String,
    effect: Effect,
}

struct OutcomeEnvelope {
    tab_id: u64,
    outcome: RpcOutcome,
}

/// Fresh client and event stream delivered by a reconnect task.
pub(crate) struct ReconnectedOutcome {
    pub connection_id: String,
    pub client: AppClient,
    pub events: ClientEventStream,
}

/// Result of one resubscribe task.
pub(crate) struct ResubscribeOutcome {
    pub connection_id: String,
    pub tab_id: u64,
    pub session_id: String,
    pub generation: u64,
    pub result: Result<SessionSubscribeResult, ClientError>,
}

pub(crate) enum ShellOutcome {
    OpenTab {
        origin_tab_id: u64,
        connection_id: String,
        result: Result<OpenedSession, ClientError>,
    },
    Unsubscribe(UnsubscribeOutcome),
    Reconnected(ReconnectedOutcome),
    Resubscribed(Box<ResubscribeOutcome>),
}

async fn effect_worker(
    clients: Arc<RwLock<HashMap<String, AppClient>>>,
    mut rx: mpsc::UnboundedReceiver<EffectRequest>,
    tx: mpsc::UnboundedSender<OutcomeEnvelope>,
) {
    while let Some(request) = rx.recv().await {
        let client = clients.read().await.get(&request.connection_id).cloned();
        let outcome = match client {
            Some(client) => execute_effect(request.effect, &client, &request.session_id).await,
            None => RpcOutcome::Error {
                context: "effect",
                error: ClientError::Protocol(format!(
                    "connection unavailable: {}",
                    request.connection_id
                )),
            },
        };
        if tx
            .send(OutcomeEnvelope {
                tab_id: request.tab_id,
                outcome,
            })
            .is_err()
        {
            break;
        }
    }
}

pub(super) async fn forward_connection_events(
    connection_id: String,
    stream: &mut ClientEventStream,
    tx: mpsc::UnboundedSender<(String, ClientEvent)>,
) {
    loop {
        match stream.recv().await {
            Some(event) => {
                let disconnected = matches!(event, ClientEvent::Disconnected(_));
                if tx.send((connection_id.clone(), event)).is_err() {
                    break;
                }
                if disconnected {
                    break;
                }
            }
            None => {
                let _ = tx.send((connection_id.clone(), ClientEvent::Disconnected(None)));
                break;
            }
        }
    }
}

async fn wait_for_frame(target: Option<tokio::time::Instant>) {
    match target {
        Some(target) => sleep_until(target).await,
        None => std::future::pending::<()>().await,
    }
}

/// Run the shell event loop and shut down workers and forwarders on exit.
pub(crate) async fn run_shell_loop(
    session: &mut TerminalSession,
    shell: Shell,
    theme: &Theme,
    options: RunOptions,
    mouse_settings: MouseSettings,
    streams: Vec<(String, ClientEventStream)>,
) -> Result<(), TuiError> {
    let (rpc_tx, rpc_rx) = mpsc::unbounded_channel::<OutcomeEnvelope>();
    let (effect_tx, effect_rx) = mpsc::unbounded_channel::<EffectRequest>();
    let (shell_tx, shell_rx) = mpsc::unbounded_channel::<ShellOutcome>();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<(String, ClientEvent)>();

    let clients: Arc<RwLock<HashMap<String, AppClient>>> = Arc::new(RwLock::new(
        shell
            .connections
            .iter()
            .map(|connection| (connection.id.clone(), connection.client.clone()))
            .collect(),
    ));
    let mut worker = tokio::spawn(effect_worker(clients.clone(), effect_rx, rpc_tx.clone()));

    let mut forwarders = JoinSet::new();
    for (connection_id, mut stream) in streams {
        let tx = event_tx.clone();
        forwarders.spawn(async move {
            forward_connection_events(connection_id, &mut stream, tx).await;
        });
    }

    let mut term_events = TermEventStream::new();
    let mut runner = Runner {
        session,
        theme,
        shell,
        options,
        mouse_settings,
        effect_tx,
        rpc_rx,
        outcome_tx: rpc_tx,
        shell_tx,
        shell_rx,
        event_tx,
        event_rx,
        events_open: true,
        term_events: &mut term_events,
        clients,
        forwarders,
        search_tasks: JoinSet::new(),
        reconnect_tasks: JoinSet::new(),
        subscribe_tasks: JoinSet::new(),
        open_tasks: JoinSet::new(),
        unsubscribe_tasks: JoinSet::new(),
        coalescer: FrameCoalescer::new(FRAME_INTERVAL),
        start: Instant::now(),
        pending_opens: 0,
        pending_unsubscribes: 0,
        quit_requested: false,
        disconnected: false,
    };
    runner.coalescer.request_immediate(Duration::ZERO);
    let result = runner.run().await;

    runner.shutdown_sessions().await;
    abort_tasks(&mut runner.search_tasks).await;
    abort_tasks(&mut runner.subscribe_tasks).await;
    abort_tasks(&mut runner.reconnect_tasks).await;
    abort_tasks(&mut runner.open_tasks).await;
    abort_tasks(&mut runner.unsubscribe_tasks).await;
    abort_tasks(&mut runner.forwarders).await;
    drop(runner);

    if tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, &mut worker)
        .await
        .is_err()
    {
        worker.abort();
        let _ = worker.await;
    }
    result
}

async fn abort_tasks(tasks: &mut JoinSet<()>) {
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

fn duration_budget() -> Duration {
    WORKER_SHUTDOWN_TIMEOUT
}

pub(super) async fn resolve_shutdown_requests(
    clients: HashMap<String, AppClient>,
    pending_ui: Vec<(String, String, String)>,
    targets: Vec<(String, String)>,
) {
    let mut tasks: JoinSet<()> = JoinSet::new();
    for (connection_id, session_id, request_id) in pending_ui {
        let Some(client) = clients.get(&connection_id).cloned() else {
            continue;
        };
        tasks.spawn(async move {
            let _ = client
                .extension_ui_resolve(
                    &session_id,
                    &request_id,
                    ExtensionUiAction::Cancelled,
                    BTreeMap::new(),
                )
                .await;
        });
    }
    for (connection_id, session_id) in targets {
        let Some(client) = clients.get(&connection_id).cloned() else {
            continue;
        };
        tasks.spawn(async move {
            let _ = client.session_unsubscribe(&session_id).await;
        });
    }
    let deadline = duration_budget();
    let _ = tokio::time::timeout(deadline, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

pub(super) struct Runner<'a> {
    session: &'a mut TerminalSession,
    theme: &'a Theme,
    pub(super) shell: Shell,
    options: RunOptions,
    mouse_settings: MouseSettings,
    effect_tx: mpsc::UnboundedSender<EffectRequest>,
    rpc_rx: mpsc::UnboundedReceiver<OutcomeEnvelope>,
    outcome_tx: mpsc::UnboundedSender<OutcomeEnvelope>,
    pub(super) shell_tx: mpsc::UnboundedSender<ShellOutcome>,
    shell_rx: mpsc::UnboundedReceiver<ShellOutcome>,
    pub(super) event_tx: mpsc::UnboundedSender<(String, ClientEvent)>,
    event_rx: mpsc::UnboundedReceiver<(String, ClientEvent)>,
    events_open: bool,
    term_events: &'a mut TermEventStream,
    pub(super) clients: Arc<RwLock<HashMap<String, AppClient>>>,
    pub(super) forwarders: JoinSet<()>,
    search_tasks: JoinSet<()>,
    pub(super) reconnect_tasks: JoinSet<()>,
    pub(super) subscribe_tasks: JoinSet<()>,
    open_tasks: JoinSet<()>,
    unsubscribe_tasks: JoinSet<()>,
    pub(super) coalescer: FrameCoalescer,
    pub(super) start: Instant,
    pending_opens: usize,
    pending_unsubscribes: usize,
    quit_requested: bool,
    pub(super) disconnected: bool,
}

impl Runner<'_> {
    async fn run(&mut self) -> Result<(), TuiError> {
        let mut ticker = interval_at(tokio::time::Instant::now() + TICK_INTERVAL, TICK_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let frame_target = self.coalescer.next_deadline().map(|deadline| {
                let remaining = deadline.saturating_sub(self.start.elapsed());
                tokio::time::Instant::now() + remaining
            });

            tokio::select! {
                term = self.term_events.next() => {
                    match term {
                        Some(Ok(event)) => {
                            if let Some(input) = convert_event(event) {
                                self.handle_term(input)?;
                                self.coalescer.request_immediate(self.start.elapsed());
                            }
                        }
                        Some(Err(_)) | None => break Ok(()),
                    }
                }
                event = self.event_rx.recv(), if self.events_open => {
                    match event {
                        Some((connection_id, event)) => self.handle_connection_event(connection_id, event).await?,
                        None => self.events_open = false,
                    }
                }
                outcome = self.rpc_rx.recv() => {
                    match outcome {
                        Some(outcome) => self.handle_rpc_outcome(outcome)?,
                        None => break Err(TuiError::terminal("effect worker stopped")),
                    }
                }
                outcome = self.shell_rx.recv() => {
                    match outcome {
                        Some(outcome) => self.handle_shell_outcome(outcome).await?,
                        None => break Err(TuiError::terminal("shell task channel stopped")),
                    }
                }
                Some(_) = self.search_tasks.join_next(), if !self.search_tasks.is_empty() => {}
                _ = wait_for_frame(frame_target) => {}
                _ = ticker.tick() => self.handle_tick()?,
            }

            self.shell.refresh_tab_bar();
            if self.coalescer.take_due(self.start.elapsed()) {
                let session = &mut *self.session;
                let theme = self.theme;
                if let Some(tab) = self.shell.active_tab_mut() {
                    session.draw_state(&mut tab.state, theme)?;
                }
            }
            self.emit_notifications()?;
            self.flush_copy_requests()?;
            if self.quit_requested || self.shell.tabs.iter().any(|tab| tab.state.quit) {
                break Ok(());
            }
            if self.should_exit_after_close() {
                break Ok(());
            }
            if self.disconnected {
                break Err(TuiError::Client(ClientError::Disconnected));
            }
        }
    }

    fn should_exit_after_close(&self) -> bool {
        self.shell.tabs.is_empty()
            && self.pending_opens == 0
            && self.pending_unsubscribes == 0
            && !self.shell.has_watchers()
    }

    fn handle_term(&mut self, input: TermInput) -> Result<(), TuiError> {
        match input {
            TermInput::Key(key) => self.handle_key(key),
            TermInput::Resize { width, height } => {
                self.apply_term_all(TermInput::Resize { width, height })
            }
            TermInput::FocusGained => self.apply_term_all(TermInput::FocusGained),
            TermInput::FocusLost => self.apply_term_all(TermInput::FocusLost),
            TermInput::Paste(text) => self.apply_term_active(TermInput::Paste(text)),
            TermInput::Mouse(mouse) => self.apply_term_active(TermInput::Mouse(mouse)),
        }
    }

    fn apply_term_all(&mut self, input: TermInput) -> Result<(), TuiError> {
        let mut batches = Vec::new();
        for tab in &mut self.shell.tabs {
            let effects = tab.state.handle_term(input.clone());
            if !effects.is_empty() {
                batches.push(TabEffects {
                    tab_id: tab.id,
                    effects,
                });
            }
        }
        for batch in batches {
            self.dispatch_effects(batch.tab_id, batch.effects)?;
        }
        Ok(())
    }

    fn apply_term_active(&mut self, input: TermInput) -> Result<(), TuiError> {
        let Some(tab) = self.shell.active_tab_mut() else {
            return Ok(());
        };
        let tab_id = tab.id;
        let effects = tab.state.handle_term(input);
        self.dispatch_effects(tab_id, effects)
    }

    fn handle_key(&mut self, key: KeyStroke) -> Result<(), TuiError> {
        let action = self
            .shell
            .active_tab()
            .and_then(|tab| tab.state.shell_tab_action(key));
        match action {
            Some(Action::NewTab) => {
                let Some(tab) = self.shell.active_tab() else {
                    return Ok(());
                };
                let origin_tab_id = tab.id;
                let connection_id = tab.connection_id.clone();
                self.request_open_in_new_tab(
                    origin_tab_id,
                    connection_id,
                    SessionTarget::New { model: None },
                )?;
            }
            Some(Action::CloseTab) => self.handle_close_action()?,
            Some(Action::NextTab) => {
                self.shell.next_tab();
            }
            Some(Action::PreviousTab) => {
                self.shell.previous_tab();
            }
            _ => {
                let Some(tab) = self.shell.active_tab_mut() else {
                    return Ok(());
                };
                let tab_id = tab.id;
                let effects = tab.state.handle_term(TermInput::Key(key));
                self.dispatch_effects(tab_id, effects)?;
            }
        }
        Ok(())
    }

    fn handle_close_action(&mut self) -> Result<(), TuiError> {
        if self.shell.tabs.is_empty() {
            return Ok(());
        }
        let active = self.shell.active;
        let tab = &mut self.shell.tabs[active];
        if matches!(tab.state.modals.top(), Some(Modal::CloseTabConfirm { .. })) {
            return Ok(());
        }
        if tab.state.session_busy() {
            tab.state.modals.push(Modal::CloseTabConfirm {
                selected: CloseTabChoice::CancelRunAndClose,
            });
            self.coalescer.request_immediate(self.start.elapsed());
            return Ok(());
        }
        let tab_id = tab.id;
        self.close_tab(tab_id, None)
    }

    fn close_tab(&mut self, tab_id: u64, choice: Option<CloseTabChoice>) -> Result<(), TuiError> {
        let Some(index) = self.shell.tab_index_by_id(tab_id) else {
            return Ok(());
        };
        let busy = self.shell.tabs[index].state.session_busy();
        let connection_id = self.shell.tabs[index].connection_id.clone();
        let session_id = self.shell.tabs[index].state.session_id.clone();
        self.shell.remove_tab(tab_id);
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

    fn request_open_in_new_tab(
        &mut self,
        origin_tab_id: u64,
        connection_id: String,
        target: SessionTarget,
    ) -> Result<(), TuiError> {
        if let SessionTarget::Resume(session_id) = &target {
            self.shell.drop_watcher(&connection_id, session_id);
            if self.shell.focus_session(&connection_id, session_id) {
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
                result,
            });
        });
    }

    fn spawn_unsubscribe(&mut self, task: UnsubscribeTask) {
        let client = if self
            .shell
            .connection_effect_error(&task.connection_id)
            .is_none()
        {
            self.shell.connection_client(&task.connection_id)
        } else {
            None
        };
        let tx = self.shell_tx.clone();
        self.pending_unsubscribes += 1;
        self.unsubscribe_tasks.spawn(async move {
            let outcome = execute_unsubscribe(client.as_ref(), task).await;
            let _ = tx.send(ShellOutcome::Unsubscribe(outcome));
        });
    }

    pub(super) fn apply_shell_event_result(
        &mut self,
        routed: ShellEventResult,
    ) -> Result<(), TuiError> {
        for batch in routed.effects {
            self.dispatch_effects(batch.tab_id, batch.effects)?;
        }
        for task in routed.unsubscribe_tasks {
            self.spawn_unsubscribe(task);
        }
        if routed.changed {
            self.coalescer.request(self.start.elapsed());
        }
        Ok(())
    }

    fn handle_rpc_outcome(&mut self, envelope: OutcomeEnvelope) -> Result<(), TuiError> {
        let tab_id = envelope.tab_id;
        let Some(index) = self.shell.tab_index_by_id(tab_id) else {
            return Ok(());
        };
        let active = self.shell.active;
        let was_switch = matches!(
            &envelope.outcome,
            RpcOutcome::Opened(_) | RpcOutcome::Reloaded(_)
        );
        let is_subagent_history = matches!(&envelope.outcome, RpcOutcome::SubagentHistory { .. });
        let effects = {
            let tab = &mut self.shell.tabs[index];
            let mut effects = tab.state.apply_rpc(envelope.outcome);
            if was_switch {
                tab.pending_switches = tab.pending_switches.saturating_sub(1);
                while let Some(params) = tab.buffered_events.pop_front() {
                    effects.extend(tab.state.handle_session_event(&params));
                }
            }
            if index != active && !is_subagent_history {
                tab.unread = true;
            }
            effects
        };
        if was_switch {
            let connection_id = self.shell.tabs[index].connection_id.clone();
            let session_id = self.shell.tabs[index].state.session_id.clone();
            self.shell.drop_watcher(&connection_id, &session_id);
        }
        self.shell.refresh_tab_bar();
        self.dispatch_effects(tab_id, effects)?;
        self.coalescer.request(self.start.elapsed());
        Ok(())
    }

    async fn handle_shell_outcome(&mut self, outcome: ShellOutcome) -> Result<(), TuiError> {
        match outcome {
            ShellOutcome::OpenTab {
                origin_tab_id,
                connection_id,
                result,
            } => {
                self.pending_opens = self.pending_opens.saturating_sub(1);
                match result {
                    Ok(opened) => self.add_tab_from_opened(&connection_id, opened)?,
                    Err(error) => self.report_open_tab_error(origin_tab_id, error)?,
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
            ShellOutcome::Resubscribed(outcome) => self.handle_resubscribed(*outcome)?,
        }
        Ok(())
    }

    fn add_tab_from_opened(
        &mut self,
        connection_id: &str,
        opened: OpenedSession,
    ) -> Result<(), TuiError> {
        let session_id = opened.session_id.clone();
        self.shell.drop_watcher(connection_id, &session_id);
        if let Some(index) = self.shell.tab_for_session(connection_id, &session_id) {
            self.shell.set_active(index);
            self.coalescer.request_immediate(self.start.elapsed());
            return Ok(());
        }
        let Some(connection) = self.shell.connection(connection_id) else {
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
            disconnected,
            resubscribing: false,
            pending_switches: 0,
            buffered_events: VecDeque::new(),
            copy_requests: VecDeque::new(),
        });
        self.shell.set_active(new_index);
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
        }
        self.shell.refresh_tab_bar();
        self.dispatch_effects(origin_tab_id, effects)?;
        self.coalescer.request(self.start.elapsed());
        Ok(())
    }

    fn handle_tick(&mut self) -> Result<(), TuiError> {
        let mut batches = Vec::new();
        for tab in &mut self.shell.tabs {
            let effects = tab.state.handle_tick();
            if !effects.is_empty() {
                batches.push(TabEffects {
                    tab_id: tab.id,
                    effects,
                });
            }
        }
        let search_due = !batches.is_empty();
        for batch in batches {
            self.dispatch_effects(batch.tab_id, batch.effects)?;
        }
        let tasks = self.shell.due_watcher_tasks();
        for task in tasks {
            self.spawn_unsubscribe(task);
        }
        let active_busy = self
            .shell
            .active_tab()
            .is_some_and(|tab| tab.state.activity.is_busy());
        if active_busy || search_due {
            self.coalescer.request(self.start.elapsed());
        }
        Ok(())
    }

    pub(super) fn dispatch_effects(
        &mut self,
        tab_id: u64,
        effects: Vec<Effect>,
    ) -> Result<(), TuiError> {
        for effect in effects {
            let Some(index) = self.shell.tab_index_by_id(tab_id) else {
                continue;
            };
            match effect {
                Effect::Quit => {
                    self.quit_requested = true;
                }
                Effect::OpenSessionInNewTab { target } => {
                    let connection_id = self.shell.tabs[index].connection_id.clone();
                    self.request_open_in_new_tab(tab_id, connection_id, target)?;
                }
                Effect::CloseTab { choice } => {
                    self.close_tab(tab_id, Some(choice))?;
                }
                Effect::SetTerminalMode(mode) => self.apply_set_terminal_mode(tab_id, mode)?,
                Effect::Suspend => {
                    self.session.suspend()?;
                    let (width, height) = self.session.size()?;
                    for tab in &mut self.shell.tabs {
                        tab.state.set_viewport(width as usize, height as usize);
                    }
                    self.coalescer.request_immediate(self.start.elapsed());
                }
                Effect::OpenExternalEditor => {
                    self.open_external_editor(tab_id)?;
                }
                Effect::OpenSession { target } => {
                    let connection_id = self.shell.tabs[index].connection_id.clone();
                    if let SessionTarget::Resume(session_id) = &target {
                        if let Some(existing) =
                            self.shell.tab_for_session(&connection_id, session_id)
                            && existing != index
                        {
                            self.shell.drop_watcher(&connection_id, session_id);
                            self.shell.set_active(existing);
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
                        Effect::OpenSession { target },
                    )?;
                }
                Effect::ReloadTranscript => {
                    let connection_id = self.shell.tabs[index].connection_id.clone();
                    let session_id = self.shell.tabs[index].state.session_id.clone();
                    self.shell.drop_watcher(&connection_id, &session_id);
                    self.shell.tabs[index].pending_switches += 1;
                    self.send_effect(tab_id, connection_id, session_id, Effect::ReloadTranscript)?;
                }
                Effect::FileSearch { .. } | Effect::FileSearchCancel { .. } => {
                    let connection_id = self.shell.tabs[index].connection_id.clone();
                    let session_id = self.shell.tabs[index].state.session_id.clone();
                    if let Some(error) = self.shell.tab_effect_error(tab_id, &connection_id) {
                        let outcome = failure_outcome(effect, &session_id, error);
                        self.outcome_tx
                            .send(OutcomeEnvelope { tab_id, outcome })
                            .map_err(|_| TuiError::terminal("effect worker stopped"))?;
                    } else {
                        self.spawn_search_effect(tab_id, &connection_id, effect);
                    }
                }
                Effect::CopySelection(text) => {
                    self.shell.tabs[index].copy_requests.push_back(text);
                    self.coalescer.request_immediate(self.start.elapsed());
                }
                other => {
                    let connection_id = self.shell.tabs[index].connection_id.clone();
                    let session_id = self.shell.tabs[index].state.session_id.clone();
                    self.send_effect(tab_id, connection_id, session_id, other)?;
                }
            }
        }
        Ok(())
    }

    fn apply_set_terminal_mode(&mut self, tab_id: u64, mode: TerminalMode) -> Result<(), TuiError> {
        let blocked = match self.shell.active_tab() {
            Some(tab) => {
                !tab.state.modals.is_empty()
                    || tab.state.running
                    || tab.state.transcript.has_unfinalized_cells()
            }
            None => true,
        };
        let owner = self
            .shell
            .tab_index_by_id(tab_id)
            .and_then(|index| self.shell.tabs.get_mut(index));
        if blocked {
            if let Some(tab) = owner {
                tab.state.status_hint =
                    Some("cannot switch display mode during a dialog or active turn".to_string());
            }
            self.coalescer.request_immediate(self.start.elapsed());
            return Ok(());
        }
        match self.session.set_mode(mode) {
            Ok(()) => {
                let terminal_mode = self.session.mode();
                for tab in &mut self.shell.tabs {
                    tab.state.terminal_mode = terminal_mode;
                    tab.state.clear_selection();
                }
                if let Some(tab) = self
                    .shell
                    .tab_index_by_id(tab_id)
                    .and_then(|index| self.shell.tabs.get_mut(index))
                {
                    tab.state.status_hint = None;
                }
            }
            Err(error) => {
                if let Some(tab) = self
                    .shell
                    .tab_index_by_id(tab_id)
                    .and_then(|index| self.shell.tabs.get_mut(index))
                {
                    tab.state.status_hint = Some(format!("failed to switch display mode: {error}"));
                }
            }
        }
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    fn open_external_editor(&mut self, tab_id: u64) -> Result<(), TuiError> {
        let initial = match self.shell.tab_index_by_id(tab_id) {
            Some(index) => self.shell.tabs[index].state.composer.expanded_text(),
            None => return Ok(()),
        };
        self.session.restore()?;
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
            Some(index) => self.shell.tabs[index]
                .state
                .apply_external_editor_result(result),
            None => Vec::new(),
        };
        if !effects.is_empty() {
            self.dispatch_effects(tab_id, effects)?;
        }
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    fn send_effect(
        &self,
        tab_id: u64,
        connection_id: String,
        session_id: String,
        effect: Effect,
    ) -> Result<(), TuiError> {
        if let Some(error) = self.shell.tab_effect_error(tab_id, &connection_id) {
            let outcome = failure_outcome(effect, &session_id, error);
            return self
                .outcome_tx
                .send(OutcomeEnvelope { tab_id, outcome })
                .map_err(|_| TuiError::terminal("effect worker stopped"));
        }
        self.effect_tx
            .send(EffectRequest {
                tab_id,
                connection_id,
                session_id,
                effect,
            })
            .map_err(|_| TuiError::terminal("effect worker stopped"))
    }

    fn spawn_search_effect(&mut self, tab_id: u64, connection_id: &str, effect: Effect) {
        let connection_id = connection_id.to_string();
        let client = self.shell.connection_client(&connection_id);
        let tx = self.outcome_tx.clone();
        match effect {
            Effect::FileSearch { search_id, query } => {
                self.search_tasks.spawn(async move {
                    let result = match client {
                        Some(client) => client.files_search(&search_id, &query, None).await,
                        None => Err(ClientError::Protocol(format!(
                            "connection unavailable: {connection_id}"
                        ))),
                    };
                    let _ = tx.send(OutcomeEnvelope {
                        tab_id,
                        outcome: RpcOutcome::FileSearch {
                            search_id,
                            query,
                            result,
                        },
                    });
                });
            }
            Effect::FileSearchCancel { search_id } => {
                self.search_tasks.spawn(async move {
                    let result = match client {
                        Some(client) => client.files_search_cancel(&search_id).await,
                        None => Err(ClientError::Protocol(format!(
                            "connection unavailable: {connection_id}"
                        ))),
                    };
                    let _ = tx.send(OutcomeEnvelope {
                        tab_id,
                        outcome: RpcOutcome::FileSearchCancelled { search_id, result },
                    });
                });
            }
            _ => {}
        }
    }

    /// Resolve pending extension UI requests and unsubscribe open sessions on
    /// shutdown using the live clients for each connection.
    async fn shutdown_sessions(&mut self) {
        let targets = self.shell.session_cleanup_targets();
        let mut pending_ui: Vec<(String, String, String)> = Vec::new();
        for tab in &self.shell.tabs {
            for (request_id, pending) in &tab.state.pending_extension_ui {
                pending_ui.push((
                    tab.connection_id.clone(),
                    pending.session_id.clone(),
                    request_id.clone(),
                ));
            }
        }
        let clients = self.clients.read().await.clone();
        resolve_shutdown_requests(clients, pending_ui, targets).await;
    }

    fn emit_notifications(&mut self) -> Result<(), TuiError> {
        let notifications: Vec<_> = self
            .shell
            .tabs
            .iter_mut()
            .flat_map(|tab| tab.state.take_notifications())
            .collect();
        for notification in notifications {
            self.session
                .notify(&notification.title, &notification.body)?;
        }
        Ok(())
    }

    fn flush_copy_requests(&mut self) -> Result<(), TuiError> {
        let elapsed = self.start.elapsed();
        let session = &mut *self.session;
        let coalescer = &mut self.coalescer;
        for tab in &mut self.shell.tabs {
            drain_copy_requests(
                &mut tab.state,
                &mut tab.copy_requests,
                coalescer,
                elapsed,
                |text| session.copy_to_clipboard(text),
            )?;
        }
        Ok(())
    }
}
