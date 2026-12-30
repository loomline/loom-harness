//! Connection wiring for the coding-agent terminal UI: in-process app-servers
//! for local workspaces and shell-spawned app-servers for remote connects.

use std::collections::VecDeque;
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
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr};
use tokio::task::JoinHandle;

use crate::config::{self, Config};
use crate::frontend::tui::{connect_in_process_with_options, tui_client_config};
use crate::session::SessionOptions;

/// Bound on waiting for in-process servers to observe client EOF.
pub const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
/// Bound on waiting for a killed remote child to be reaped.
const CHILD_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
/// Bound on waiting for the stderr drain task to flush after child teardown.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
/// Maximum remote child stderr bytes retained for error diagnostics.
const MAX_STDERR_TAIL_BYTES: usize = 4 * 1024;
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

/// One local workspace, its loaded configuration, and optional session options
/// (including async contributors).
pub struct LocalWorkspace {
    pub workspace: PathBuf,
    pub config: Config,
    pub options: SessionOptions,
}

impl LocalWorkspace {
    pub fn new(workspace: PathBuf, config: Config) -> Self {
        Self {
            workspace,
            config,
            options: SessionOptions::default(),
        }
    }

    pub fn with_options(mut self, options: SessionOptions) -> Self {
        self.options = options;
        self
    }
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
        let (client, events, server) = connect_in_process_with_options(
            local.workspace.clone(),
            local.config.clone(),
            local.options.clone(),
        )
        .await?;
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
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    child.process_group(0);
    child
}

#[derive(Debug, Default)]
struct StderrTail {
    bytes: VecDeque<u8>,
}

impl StderrTail {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= MAX_STDERR_TAIL_BYTES {
            self.bytes.clear();
            self.bytes
                .extend(&chunk[chunk.len() - MAX_STDERR_TAIL_BYTES..]);
            return;
        }
        let overflow = (self.bytes.len() + chunk.len()).saturating_sub(MAX_STDERR_TAIL_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
        }
        self.bytes.extend(chunk);
    }

    fn snapshot(&self) -> String {
        let (first, second) = self.bytes.as_slices();
        let mut raw = Vec::with_capacity(first.len() + second.len());
        raw.extend_from_slice(first);
        raw.extend_from_slice(second);
        String::from_utf8_lossy(&raw).trim().to_string()
    }
}

fn spawn_stderr_drain(stderr: ChildStderr) -> (Arc<Mutex<StderrTail>>, JoinHandle<()>) {
    let tail = Arc::new(Mutex::new(StderrTail::default()));
    let sink = Arc::clone(&tail);
    let handle = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut buf = [0u8; 1024];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    sink.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(&buf[..n]);
                }
            }
        }
    });
    (tail, handle)
}

fn format_with_stderr(message: String, stderr: &str) -> String {
    if stderr.is_empty() {
        message
    } else {
        format!("{message} (stderr: {stderr})")
    }
}

struct ChildHandle {
    child: Child,
    pid: Option<u32>,
    stderr_tail: Arc<Mutex<StderrTail>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl ChildHandle {
    fn snapshot_stderr(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid
        && pid > 0
        && let Ok(pgid) = libc::pid_t::try_from(pid)
    {
        // Negative pid signals the entire process group created via
        // `process_group(0)` so descendant processes (for example ssh) die too.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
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
    let pid = child.id();
    let (stderr_tail, stderr_task) = match child.stderr.take() {
        Some(stderr) => {
            let (tail, task) = spawn_stderr_drain(stderr);
            (tail, Some(task))
        }
        None => (Arc::new(Mutex::new(StderrTail::default())), None),
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let mut handle = ChildHandle {
            child,
            pid,
            stderr_tail,
            stderr_task,
        };
        kill_child_handle(&mut handle).await;
        let stderr = handle.snapshot_stderr();
        return Err(format_with_stderr(
            format!("failed to capture stdio for remote command `{command}`"),
            &stderr,
        ));
    };
    let stderr_for_error = Arc::clone(&stderr_tail);
    let previous = slot.replace(ChildHandle {
        child,
        pid,
        stderr_tail,
        stderr_task,
    });
    if let Some(mut previous) = previous {
        kill_child_handle(&mut previous).await;
    }
    match loom_app_client::connect(stdout, stdin, client_config).await {
        Ok((client, events)) => Ok((client, events)),
        Err(error) => {
            slot.kill().await;
            let stderr = stderr_for_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .snapshot();
            Err(format_with_stderr(
                format!("failed to connect remote command `{command}`: {error}"),
                &stderr,
            ))
        }
    }
}

struct ChildSlot {
    child: Mutex<Option<ChildHandle>>,
}

impl ChildSlot {
    fn new() -> Self {
        Self {
            child: Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<ChildHandle>> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn replace(&self, child: ChildHandle) -> Option<ChildHandle> {
        self.lock().replace(child)
    }

    fn take(&self) -> Option<ChildHandle> {
        self.lock().take()
    }

    async fn kill(&self) {
        if let Some(mut child) = self.take() {
            kill_child_handle(&mut child).await;
        }
    }
}

async fn kill_child_handle(handle: &mut ChildHandle) {
    kill_process_group(handle.pid);
    let _ = handle.child.start_kill();
    let _ = tokio::time::timeout(CHILD_WAIT_TIMEOUT, handle.child.wait()).await;
    if let Some(mut task) = handle.stderr_task.take()
        && tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut task)
            .await
            .is_err()
    {
        task.abort();
        let _ = task.await;
    }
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
            let Some(mut handle) = slot.take() else {
                continue;
            };
            kill_process_group(handle.pid);
            let _ = handle.child.start_kill();
            if let Some(task) = handle.stderr_task.take() {
                task.abort();
            }
            if let Ok(handle_rt) = tokio::runtime::Handle::try_current() {
                handle_rt.spawn(async move {
                    let _ = tokio::time::timeout(CHILD_WAIT_TIMEOUT, handle.child.wait()).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tail_retains_last_four_kib() {
        let mut tail = StderrTail::default();
        let prefix = vec![b'a'; MAX_STDERR_TAIL_BYTES];
        let suffix = b"final-error-line\n";
        tail.push(&prefix);
        tail.push(suffix);
        let snap = tail.snapshot();
        assert!(snap.len() <= MAX_STDERR_TAIL_BYTES);
        assert!(snap.ends_with("final-error-line"));
        assert!(!snap.starts_with(&"a".repeat(MAX_STDERR_TAIL_BYTES)));

        let single_big = format!("{}END", "x".repeat(MAX_STDERR_TAIL_BYTES + 200));
        tail.push(single_big.as_bytes());
        let snap2 = tail.snapshot();
        assert_eq!(snap2.len(), MAX_STDERR_TAIL_BYTES);
        assert!(snap2.ends_with("END"));
    }

    #[test]
    fn format_with_stderr_appends_only_when_non_empty() {
        assert_eq!(
            format_with_stderr("failed to connect".to_string(), ""),
            "failed to connect"
        );
        assert_eq!(
            format_with_stderr("failed to connect".to_string(), "permission denied"),
            "failed to connect (stderr: permission denied)"
        );
    }

    #[tokio::test]
    async fn spawn_remote_process_captures_stderr_output() {
        let slot = Arc::new(ChildSlot::new());
        let cmd = if cfg!(windows) {
            "echo remote-stderr-boom 1>&2"
        } else {
            "echo remote-stderr-boom >&2; sleep 1"
        };
        let (client, _events) = spawn_remote_process(cmd, &slot, tui_client_config())
            .await
            .expect("spawn remote process");
        let tail_ref = slot
            .lock()
            .as_ref()
            .map(|h| Arc::clone(&h.stderr_tail))
            .expect("child handle installed");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let captured = loop {
            let text = tail_ref
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .snapshot();
            if text.contains("remote-stderr-boom") || tokio::time::Instant::now() >= deadline {
                break text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        drop(client);
        slot.kill().await;
        assert!(
            captured.contains("remote-stderr-boom"),
            "expected stderr capture, got {captured:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_all_terminates_remote_process_group_descendants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("grandchild.pid");
        let command = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && wait",
            pid_file.display()
        );
        let registry = ChildRegistry::new();
        let slot = Arc::new(ChildSlot::new());
        registry.register(Arc::clone(&slot));
        let (_client, _events) = spawn_remote_process(&command, &slot, tui_client_config())
            .await
            .expect("spawn remote process");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let grandchild_pid: libc::pid_t = loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = contents.trim().parse::<libc::pid_t>()
            {
                break pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for grandchild pid file"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert_eq!(unsafe { libc::kill(grandchild_pid, 0) }, 0);
        registry.kill_all().await;

        let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let alive = unsafe { libc::kill(grandchild_pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                tokio::time::Instant::now() < exit_deadline,
                "grandchild process {grandchild_pid} survived kill_all"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
