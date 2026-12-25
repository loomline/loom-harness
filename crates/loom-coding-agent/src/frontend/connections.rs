//! Connection wiring for the coding-agent terminal UI: in-process app-servers
//! for local workspaces and shell-spawned app-servers for remote connects.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_app_client::{AppClient, ClientConfig, EventStream};
use loom_core::{ErrorKind, LoomError};
use loom_tui::{
    Connection, KeyMap, MouseSettings, NotificationSettings, ReconnectFuture, Reconnector,
    SessionTarget, TerminalMode, ThemeMode, VimSettings,
};
use tokio::process::Child;
use tokio::task::JoinHandle;

use crate::config::{self, Config};
use crate::frontend::tui::{connect_in_process, tui_client_config};

/// Bound on waiting for in-process servers to observe client EOF.
pub const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
/// Bound on waiting for a killed remote child to be reaped.
const CHILD_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
const REMOTE_LABEL_CHARS: usize = 40;

/// Presentation settings resolved once from the primary configuration.
#[derive(Debug, Clone)]
pub struct TuiSettings {
    pub theme_mode: ThemeMode,
    pub theme_name: Option<String>,
    pub terminal_mode: Option<TerminalMode>,
    pub notifications: NotificationSettings,
    pub keymap: KeyMap,
    pub vim: VimSettings,
    pub mouse: MouseSettings,
}

/// Resolve terminal presentation settings from configuration, failing on
/// invalid `[ui]` values before the terminal is entered.
pub fn resolve_tui_settings(config: &Config) -> Result<TuiSettings, LoomError> {
    let (theme_mode, theme_name) = match config::resolved_ui_theme(config)? {
        Some(theme) => match ThemeMode::parse(&theme) {
            Some(mode) => (mode, None),
            None => (ThemeMode::Auto, Some(theme)),
        },
        None => (ThemeMode::Auto, None),
    };
    let terminal_mode = config::resolved_ui_mode(config)?
        .as_deref()
        .and_then(TerminalMode::parse);
    let mut notifications = config::resolved_ui_notifications(config)?;
    notifications.title_prefix = Some("loom".to_string());
    let keymap = config::resolved_ui_keymap(config)?;
    let vim = config::resolved_ui_vim(config)?;
    let mouse = config::resolved_ui_mouse(config)?;
    Ok(TuiSettings {
        theme_mode,
        theme_name,
        terminal_mode,
        notifications,
        keymap,
        vim,
        mouse,
    })
}

/// One local workspace and its loaded configuration.
pub struct LocalWorkspace {
    pub workspace: PathBuf,
    pub config: Config,
}

/// Everything the multi-connection TUI entry needs to open its connections.
///
/// Local workspaces are ordered and opened first, followed by remote connect
/// commands in their listed order.
pub struct TuiLaunch {
    pub local_workspaces: Vec<LocalWorkspace>,
    pub connects: Vec<String>,
    pub resume: Option<String>,
    pub model_override: Option<String>,
    pub settings: TuiSettings,
}

/// Connections opened before entering the terminal, plus their cleanup guards.
pub struct OpenedTui {
    pub connections: Vec<Connection>,
    servers: Vec<JoinHandle<Result<(), LoomError>>>,
    children: Arc<ChildRegistry>,
}

impl OpenedTui {
    /// Take the connections for handing to `loom_tui::run_tui_shell`.
    pub fn take_connections(&mut self) -> Vec<Connection> {
        std::mem::take(&mut self.connections)
    }

    /// Kill remote children and await in-process servers with a bounded wait.
    pub async fn finish(self) -> Result<(), LoomError> {
        let OpenedTui {
            connections,
            servers,
            children,
        } = self;
        children.kill_all().await;
        drop(connections);
        join_servers(servers).await
    }
}

/// Open every configured local and remote connection.
///
/// Any failure aborts already-spawned servers and kills spawned children so a
/// failed startup leaves no background processes behind.
pub async fn open_connections(launch: &TuiLaunch) -> Result<OpenedTui, LoomError> {
    let children = Arc::new(ChildRegistry::new());
    let mut connections = Vec::new();
    let mut servers = Vec::new();
    if let Err(error) = open_into(launch, &children, &mut connections, &mut servers).await {
        children.kill_all().await;
        drop(connections);
        abort_servers(servers).await;
        return Err(error);
    }
    Ok(OpenedTui {
        connections,
        servers,
        children,
    })
}

async fn open_into(
    launch: &TuiLaunch,
    children: &Arc<ChildRegistry>,
    connections: &mut Vec<Connection>,
    servers: &mut Vec<JoinHandle<Result<(), LoomError>>>,
) -> Result<(), LoomError> {
    for (local_index, local) in launch.local_workspaces.iter().enumerate() {
        let (client, events, server) =
            connect_in_process(local.workspace.clone(), local.config.clone()).await?;
        servers.push(server);
        let workspace = local.workspace.display().to_string();
        let start = start_target(connections.len(), launch.resume.as_deref());
        connections.push(
            Connection::new(
                format!("local-{}", local_index + 1),
                workspace.clone(),
                client,
                events,
                start,
                launch.model_override.clone(),
            )
            .with_workspace(workspace),
        );
    }
    for (remote_index, command) in launch.connects.iter().enumerate() {
        let slot = Arc::new(ChildSlot::new());
        children.register(Arc::clone(&slot));
        let client_config = tui_client_config();
        let (client, events) = spawn_remote_process(command, &slot, client_config.clone())
            .await
            .map_err(|message| LoomError::new(ErrorKind::Internal, message))?;
        let reconnector = Arc::new(RemoteReconnector {
            command: command.clone(),
            slot,
            client_config,
        });
        let start = start_target(connections.len(), launch.resume.as_deref());
        connections.push(
            Connection::new(
                format!("remote-{}", remote_index + 1),
                remote_label(command),
                client,
                events,
                start,
                launch.model_override.clone(),
            )
            .with_reconnector(reconnector),
        );
    }
    Ok(())
}

fn start_target(index: usize, resume: Option<&str>) -> SessionTarget {
    match (index, resume) {
        (0, Some(session_id)) => SessionTarget::Resume(session_id.to_string()),
        _ => SessionTarget::New { model: None },
    }
}

fn remote_label(command: &str) -> String {
    let line = command.lines().next().unwrap_or(command);
    let sanitized: String = line
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = sanitized.trim();
    if trimmed.chars().count() <= REMOTE_LABEL_CHARS {
        trimmed.to_string()
    } else {
        let mut label: String = trimmed.chars().take(REMOTE_LABEL_CHARS - 3).collect();
        label.push_str("...");
        label
    }
}

fn remote_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    let mut child = {
        let mut child = tokio::process::Command::new("cmd");
        child.arg("/C").arg(command);
        child
    };
    #[cfg(not(windows))]
    let mut child = {
        let mut child = tokio::process::Command::new("sh");
        child.arg("-c").arg(command);
        child
    };
    child
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    child
}

async fn spawn_remote_process(
    command: &str,
    slot: &Arc<ChildSlot>,
    client_config: ClientConfig,
) -> Result<(AppClient, EventStream), String> {
    let mut cmd = remote_command(command);
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("failed to start remote command `{command}`: {error}"))?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        kill_child(&mut child).await;
        return Err(format!(
            "failed to capture stdio for remote command `{command}`"
        ));
    };
    let previous = slot.replace(child);
    if let Some(mut previous) = previous {
        kill_child(&mut previous).await;
    }
    match loom_app_client::connect(stdout, stdin, client_config).await {
        Ok((client, events)) => Ok((client, events)),
        Err(error) => {
            slot.kill().await;
            Err(format!(
                "failed to connect remote command `{command}`: {error}"
            ))
        }
    }
}

struct ChildSlot {
    child: Mutex<Option<Child>>,
}

impl ChildSlot {
    fn new() -> Self {
        Self {
            child: Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn replace(&self, child: Child) -> Option<Child> {
        self.lock().replace(child)
    }

    fn take(&self) -> Option<Child> {
        self.lock().take()
    }

    async fn kill(&self) {
        if let Some(mut child) = self.take() {
            kill_child(&mut child).await;
        }
    }
}

async fn kill_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(CHILD_WAIT_TIMEOUT, child.wait()).await;
}

/// Registry of every remote child spawned by this frontend.
///
/// `kill_all` kills and waits for all children; dropping the registry is a best
/// effort that sends a kill to any remaining child and reaps it on the current
/// runtime when one is available.
pub struct ChildRegistry {
    slots: Mutex<Vec<Arc<ChildSlot>>>,
}

impl ChildRegistry {
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(Vec::new()),
        }
    }

    fn register(&self, slot: Arc<ChildSlot>) {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(slot);
    }

    pub async fn kill_all(&self) {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for slot in slots {
            slot.kill().await;
        }
    }
}

impl Default for ChildRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ChildRegistry {
    fn drop(&mut self) {
        let slots = std::mem::take(
            &mut *self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for slot in slots {
            let Some(mut child) = slot.take() else {
                continue;
            };
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::time::timeout(CHILD_WAIT_TIMEOUT, child.wait()).await;
                });
            }
        }
    }
}

struct RemoteReconnector {
    command: String,
    slot: Arc<ChildSlot>,
    client_config: ClientConfig,
}

impl Reconnector for RemoteReconnector {
    fn reconnect(&self) -> ReconnectFuture<'_> {
        let command = self.command.clone();
        let slot = Arc::clone(&self.slot);
        let client_config = self.client_config.clone();
        Box::pin(async move {
            slot.kill().await;
            spawn_remote_process(&command, &slot, client_config).await
        })
    }
}

async fn join_servers(servers: Vec<JoinHandle<Result<(), LoomError>>>) -> Result<(), LoomError> {
    let mut first_error = None;
    for mut server in servers {
        let result = match tokio::time::timeout(SERVER_SHUTDOWN_TIMEOUT, &mut server).await {
            Ok(joined) => joined.unwrap_or_else(|error| {
                Err(LoomError::new(
                    ErrorKind::Internal,
                    format!("in-process app server task failed: {error}"),
                ))
            }),
            Err(_) => {
                server.abort();
                let _ = server.await;
                Ok(())
            }
        };
        if let Err(error) = result
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn abort_servers(mut servers: Vec<JoinHandle<Result<(), LoomError>>>) {
    for server in &mut servers {
        server.abort();
    }
    for server in servers {
        let _ = server.await;
    }
}
