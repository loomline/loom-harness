//! Event loop for the multi-tab shell runner.

mod dispatch;
mod scheduler;
#[cfg(test)]
mod scheduler_tests;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{EventStream as TermEventStream, KeyCode, KeyModifiers};
use futures::StreamExt;
use loom_app_client::{
    AppClient, ClientError, ClientEvent, EventStream as ClientEventStream, ExtensionUiAction,
    SessionSubscribeResult,
};
use ratatui::widgets::Paragraph;
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval_at, sleep_until};

use crate::action::Action;
use crate::app::{Effect, OpenedSession, RpcOutcome, SessionTarget};
use crate::error::TuiError;
use crate::frame::FrameCoalescer;
use crate::input::{KeyStroke, TermInput, convert_event};
use crate::mouse::MouseSettings;
use crate::paste_burst::{PasteBurst, PasteBurstAction};
use crate::term::{TerminalMode, TerminalSession};
use crate::theme::Theme;

use super::shell::{Shell, ShellEventResult, TabEffects, UnsubscribeOutcome};
use super::{
    FRAME_INTERVAL, RunOptions, TICK_INTERVAL, WORKER_SHUTDOWN_TIMEOUT, drain_copy_requests,
};
use scheduler::EffectScheduler;

const CLOSING_SESSION_TEXT: &str = "Closing session... press Ctrl+C or Ctrl+D to exit";
const INLINE_RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
const INLINE_REFLOW_DEBOUNCE: Duration = Duration::from_millis(75);

#[derive(Debug, Default)]
pub(super) struct InlineResizeDebounce {
    due: Option<Duration>,
}

impl InlineResizeDebounce {
    pub(super) fn schedule(&mut self, now: Duration) -> Duration {
        let deadline = now.saturating_add(INLINE_RESIZE_DEBOUNCE);
        self.due = Some(deadline);
        deadline
    }

    pub(super) fn next_deadline(&self) -> Option<Duration> {
        self.due
    }

    pub(super) fn take_due(&mut self, now: Duration) -> bool {
        match self.due {
            Some(deadline) if deadline <= now => {
                self.due = None;
                true
            }
            _ => false,
        }
    }
}

fn should_debounce_resize(mode: TerminalMode, input: &TermInput) -> bool {
    mode == TerminalMode::Inline && matches!(input, TermInput::Resize { .. })
}

pub(in crate::run) fn should_exit_after_close_state(
    shell: &Shell,
    pending_opens: usize,
    pending_unsubscribes: usize,
) -> bool {
    shell.tabs.is_empty()
        && pending_opens == 0
        && pending_unsubscribes == 0
        && !shell.has_watchers()
}

pub(in crate::run) fn zero_tab_draining_key_requests_exit(key: KeyStroke) -> bool {
    key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('c' | 'd'))
}

pub(super) struct EffectRequest {
    pub(super) tab_id: u64,
    pub(super) connection_id: String,
    pub(super) session_id: String,
    pub(super) workspace: Option<std::path::PathBuf>,
    pub(super) effect: Effect,
}

pub(super) struct OutcomeEnvelope {
    pub(super) tab_id: u64,
    pub(super) connection_id: String,
    pub(super) read_only_open: bool,
    pub(super) outcome: RpcOutcome,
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
        read_only: bool,
        result: Result<OpenedSession, ClientError>,
    },
    Unsubscribe(UnsubscribeOutcome),
    Reconnected(ReconnectedOutcome),
    Resubscribed(Box<ResubscribeOutcome>),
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

#[cfg(unix)]
struct ShutdownSignals {
    sigterm: Option<tokio::signal::unix::Signal>,
    sighup: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl ShutdownSignals {
    fn register() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            sigterm: signal(SignalKind::terminate()).ok(),
            sighup: signal(SignalKind::hangup()).ok(),
        }
    }

    async fn wait(&mut self) -> &'static str {
        loop {
            match (&mut self.sigterm, &mut self.sighup) {
                (Some(term), Some(hup)) => tokio::select! {
                    sig = term.recv() => {
                        if sig.is_some() {
                            return "SIGTERM";
                        }
                        self.sigterm = None;
                    }
                    sig = hup.recv() => {
                        if sig.is_some() {
                            return "SIGHUP";
                        }
                        self.sighup = None;
                    }
                },
                (Some(term), None) => {
                    if term.recv().await.is_some() {
                        return "SIGTERM";
                    }
                    self.sigterm = None;
                }
                (None, Some(hup)) => {
                    if hup.recv().await.is_some() {
                        return "SIGHUP";
                    }
                    self.sighup = None;
                }
                (None, None) => std::future::pending().await,
            }
        }
    }
}

#[cfg(not(unix))]
struct ShutdownSignals;

#[cfg(not(unix))]
impl ShutdownSignals {
    fn register() -> Self {
        Self
    }

    async fn wait(&mut self) -> &'static str {
        std::future::pending().await
    }
}

/// Run the shell event loop and shut down workers and forwarders on exit.
#[derive(Debug, Default)]
pub(super) struct InlineReflowState {
    due: Option<Duration>,
    pending: bool,
    last_width: Option<u16>,
}

impl InlineReflowState {
    pub(super) fn note_resize(&mut self, width: u16, now: Duration, enabled: bool) {
        let changed = self.last_width.is_some_and(|prev| prev != width);
        self.last_width = Some(width);
        if changed && enabled {
            self.pending = true;
            self.due = Some(now.saturating_add(INLINE_REFLOW_DEBOUNCE));
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Duration> {
        self.due
    }

    pub(super) fn take_ready(&mut self, now: Duration, streaming: bool) -> bool {
        if !self.pending || streaming {
            return false;
        }
        match self.due {
            Some(deadline) if deadline <= now => {
                self.due = None;
                self.pending = false;
                true
            }
            None => {
                self.pending = false;
                true
            }
            Some(_) => false,
        }
    }
}

pub(crate) async fn run_shell_loop(
    session: &mut TerminalSession,
    shell: Shell,
    theme: &Theme,
    options: RunOptions,
    mouse_settings: MouseSettings,
    streams: Vec<(String, ClientEventStream)>,
) -> (Result<(), TuiError>, Option<String>, bool) {
    let (rpc_tx, rpc_rx) = mpsc::unbounded_channel::<OutcomeEnvelope>();
    let (shell_tx, shell_rx) = mpsc::unbounded_channel::<ShellOutcome>();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<(String, ClientEvent)>();

    let clients: Arc<RwLock<HashMap<String, AppClient>>> = Arc::new(RwLock::new(
        shell
            .connections
            .iter()
            .map(|connection| (connection.id.clone(), connection.client.clone()))
            .collect(),
    ));
    let effects = EffectScheduler::new(clients.clone(), rpc_tx.clone());

    let mut forwarders = JoinSet::new();
    for (connection_id, mut stream) in streams {
        let tx = event_tx.clone();
        forwarders.spawn(async move {
            forward_connection_events(connection_id, &mut stream, tx).await;
        });
    }

    let initial_width = session.size().ok().map(|(w, _)| w);
    let mut term_events = TermEventStream::new();
    let mut runner = Runner {
        session,
        theme,
        shell,
        options,
        mouse_settings,
        effects,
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
        inline_resize: InlineResizeDebounce::default(),
        inline_reflow: InlineReflowState {
            last_width: initial_width,
            ..InlineReflowState::default()
        },
        paste_burst: PasteBurst::new(),
        start: Instant::now(),
        pending_opens: 0,
        pending_unsubscribes: 0,
        quit_requested: false,
        disconnected: false,
    };
    runner.coalescer.request_immediate(Duration::ZERO);
    let result = runner.run().await;
    let exit_session_id = runner
        .shell
        .active_tab()
        .map(|tab| tab.state.session_id.clone());
    let exited_fullscreen = runner.session.mode() == TerminalMode::Fullscreen;

    runner.shutdown_sessions().await;
    abort_tasks(&mut runner.search_tasks).await;
    abort_tasks(&mut runner.subscribe_tasks).await;
    abort_tasks(&mut runner.reconnect_tasks).await;
    abort_tasks(&mut runner.open_tasks).await;
    abort_tasks(&mut runner.unsubscribe_tasks).await;
    abort_tasks(&mut runner.forwarders).await;
    let effects = runner.into_effects();
    effects.shutdown(WORKER_SHUTDOWN_TIMEOUT).await;
    (result, exit_session_id, exited_fullscreen)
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
    pub(super) session: &'a mut TerminalSession,
    pub(super) theme: &'a Theme,
    pub(super) shell: Shell,
    pub(super) options: RunOptions,
    pub(super) mouse_settings: MouseSettings,
    pub(super) effects: EffectScheduler,
    pub(super) rpc_rx: mpsc::UnboundedReceiver<OutcomeEnvelope>,
    pub(super) outcome_tx: mpsc::UnboundedSender<OutcomeEnvelope>,
    pub(super) shell_tx: mpsc::UnboundedSender<ShellOutcome>,
    pub(super) shell_rx: mpsc::UnboundedReceiver<ShellOutcome>,
    pub(super) event_tx: mpsc::UnboundedSender<(String, ClientEvent)>,
    pub(super) event_rx: mpsc::UnboundedReceiver<(String, ClientEvent)>,
    pub(super) events_open: bool,
    pub(super) term_events: &'a mut TermEventStream,
    pub(super) clients: Arc<RwLock<HashMap<String, AppClient>>>,
    pub(super) forwarders: JoinSet<()>,
    pub(super) search_tasks: JoinSet<()>,
    pub(super) reconnect_tasks: JoinSet<()>,
    pub(super) subscribe_tasks: JoinSet<()>,
    pub(super) open_tasks: JoinSet<()>,
    pub(super) unsubscribe_tasks: JoinSet<()>,
    pub(super) coalescer: FrameCoalescer,
    pub(super) inline_resize: InlineResizeDebounce,
    pub(super) inline_reflow: InlineReflowState,
    pub(super) paste_burst: PasteBurst,
    pub(super) start: Instant,
    pub(super) pending_opens: usize,
    pub(super) pending_unsubscribes: usize,
    pub(super) quit_requested: bool,
    pub(super) disconnected: bool,
}

impl Runner<'_> {
    /// Release the terminal borrow and every runner channel, keeping only the
    /// effect scheduler for a bounded shutdown.
    fn into_effects(self) -> EffectScheduler {
        self.effects
    }

    async fn run(&mut self) -> Result<(), TuiError> {
        self.dispatch_initial_commands()?;
        let mut shutdown_signals = ShutdownSignals::register();
        let mut ticker = interval_at(tokio::time::Instant::now() + TICK_INTERVAL, TICK_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let now = self.start.elapsed();
            let frame_target = self.coalescer.next_deadline().map(|deadline| {
                let remaining = deadline.saturating_sub(now);
                tokio::time::Instant::now() + remaining
            });
            let resize_target = self.inline_resize.next_deadline().map(|deadline| {
                let remaining = deadline.saturating_sub(now);
                tokio::time::Instant::now() + remaining
            });
            let reflow_target = self.inline_reflow.next_deadline().map(|deadline| {
                let remaining = deadline.saturating_sub(now);
                tokio::time::Instant::now() + remaining
            });
            let paste_target = self.paste_burst.next_deadline().map(|deadline| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::time::Instant::now() + remaining
            });

            tokio::select! {
                sig = shutdown_signals.wait() => {
                    tracing::info!(signal = sig, "received termination signal; restoring terminal");
                    break Ok(());
                }
                term = self.term_events.next() => {
                    match term {
                        Some(Ok(event)) => {
                            if let Some(input) = convert_event(event) {
                                let debounce = should_debounce_resize(self.session.mode(), &input);
                                let resize_width = match input {
                                    TermInput::Resize { width, .. } => Some(width),
                                    _ => None,
                                };
                                self.handle_term(input)?;
                                let elapsed = self.start.elapsed();
                                if let Some(w) = resize_width
                                    && self.session.mode() == TerminalMode::Inline
                                {
                                    let enabled = self.shell.active_tab().is_some_and(|tab| {
                                        tab.state
                                            .inline_reflow_mode
                                            .should_reflow(self.session.capability_profile())
                                    });
                                    self.inline_reflow.note_resize(w, elapsed, enabled);
                                }
                                if debounce {
                                    self.inline_resize.schedule(elapsed);
                                } else {
                                    self.coalescer.request_immediate(elapsed);
                                }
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
                Some(_) = self.effects.join_next(), if self.effects.has_tasks() => {}
                _ = wait_for_frame(frame_target) => {}
                _ = wait_for_frame(resize_target) => {
                    let elapsed = self.start.elapsed();
                    if self.inline_resize.take_due(elapsed) {
                        self.coalescer.request_immediate(elapsed);
                    }
                }
                _ = wait_for_frame(reflow_target) => {
                    self.coalescer.request_immediate(self.start.elapsed());
                }
                _ = wait_for_frame(paste_target) => {
                    self.flush_due_paste_burst()?;
                    self.coalescer.request_immediate(self.start.elapsed());
                }
                _ = ticker.tick() => self.handle_tick()?,
            }

            let elapsed = self.start.elapsed();
            if self.inline_resize.take_due(elapsed) {
                self.coalescer.request_immediate(elapsed);
            }
            if self.session.mode() == TerminalMode::Inline {
                let streaming = self.shell.active_tab().is_some_and(|tab| {
                    tab.state.running || tab.state.transcript.has_unfinalized_cells()
                });
                if self.inline_reflow.take_ready(elapsed, streaming) {
                    let session = &mut *self.session;
                    let base_theme = *self.theme;
                    if let Some(tab) = self.shell.active_tab_mut() {
                        let effective = tab.state.resolved_theme(base_theme);
                        session.reflow_inline(&mut tab.state, &effective)?;
                    }
                }
            }
            self.flush_preferences_if_dirty();
            if let Some(tab) = self.shell.active_tab() {
                self.session.emit_program_status(&tab.state)?;
            }
            self.shell.refresh_tab_bar();
            if self.coalescer.take_due(elapsed) {
                let session = &mut *self.session;
                let base_theme = *self.theme;
                if let Some(tab) = self.shell.active_tab_mut() {
                    let advanced = tab
                        .state
                        .transcript
                        .advance_reveal(std::time::Instant::now());
                    let effective = tab.state.resolved_theme(base_theme);
                    session.draw_state(&mut tab.state, &effective)?;
                    if tab.state.transcript.has_pending_reveal() {
                        let now = std::time::Instant::now();
                        let elapsed = now.saturating_duration_since(self.start);
                        if advanced {
                            self.coalescer.request(elapsed);
                        } else if let Some(wakeup) = tab.state.transcript.next_reveal_wakeup() {
                            let remaining = wakeup.saturating_duration_since(now);
                            self.coalescer.request_at(elapsed.saturating_add(remaining));
                        }
                    }
                } else if session.mode() == TerminalMode::Fullscreen {
                    session.draw(|frame| {
                        let text = Paragraph::new(CLOSING_SESSION_TEXT).style(base_theme.dim);
                        frame.render_widget(text, frame.area());
                    })?;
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

    pub(super) fn dispatch_initial_commands(&mut self) -> Result<(), TuiError> {
        let commands = std::mem::take(&mut self.options.initial_commands);
        if commands.is_empty() {
            return Ok(());
        }
        let Some(tab) = self.shell.active_tab_mut() else {
            return Ok(());
        };
        let tab_id = tab.id;
        let mut effects = Vec::new();
        for command in commands {
            effects.extend(tab.state.submit_command(&command));
        }
        if !effects.is_empty() {
            self.dispatch_effects(tab_id, effects)?;
            self.coalescer.request_immediate(self.start.elapsed());
        }
        Ok(())
    }

    fn should_exit_after_close(&self) -> bool {
        should_exit_after_close_state(&self.shell, self.pending_opens, self.pending_unsubscribes)
    }

    fn handle_term(&mut self, input: TermInput) -> Result<(), TuiError> {
        match input {
            TermInput::Key(key) => self.handle_key(key),
            TermInput::Resize { width, height } => {
                self.apply_term_all(TermInput::Resize { width, height })
            }
            TermInput::FocusGained => self.apply_term_all(TermInput::FocusGained),
            TermInput::FocusLost => self.apply_term_all(TermInput::FocusLost),
            TermInput::Paste(text) => {
                self.flush_pending_paste_burst()?;
                self.apply_term_active(TermInput::Paste(text))
            }
            TermInput::Mouse(mouse) => {
                self.flush_pending_paste_burst()?;
                if mouse.action == crate::input::MouseAction::Down(crate::input::MouseButton::Left)
                    && let Some(tab) = self.shell.active_tab()
                    && tab.state.modals.is_empty()
                    && tab.state.terminal_mode == TerminalMode::Fullscreen
                    && let Some(target_index) =
                        tab.state.tab_bar_mouse_click(mouse.column, mouse.row)
                {
                    self.shell.set_active(target_index);
                    self.coalescer.request_immediate(self.start.elapsed());
                    return Ok(());
                }
                self.apply_term_active(TermInput::Mouse(mouse))
            }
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
        if self.shell.tabs.is_empty() {
            let _ = self.paste_burst.flush();
            if zero_tab_draining_key_requests_exit(key) {
                self.quit_requested = true;
            }
            return Ok(());
        }
        let action = self
            .shell
            .active_tab()
            .and_then(|tab| tab.state.shell_tab_action(key));
        if matches!(
            action,
            Some(
                Action::NewTab
                    | Action::CloseTab
                    | Action::NextTab
                    | Action::PreviousTab
                    | Action::SelectTab(_)
            )
        ) {
            self.flush_pending_paste_burst()?;
        }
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
            Some(Action::SelectTab(index)) => {
                self.shell.set_active(index);
            }
            _ => {
                let use_paste_burst = self.shell.active_tab().is_some_and(|tab| {
                    tab.state.modals.is_empty()
                        && !tab.state.search.is_active()
                        && !tab.state.history_search.is_active()
                        && !tab.state.agent_strip.focused
                        && !(tab.state.vim.enabled()
                            && tab.state.vim.mode() != crate::vim::VimMode::Insert)
                });
                if !use_paste_burst {
                    self.flush_pending_paste_burst()?;
                    return self.dispatch_active_key(key);
                }
                let action = self.paste_burst.on_key(key, Instant::now());
                self.apply_paste_burst_action(action)?;
            }
        }
        Ok(())
    }

    fn dispatch_active_key(&mut self, key: KeyStroke) -> Result<(), TuiError> {
        let Some(tab) = self.shell.active_tab_mut() else {
            return Ok(());
        };
        let tab_id = tab.id;
        let effects = tab.state.handle_term(TermInput::Key(key));
        self.dispatch_effects(tab_id, effects)
    }

    fn apply_paste_burst_action(&mut self, action: PasteBurstAction) -> Result<(), TuiError> {
        match action {
            PasteBurstAction::Buffered => Ok(()),
            PasteBurstAction::PassThrough(key) => self.dispatch_active_key(key),
            PasteBurstAction::FlushPaste(text) => self.apply_term_active(TermInput::Paste(text)),
            PasteBurstAction::FlushKeys(keys) => {
                for key in keys {
                    self.dispatch_active_key(key)?;
                }
                Ok(())
            }
            PasteBurstAction::FlushPasteThenKey(text, key) => {
                self.apply_term_active(TermInput::Paste(text))?;
                self.dispatch_active_key(key)
            }
            PasteBurstAction::FlushKeysThenKey(keys, key) => {
                for buffered in keys {
                    self.dispatch_active_key(buffered)?;
                }
                self.dispatch_active_key(key)
            }
        }
    }

    fn flush_due_paste_burst(&mut self) -> Result<(), TuiError> {
        if let Some(action) = self.paste_burst.on_tick(Instant::now()) {
            self.apply_paste_burst_action(action)?;
        }
        Ok(())
    }

    fn flush_pending_paste_burst(&mut self) -> Result<(), TuiError> {
        if let Some(action) = self.paste_burst.flush() {
            self.apply_paste_burst_action(action)?;
        }
        Ok(())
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

    fn handle_tick(&mut self) -> Result<(), TuiError> {
        self.flush_due_paste_burst()?;
        let mut batches = Vec::new();
        let mut vim_flushed = false;
        let mut reveal_advanced = false;
        for tab in &mut self.shell.tabs {
            let had_escape_pending = tab.state.vim.has_escape_pending();
            let (effects, changed_reveal) = tab.state.handle_tick_reporting_reveal();
            reveal_advanced |= changed_reveal;
            if had_escape_pending && !tab.state.vim.has_escape_pending() {
                vim_flushed = true;
            }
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
        let now = std::time::Instant::now();
        let elapsed = now.saturating_duration_since(self.start);
        let active_busy = self
            .shell
            .active_tab()
            .is_some_and(|tab| tab.state.activity.is_busy());
        if active_busy || search_due || vim_flushed || reveal_advanced {
            self.coalescer.request(elapsed);
        } else if let Some(wakeup) = self
            .shell
            .active_tab()
            .filter(|tab| tab.state.transcript.has_pending_reveal())
            .and_then(|tab| tab.state.transcript.next_reveal_wakeup())
        {
            let remaining = wakeup.saturating_duration_since(now);
            self.coalescer.request_at(elapsed.saturating_add(remaining));
        }
        Ok(())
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

    fn flush_preferences_if_dirty(&mut self) {
        let mut dirty_snapshot = None;
        for tab in &mut self.shell.tabs {
            if tab.state.take_preferences_dirty() {
                dirty_snapshot = Some(tab.state.snapshot_preferences());
            }
        }
        if let Some(prefs) = dirty_snapshot
            && let Some(store) = &self.options.preferences_store
        {
            store.save(&prefs);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_resize_debounce_pushes_deadline_until_quiet() {
        let mut debounce = InlineResizeDebounce::default();
        assert_eq!(debounce.next_deadline(), None);
        assert_eq!(
            debounce.schedule(Duration::from_millis(10)),
            Duration::from_millis(70)
        );
        assert!(!debounce.take_due(Duration::from_millis(50)));
        assert_eq!(
            debounce.schedule(Duration::from_millis(50)),
            Duration::from_millis(110)
        );
        assert!(!debounce.take_due(Duration::from_millis(109)));
        assert!(debounce.take_due(Duration::from_millis(110)));
        assert!(!debounce.take_due(Duration::from_millis(200)));

        let resize = TermInput::Resize {
            width: 80,
            height: 24,
        };
        assert!(should_debounce_resize(TerminalMode::Inline, &resize));
        assert!(!should_debounce_resize(TerminalMode::Fullscreen, &resize));
        assert!(!should_debounce_resize(
            TerminalMode::Inline,
            &TermInput::FocusGained
        ));
    }

    #[tokio::test]
    async fn shutdown_signals_register_without_error() {
        let _signals = ShutdownSignals::register();
        #[cfg(unix)]
        {
            assert!(_signals.sigterm.is_some());
            assert!(_signals.sighup.is_some());
        }
    }

    #[test]
    fn initial_commands_dispatch_in_order_without_touching_composer() {
        use crate::app::{AppState, Effect};
        use loom_app_client::{
            CommandInfo, CommandKind, CommandOutputAction, SessionInfo, SessionStatus, Snapshot,
        };

        let snapshot = Snapshot {
            session_id: "s1".to_string(),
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
        };
        let mut state = AppState::from_snapshot(&snapshot);
        state.set_commands(vec![
            CommandInfo {
                name: "alpha".to_string(),
                description: "first".to_string(),
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
                aliases: Vec::new(),
                has_completions: false,
                keybinding_hint: None,
            },
            CommandInfo {
                name: "beta".to_string(),
                description: "second".to_string(),
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
                aliases: Vec::new(),
                has_completions: false,
                keybinding_hint: None,
            },
        ]);

        let mut options = RunOptions::new(SessionTarget::New { model: None })
            .with_initial_commands(["/alpha", "beta arg1"]);
        assert_eq!(options.initial_commands, vec!["/alpha", "beta arg1"]);
        let taken = std::mem::take(&mut options.initial_commands);
        assert!(options.initial_commands.is_empty());

        let mut effects = Vec::new();
        for cmd in taken {
            effects.extend(state.submit_command(&cmd));
        }
        assert!(state.composer.expanded_text().is_empty());
        assert_eq!(effects.len(), 2);
        match &effects[0] {
            Effect::RunCommand { name, arguments } => {
                assert_eq!(name, "alpha");
                assert_eq!(arguments, "");
            }
            other => panic!("expected RunCommand for alpha, got {other:?}"),
        }
        match &effects[1] {
            Effect::RunCommand { name, arguments } => {
                assert_eq!(name, "beta");
                assert_eq!(arguments, "arg1");
            }
            other => panic!("expected RunCommand for beta, got {other:?}"),
        }
    }
}
