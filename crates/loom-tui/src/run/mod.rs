//! Async runner wiring [`AppState`], the app client, and the terminal session.

mod attach;
mod clipboard_attach;
mod effects;
mod pending_open;
mod reconnect;
mod shell;
mod shell_loop;
mod tab_sync;

#[cfg(test)]
mod effects_actions_tests;
#[cfg(test)]
mod effects_subagent_tests;
#[cfg(test)]
mod reconnect_tests;
#[cfg(test)]
mod shell_race_tests;
#[cfg(test)]
mod shell_side_panel_tests;
#[cfg(test)]
mod shell_subsession_tests;
#[cfg(test)]
mod shell_tests;
#[cfg(test)]
mod tab_sync_tests;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

use loom_app_client::{AppClient, EventStream as ClientEventStream};
#[cfg(test)]
use tokio::sync::mpsc;
#[cfg(test)]
use tokio::task::JoinSet;

use crate::app::{AppState, SessionTarget};
#[cfg(test)]
use crate::app::{Effect, RpcOutcome};
use crate::error::TuiError;
use crate::frame::FrameCoalescer;
use crate::keymap::{KeyMap, default_keymap};
use crate::markdown::{MarkdownTransform, MarkdownTransformPipeline};
use crate::mouse::{MouseSettings, resolve_mouse};
use crate::notify::{NotificationSettings, resolve_notifications};
use crate::term::{
    CapabilityProfile, ControlOutcome, EmittedControl, RejectReason, TerminalMode, TerminalSession,
};
use crate::theme::{ThemeMode, resolve_theme};
use crate::tool::ToolRendererRegistry;
use crate::transcript::TranscriptItemRendererRegistry;
use crate::vim::VimSettings;

pub use effects::mime_for_path;
use effects::open_session;
pub use reconnect::{ReconnectBackoff, ReconnectFuture, Reconnector};

use shell::{ConnectionRuntime, Shell, Tab, build_state_from_opened};
use shell_loop::run_shell_loop;

const FRAME_INTERVAL: Duration = crate::frame::MIN_FRAME_INTERVAL;
const TICK_INTERVAL: Duration = Duration::from_millis(100);
const WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Host-supplied builder invoked to compute or refresh the empty-state
/// welcome view whenever session metadata changes.
#[derive(Clone)]
pub struct WelcomeBuilder(
    Arc<dyn Fn(&loom_app_client::SessionInfo) -> crate::welcome::WelcomeSpec + Send + Sync>,
);

impl WelcomeBuilder {
    /// Wrap a closure converting [`loom_app_client::SessionInfo`] into a
    /// [`crate::welcome::WelcomeSpec`].
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&loom_app_client::SessionInfo) -> crate::welcome::WelcomeSpec + Send + Sync + 'static,
    {
        Self(Arc::new(f))
    }

    /// Build the welcome specification for `info`.
    pub fn build(&self, info: &loom_app_client::SessionInfo) -> crate::welcome::WelcomeSpec {
        (self.0)(info)
    }
}

impl std::fmt::Debug for WelcomeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WelcomeBuilder").finish_non_exhaustive()
    }
}

impl PartialEq for WelcomeBuilder {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for WelcomeBuilder {}

/// Options for one interactive TUI run.
#[derive(Clone)]
pub struct RunOptions {
    /// Optional workspace root shown by the UI.
    pub workspace: Option<String>,
    /// Theme selection resolved before entering the terminal.
    pub theme_mode: ThemeMode,
    /// Optional theme name resolved against advertised server theme descriptors.
    pub theme_name: Option<String>,
    /// Session to create or resume on startup.
    pub start: SessionTarget,
    /// Model to apply to the initial session when it differs from the
    /// snapshot's reported model.
    pub model_override: Option<String>,
    /// Explicit terminal display mode; `None` selects from the capability
    /// profile.
    pub terminal_mode: Option<TerminalMode>,
    /// Terminal notification settings applied against the detected profile.
    pub notifications: NotificationSettings,
    /// Resolved keymap applied to application state before the event loop.
    pub keymap: KeyMap,
    /// Resolved composer Vim modal settings (`[ui] vim` / `vim_escape`).
    pub vim: VimSettings,
    /// Mouse capture and copy-on-select settings (`[ui] mouse` / `copy_on_select`).
    pub mouse: MouseSettings,
    /// Whether the footer renders the default session id/name prefix.
    /// Hosts supplying their own workspace/context prefix via metadata or
    /// descriptors can disable this.
    pub show_session_id: bool,
    /// Host tool renderer registry applied to every tab.
    pub tool_renderers: ToolRendererRegistry,
    /// Host transcript item renderer registry applied to every tab.
    pub item_renderers: TranscriptItemRendererRegistry,
    /// Display-only Markdown transforms applied in registration order.
    pub markdown_transforms: MarkdownTransformPipeline,
    /// Optional host-supplied empty-state welcome view and footer brand label.
    pub welcome: Option<crate::welcome::WelcomeSpec>,
    /// Optional dynamic builder refreshing [`Self::welcome`] whenever
    /// session info updates (for example after in-session setup or trust changes).
    pub welcome_builder: Option<WelcomeBuilder>,
    /// Slash commands dispatched once sequentially after the initial session
    /// opens on the active tab.
    pub initial_commands: Vec<String>,
    /// Optional persistent prompt history storage (`None` disables persistence).
    pub history_store: Option<Arc<dyn crate::app::PromptHistoryStore>>,
    /// Optional persistent local UI preferences storage (`None` disables persistence).
    pub preferences_store: Option<Arc<dyn crate::app::UiPreferencesStore>>,
    /// Optional format template printed to stdout after fullscreen exit when a
    /// session id is active (`{id}` is replaced with the session id).
    pub resume_hint_template: Option<String>,
    /// Optional clipboard image provider (`None` disables `Ctrl+V` image paste).
    pub clipboard_provider: Option<Arc<dyn crate::clipboard::ClipboardProvider>>,
    /// Host-registered composer input prefixes routed to server commands.
    pub input_prefixes: Vec<crate::input_prefix::InputPrefixSpec>,
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOptions")
            .field("workspace", &self.workspace)
            .field("theme_mode", &self.theme_mode)
            .field("theme_name", &self.theme_name)
            .field("start", &self.start)
            .field("model_override", &self.model_override)
            .field("terminal_mode", &self.terminal_mode)
            .field("notifications", &self.notifications)
            .field("keymap", &self.keymap)
            .field("vim", &self.vim)
            .field("mouse", &self.mouse)
            .field("show_session_id", &self.show_session_id)
            .field("tool_renderers", &self.tool_renderers)
            .field("item_renderers", &self.item_renderers)
            .field("markdown_transforms", &self.markdown_transforms)
            .field("welcome", &self.welcome)
            .field("welcome_builder", &self.welcome_builder)
            .field("initial_commands", &self.initial_commands)
            .field("history_store", &self.history_store.is_some())
            .field("preferences_store", &self.preferences_store.is_some())
            .field("resume_hint_template", &self.resume_hint_template)
            .field("clipboard_provider", &self.clipboard_provider.is_some())
            .field("input_prefixes", &self.input_prefixes)
            .finish()
    }
}

impl PartialEq for RunOptions {
    fn eq(&self, other: &Self) -> bool {
        self.workspace == other.workspace
            && self.theme_mode == other.theme_mode
            && self.theme_name == other.theme_name
            && self.start == other.start
            && self.model_override == other.model_override
            && self.terminal_mode == other.terminal_mode
            && self.notifications == other.notifications
            && self.keymap == other.keymap
            && self.vim == other.vim
            && self.mouse == other.mouse
            && self.show_session_id == other.show_session_id
            && self.tool_renderers == other.tool_renderers
            && self.item_renderers == other.item_renderers
            && self.markdown_transforms == other.markdown_transforms
            && self.welcome == other.welcome
            && self.welcome_builder == other.welcome_builder
            && self.initial_commands == other.initial_commands
            && match (&self.history_store, &other.history_store) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && match (&self.preferences_store, &other.preferences_store) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && self.resume_hint_template == other.resume_hint_template
            && match (&self.clipboard_provider, &other.clipboard_provider) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && self.input_prefixes == other.input_prefixes
    }
}

impl Eq for RunOptions {}

impl RunOptions {
    /// Create options with automatic theme detection, no workspace label, and
    /// no model override.
    pub fn new(start: SessionTarget) -> Self {
        Self {
            workspace: None,
            theme_mode: ThemeMode::Auto,
            theme_name: None,
            start,
            model_override: None,
            terminal_mode: None,
            notifications: NotificationSettings::default(),
            keymap: default_keymap(),
            vim: VimSettings::default(),
            mouse: MouseSettings::default(),
            show_session_id: true,
            tool_renderers: ToolRendererRegistry::new(),
            item_renderers: TranscriptItemRendererRegistry::new(),
            markdown_transforms: MarkdownTransformPipeline::new(),
            welcome: None,
            welcome_builder: None,
            initial_commands: Vec::new(),
            history_store: None,
            preferences_store: None,
            resume_hint_template: None,
            clipboard_provider: Some(Arc::new(crate::clipboard::SystemClipboardProvider)),
            input_prefixes: Vec::new(),
        }
    }

    /// Set the workspace label shown by tabs on the initial connection.
    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    /// Set the theme mode.
    pub fn with_theme_mode(mut self, theme_mode: ThemeMode) -> Self {
        self.theme_mode = theme_mode;
        self
    }

    /// Set the configured theme name matched against server theme descriptors.
    pub fn with_theme_name(mut self, theme_name: impl Into<String>) -> Self {
        self.theme_name = Some(theme_name.into());
        self
    }

    /// Set the model override applied to the initial session.
    pub fn with_model_override(mut self, model: impl Into<String>) -> Self {
        self.model_override = Some(model.into());
        self
    }

    /// Set an explicit terminal display mode, overriding capability detection.
    pub fn with_terminal_mode(mut self, mode: TerminalMode) -> Self {
        self.terminal_mode = Some(mode);
        self
    }

    /// Set terminal notification settings.
    pub fn with_notifications(mut self, notifications: NotificationSettings) -> Self {
        self.notifications = notifications;
        self
    }

    /// Set the resolved keymap applied before the event loop starts.
    pub fn with_keymap(mut self, keymap: KeyMap) -> Self {
        self.keymap = keymap;
        self
    }

    /// Set resolved composer Vim modal editing settings.
    pub fn with_vim(mut self, vim: VimSettings) -> Self {
        self.vim = vim;
        self
    }

    /// Set resolved mouse capture and copy-on-select settings.
    pub fn with_mouse(mut self, mouse: MouseSettings) -> Self {
        self.mouse = mouse;
        self
    }

    /// Control whether the footer renders the default session id/name prefix.
    pub fn with_show_session_id(mut self, show: bool) -> Self {
        self.show_session_id = show;
        self
    }

    /// Set the host tool renderer registry.
    pub fn with_tool_renderers(mut self, renderers: ToolRendererRegistry) -> Self {
        self.tool_renderers = renderers;
        self
    }

    /// Set the host transcript item renderer registry.
    pub fn with_item_renderers(mut self, renderers: TranscriptItemRendererRegistry) -> Self {
        self.item_renderers = renderers;
        self
    }

    /// Append a bounded display-only Markdown transform applied in registration
    /// order before rendering assistant and summary Markdown.
    pub fn with_markdown_transform(mut self, transform: Arc<dyn MarkdownTransform>) -> Self {
        self.markdown_transforms.push(transform);
        self
    }

    /// Set the optional empty-state welcome view and subtle footer brand label.
    pub fn with_welcome(mut self, welcome: crate::welcome::WelcomeSpec) -> Self {
        self.welcome = Some(welcome);
        self
    }

    /// Set a dynamic builder that refreshes the welcome view whenever session
    /// info updates.
    pub fn with_welcome_builder(mut self, builder: WelcomeBuilder) -> Self {
        self.welcome_builder = Some(builder);
        self
    }

    /// Set slash commands dispatched once sequentially after the initial
    /// session opens on the active tab.
    pub fn with_initial_commands<I, S>(mut self, commands: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.initial_commands = commands.into_iter().map(Into::into).collect();
        self
    }

    /// Configure a persistent prompt history store.
    pub fn with_history_store(mut self, store: Arc<dyn crate::app::PromptHistoryStore>) -> Self {
        self.history_store = Some(store);
        self
    }

    /// Disable persistent prompt history storage.
    pub fn without_history_store(mut self) -> Self {
        self.history_store = None;
        self
    }

    /// Configure a persistent UI preferences store.
    pub fn with_preferences_store(
        mut self,
        store: Arc<dyn crate::app::UiPreferencesStore>,
    ) -> Self {
        self.preferences_store = Some(store);
        self
    }

    /// Disable persistent UI preferences storage.
    pub fn without_preferences_store(mut self) -> Self {
        self.preferences_store = None;
        self
    }

    /// Set the resume hint template printed after fullscreen exit.
    /// `{id}` is replaced with the active session id.
    pub fn with_resume_hint_template(mut self, template: impl Into<String>) -> Self {
        self.resume_hint_template = Some(template.into());
        self
    }

    /// Replace or disable (`None`) the clipboard image provider used by `Ctrl+V`.
    pub fn with_clipboard_provider(
        mut self,
        provider: Option<Arc<dyn crate::clipboard::ClipboardProvider>>,
    ) -> Self {
        self.clipboard_provider = provider;
        self
    }

    /// Register one host input prefix routed to a server command.
    pub fn with_input_prefix(mut self, prefix: crate::input_prefix::InputPrefixSpec) -> Self {
        self.input_prefixes.push(prefix);
        self
    }

    /// Replace the registered host input prefixes.
    pub fn with_input_prefixes<I>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = crate::input_prefix::InputPrefixSpec>,
    {
        self.input_prefixes = prefixes.into_iter().collect();
        self
    }
}

/// One app-server connection owned by the TUI shell.
///
/// A connection is the workspace boundary: each connection has its own app
/// client and event stream, and every tab belongs to exactly one connection.
pub struct Connection {
    /// Stable connection identifier used to route shell state.
    pub id: String,
    /// Display label shown in the tab bar, such as a workspace name or remote
    /// address label.
    pub label: String,
    /// Optional workspace root shown by tabs on this connection.
    pub workspace: Option<String>,
    /// App-server protocol client for this connection.
    pub client: AppClient,
    /// Event stream paired with `client`.
    pub events: ClientEventStream,
    /// Session to create or resume when this connection is initialized.
    pub start: SessionTarget,
    /// Model applied to the initial session when it differs from the
    /// snapshot's reported model.
    pub model_override: Option<String>,
    /// Optional reconnect factory. When set, a lost connection keeps its tabs
    /// and retries instead of ending the TUI.
    pub reconnect: Option<Arc<dyn Reconnector>>,
    /// Delay schedule between reconnect attempts.
    pub reconnect_backoff: ReconnectBackoff,
}

impl Connection {
    /// Create a connection description for [`run_tui_shell`] without a
    /// workspace label; `initialize` workspace metadata supplies the default.
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        client: AppClient,
        events: ClientEventStream,
        start: SessionTarget,
        model_override: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            workspace: None,
            client,
            events,
            start,
            model_override,
            reconnect: None,
            reconnect_backoff: ReconnectBackoff::default(),
        }
    }

    /// Set the workspace label shown by tabs on this connection.
    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    /// Attach a reconnect factory so disconnects are retried instead of fatal.
    pub fn with_reconnector(mut self, reconnector: Arc<dyn Reconnector>) -> Self {
        self.reconnect = Some(reconnector);
        self
    }

    /// Override the reconnect attempt backoff schedule.
    pub fn with_reconnect_backoff(mut self, backoff: ReconnectBackoff) -> Self {
        self.reconnect_backoff = backoff;
        self
    }
}

/// Resolve the display label and workspace for a connection from its declared
/// values and the server's `initialize` workspace metadata.
pub(crate) fn resolve_connection_identity(
    id: &str,
    label: String,
    workspace: Option<String>,
    initialized: &loom_app_client::InitializeResult,
) -> (String, Option<String>) {
    let info = initialized.workspace.as_ref();
    let root = info
        .map(|info| info.root.clone())
        .filter(|root| !root.is_empty());
    let workspace = workspace.filter(|workspace| !workspace.is_empty()).or(root);
    let label = if label.is_empty() {
        info.and_then(|info| info.name.clone())
            .filter(|name| !name.is_empty())
            .or_else(|| workspace.clone())
            .unwrap_or_else(|| id.to_string())
    } else {
        label
    };
    (label, workspace)
}

/// Apply run options to freshly built application state before input dispatch.
pub(crate) fn apply_run_options(state: &mut AppState, options: &RunOptions) {
    state.set_keymap(options.keymap.clone());
    state.set_vim_settings(options.vim.clone());
    state.set_mouse_settings(options.mouse);
    state.show_session_id = options.show_session_id;
    state.set_tool_renderers(options.tool_renderers.clone());
    state.set_item_renderers(options.item_renderers.clone());
    state.set_markdown_transforms(options.markdown_transforms.clone());
    state.set_theme_name(options.theme_name.clone());
    state.set_welcome(options.welcome.clone());
    state.set_welcome_builder(options.welcome_builder.clone());
    state.input_prefixes = options.input_prefixes.clone();
    if let Some(store) = &options.history_store {
        for entry in store.load() {
            if !entry.is_blank() {
                state.composer.push_history_entry(entry);
            }
        }
    }
    if let Some(store) = &options.preferences_store {
        state.apply_preferences(&store.load());
    }
}

/// Format the compact 1-2 line resume summary printed after fullscreen exit.
pub fn format_resume_summary(session_id: &str, template: Option<&str>) -> Option<String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let line = match template {
        Some(tpl) if !tpl.trim().is_empty() => tpl.replace("{id}", trimmed),
        _ => format!("Session: {trimmed}"),
    };
    Some(line)
}

/// Whether an initial model override request should be sent.
pub(crate) fn model_override_needed(current: Option<&str>, target: &str) -> bool {
    current != Some(target)
}

/// Run the interactive terminal UI until the user quits or the client
/// disconnects.
///
/// The theme is resolved and the client is initialized before entering the
/// terminal, so setup errors leave the terminal untouched. The initial session
/// is opened and, when `model_override` differs from the snapshot model,
/// `session/set_model` is sent before the first frame; its `state_changed`
/// event updates the footer once the event loop drains it.
///
/// The function returns `Ok(())` on user quit (including terminal input
/// stream end) and `Err(TuiError::Client(ClientError::Disconnected))` after
/// the client disconnects, drawing one final frame with the disconnect notice.
/// The terminal is always restored before returning.
pub async fn run_tui(
    client: AppClient,
    events: ClientEventStream,
    options: RunOptions,
) -> Result<(), TuiError> {
    let mut connection = Connection::new(
        "default",
        options.workspace.clone().unwrap_or_default(),
        client,
        events,
        options.start.clone(),
        options.model_override.clone(),
    );
    if let Some(workspace) = options.workspace.clone() {
        connection = connection.with_workspace(workspace);
    }
    run_tui_shell(vec![connection], options).await
}

/// Run the interactive terminal UI over one or more app-server connections.
///
/// Every connection is initialized and opened at its configured start target
/// into its own tab using `RunOptions` for shared presentation settings. The
/// first tab is active on entry. The connection list must be non-empty with
/// unique ids; invalid configuration returns a terminal error before entering
/// the terminal.
pub async fn run_tui_shell(
    connections: Vec<Connection>,
    options: RunOptions,
) -> Result<(), TuiError> {
    if connections.is_empty() {
        return Err(TuiError::terminal("no connections configured"));
    }
    for (index, connection) in connections.iter().enumerate() {
        if connections[..index]
            .iter()
            .any(|other| other.id == connection.id)
        {
            return Err(TuiError::terminal(format!(
                "duplicate connection id: {}",
                connection.id
            )));
        }
    }
    let mut profile = CapabilityProfile::detect();
    let probe = if profile.is_tty {
        crate::term::probe::probe_terminal_startup(crate::term::probe::STARTUP_PROBE_TIMEOUT, false)
    } else {
        crate::term::probe::StartupProbeResult::default()
    };
    profile.apply_probe(&probe);
    let mut theme = if options.theme_mode == ThemeMode::Auto
        && let Some(bg_rgb) = probe.bg_rgb
    {
        match crate::term::classify_background(bg_rgb) {
            crate::theme::Background::Dark => crate::theme::Theme::dark(),
            crate::theme::Background::Light => crate::theme::Theme::light(),
        }
    } else {
        resolve_theme(
            options.theme_mode,
            &|key| std::env::var(key).ok(),
            std::io::stdin().is_terminal(),
        )
    }
    .adapt_for_color_depth(profile.color_depth);
    let resolved = resolve_notifications(&options.notifications, &profile);
    let resolved_mouse = resolve_mouse(&options.mouse, &resolved.profile);
    let saved_mode = options
        .preferences_store
        .as_ref()
        .and_then(|store| store.load().terminal_mode)
        .and_then(|val| TerminalMode::parse(&val));
    let mode = resolved_mouse
        .profile
        .preferred_mode(options.terminal_mode.or(saved_mode));

    let mut runtimes = Vec::with_capacity(connections.len());
    let mut tabs = Vec::with_capacity(connections.len());
    let mut streams = Vec::with_capacity(connections.len());
    for (index, connection) in connections.into_iter().enumerate() {
        let Connection {
            id,
            label,
            workspace,
            client,
            events,
            start,
            model_override,
            reconnect,
            reconnect_backoff,
        } = connection;
        let initialized = client.initialize().await?;
        let (label, workspace) = resolve_connection_identity(&id, label, workspace, &initialized);
        let opened = open_session(&client, &start).await?;
        let session_id = opened.session_id.clone();
        let state = build_state_from_opened(
            opened,
            workspace.clone(),
            &options,
            resolved_mouse.settings,
            options.notifications.clone(),
            None,
        );
        if !matches!(start, SessionTarget::ReadOnly(_))
            && let Some(model) = model_override.as_deref()
            && model_override_needed(state.info.model.as_deref(), model)
        {
            client.session_set_model(&session_id, model).await?;
        }
        runtimes.push(ConnectionRuntime {
            id: id.clone(),
            label,
            workspace,
            client,
            connected: true,
            reconnect,
            reconnect_backoff,
            reconnecting: false,
            resubscribing: false,
            pending_resubscribes: 0,
            generation: 0,
        });
        streams.push((id.clone(), events));
        tabs.push(Tab {
            id: (index as u64) + 1,
            connection_id: id,
            state,
            unread: false,
            errored: false,
            disconnected: false,
            resubscribing: false,
            pending_switches: 0,
            buffered_events: Default::default(),
            copy_requests: VecDeque::new(),
        });
    }

    let mut shell = Shell::new(runtimes, tabs);
    let mut session = TerminalSession::enter_with_profile(mode, resolved_mouse.profile)?;
    let terminal_mode = session.mode();
    let (width, height) = session.size()?;
    for tab in &mut shell.tabs {
        tab.state.terminal_mode = terminal_mode;
        tab.state.set_viewport(width as usize, height as usize);
    }
    let resume_template = options.resume_hint_template.clone();
    let (result, exit_session_id, exited_fullscreen) = run_shell_loop(
        &mut session,
        shell,
        &mut theme,
        options,
        resolved_mouse.settings,
        streams,
        &probe.replayed_input,
    )
    .await;
    drop(session);
    if exited_fullscreen
        && let Some(id) = exit_session_id.as_deref()
        && let Some(summary) = format_resume_summary(id, resume_template.as_deref())
    {
        println!("{summary}");
    }
    result
}

/// Drain queued clipboard copy requests between frames through the serialized
/// output arbiter and surface a status hint for the outcome without writing a
/// transcript notice.
pub(crate) fn drain_copy_requests(
    state: &mut AppState,
    requests: &mut VecDeque<String>,
    coalescer: &mut FrameCoalescer,
    elapsed: Duration,
    mut copy: impl FnMut(&str) -> Result<ControlOutcome, TuiError>,
) -> Result<(), TuiError> {
    while let Some(text) = requests.pop_front() {
        let outcome = copy(&text)?;
        state.status_hint = Some(copy_status_hint(outcome).to_string());
        coalescer.request_immediate(elapsed);
    }
    Ok(())
}

pub(crate) fn copy_status_hint(outcome: ControlOutcome) -> &'static str {
    match outcome {
        ControlOutcome::Emitted(EmittedControl::ClipboardOsc52) => "copied to clipboard",
        ControlOutcome::Unsupported(_) => "clipboard copy is not supported by this terminal",
        ControlOutcome::Rejected(RejectReason::TooLarge { .. }) => "selection is too large to copy",
        ControlOutcome::Rejected(RejectReason::Empty) => "nothing to copy",
        ControlOutcome::Emitted(_) => "copied to clipboard",
        ControlOutcome::Rejected(_) => "clipboard copy failed",
    }
}

/// Spawn a file-search or cancel effect concurrently so cancels never queue
/// behind an in-flight search on a per-tab effect lane.
#[cfg(test)]
fn spawn_file_search_effect(
    effect: Effect,
    client: &AppClient,
    rpc_tx: &mpsc::UnboundedSender<RpcOutcome>,
    search_tasks: &mut JoinSet<()>,
) {
    match effect {
        Effect::FileSearch { search_id, query } => {
            let client = client.clone();
            let tx = rpc_tx.clone();
            search_tasks.spawn(async move {
                let result = client.files_search(&search_id, &query, None).await;
                let _ = tx.send(RpcOutcome::FileSearch {
                    search_id,
                    query,
                    result,
                });
            });
        }
        Effect::FileSearchCancel { search_id } => {
            let client = client.clone();
            let tx = rpc_tx.clone();
            search_tasks.spawn(async move {
                let result = client.files_search_cancel(&search_id).await;
                let _ = tx.send(RpcOutcome::FileSearchCancelled { search_id, result });
            });
        }
        _ => {}
    }
}
