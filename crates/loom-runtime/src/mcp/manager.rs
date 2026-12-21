//! MCP connection lifecycle, background list-change listeners, and readiness.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{CancellationToken, LoomError, Tool, ToolGroup, ToolOrigin};
use loom_mcp::{McpClient, OAuthTokenStore, ServerNotification};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::config::{McpConfig, McpServerConfig, McpSettings, config_error};
use super::connect::{DiscoveredServer, ServerSetup, discover_server, guarded_connect};
use super::{McpServerState, McpServerStatus, format_statuses_with_hint};

/// Upper bound for connecting one MCP server and listing its tools/resources.
pub const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";
const RESOURCES_LIST_CHANGED: &str = "notifications/resources/list_changed";

type RefreshOutcome = (String, Result<DiscoveredServer, LoomError>);

enum ListenerCommand {
    /// Run any pending refresh and acknowledge once its result is queued.
    Sync(oneshot::Sender<()>),
}

struct ListenerHandle {
    commands: UnboundedSender<ListenerCommand>,
    handle: JoinHandle<()>,
}

/// Owns MCP settings and per-server connections for one host-supplied config.
pub struct McpManager {
    config: McpConfig,
    connect_timeout: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    settings: McpSettings,
    state: BTreeMap<String, McpServerState>,
    pending: BTreeMap<String, JoinHandle<Result<ServerSetup, LoomError>>>,
    clients: BTreeMap<String, Arc<McpClient>>,
    server_tools: BTreeMap<String, Vec<Arc<dyn Tool>>>,
    server_groups: BTreeMap<String, ToolGroup>,
    listeners: BTreeMap<String, ListenerHandle>,
    refresh_tx: UnboundedSender<RefreshOutcome>,
    refresh_rx: UnboundedReceiver<RefreshOutcome>,
    last_errors: BTreeMap<String, String>,
    tools: Vec<Arc<dyn Tool>>,
    groups: Vec<ToolGroup>,
}

fn is_list_changed(method: &str) -> bool {
    matches!(method, TOOLS_LIST_CHANGED | RESOURCES_LIST_CHANGED)
}

/// Best-effort transport shutdown for clients leaving the manager. Each close
/// runs detached so replacing settings or dropping the manager never blocks on
/// network or process shutdown.
fn close_clients_detached(clients: impl IntoIterator<Item = Arc<McpClient>>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    for client in clients {
        handle.spawn(async move { client.close().await });
    }
}

fn tool_signature(tools: &[Arc<dyn Tool>]) -> Vec<(String, String, String)> {
    tools
        .iter()
        .map(|tool| {
            (
                tool.name().to_string(),
                tool.description().to_string(),
                tool.parameters().to_string(),
            )
        })
        .collect()
}

async fn refresh_discovery(
    name: &str,
    client: &Arc<McpClient>,
    timeout: Duration,
) -> Result<DiscoveredServer, LoomError> {
    match tokio::time::timeout(timeout, discover_server(name, client)).await {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Timeout,
            format!(
                "MCP server `{name}` refresh timed out after {}ms",
                timeout.as_millis()
            ),
        )
        .with_phase(ErrorPhase::Transport)),
    }
}

/// Watch one server's notification stream and refresh its tools/resources on
/// list-change notifications. Refreshes run sequentially inside this task, so
/// bursts of notifications collapse into bounded work; `Sync` waits for any
/// pending notification to be refreshed before acknowledging.
async fn listen_for_refreshes(
    name: String,
    client: Arc<McpClient>,
    mut notifications: UnboundedReceiver<ServerNotification>,
    mut commands: UnboundedReceiver<ListenerCommand>,
    results: UnboundedSender<RefreshOutcome>,
    timeout: Duration,
) {
    let mut dirty = false;
    loop {
        tokio::select! {
            biased;
            notification = notifications.recv() => {
                let Some(notification) = notification else {
                    break;
                };
                if is_list_changed(&notification.method) {
                    dirty = true;
                }
                if dirty {
                    dirty = false;
                    let result = refresh_discovery(&name, &client, timeout).await;
                    if results.send((name.clone(), result)).is_err() {
                        break;
                    }
                }
            }
            command = commands.recv() => {
                let Some(ListenerCommand::Sync(ack)) = command else {
                    break;
                };
                // A notification forwarded before `Sync` was sent may still sit
                // in the channel; drain it so the barrier covers it.
                while let Ok(notification) = notifications.try_recv() {
                    if is_list_changed(&notification.method) {
                        dirty = true;
                    }
                }
                if dirty {
                    dirty = false;
                    let result = refresh_discovery(&name, &client, timeout).await;
                    if results.send((name.clone(), result)).is_err() {
                        break;
                    }
                }
                let _ = ack.send(());
            }
        }
    }
}

impl McpManager {
    pub fn new(config: McpConfig) -> Result<Self, LoomError> {
        Self::new_with_timeout(config, MCP_CONNECT_TIMEOUT)
    }

    pub fn new_with_timeout(
        config: McpConfig,
        connect_timeout: Duration,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout_and_oauth(config, connect_timeout, None)
    }

    /// Builder for hosts that inject an OAuth token store (for example a
    /// memory-backed store in embedded sessions). The runtime never derives a
    /// token file path from layout defaults; hosts supply a store explicitly.
    pub fn new_with_oauth_store(
        config: McpConfig,
        oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout_and_oauth(config, MCP_CONNECT_TIMEOUT, oauth_store)
    }

    pub fn new_with_timeout_and_oauth(
        config: McpConfig,
        connect_timeout: Duration,
        oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    ) -> Result<Self, LoomError> {
        let settings = config.load()?;
        let (refresh_tx, refresh_rx) = unbounded_channel();
        let mut manager = Self {
            config,
            connect_timeout,
            oauth_store,
            settings: McpSettings::default(),
            state: BTreeMap::new(),
            pending: BTreeMap::new(),
            clients: BTreeMap::new(),
            server_tools: BTreeMap::new(),
            server_groups: BTreeMap::new(),
            listeners: BTreeMap::new(),
            refresh_tx,
            refresh_rx,
            last_errors: BTreeMap::new(),
            tools: Vec::new(),
            groups: Vec::new(),
        };
        manager.replace_settings(settings);
        Ok(manager)
    }

    fn abort_pending(&mut self) {
        for (_, handle) in std::mem::take(&mut self.pending) {
            handle.abort();
        }
    }

    fn abort_listeners(&mut self) {
        for (_, listener) in std::mem::take(&mut self.listeners) {
            listener.handle.abort();
        }
    }

    fn drain_refresh_channel(&mut self) {
        while self.refresh_rx.try_recv().is_ok() {}
    }

    fn reset_states_to_pending(&mut self) {
        self.state.clear();
        for name in self.settings.servers.keys() {
            self.state.insert(name.clone(), McpServerState::Pending);
        }
    }

    /// Tear down all in-flight and established MCP connections, clear
    /// discovered tools/groups, and reset configured servers to `Pending`.
    fn teardown_connections(&mut self) {
        self.abort_pending();
        self.abort_listeners();
        self.drain_refresh_channel();
        close_clients_detached(std::mem::take(&mut self.clients).into_values());
        self.server_tools.clear();
        self.server_groups.clear();
        self.last_errors.clear();
        self.tools.clear();
        self.groups.clear();
        self.reset_states_to_pending();
    }

    /// Cancel MCP connection work and close connected clients. Configured
    /// servers return to `Pending`; a later [`Self::ensure_ready`] reconnects.
    pub fn cancel(&mut self) {
        self.teardown_connections();
    }

    /// Shut down MCP connections and background tasks. Idempotent; called when
    /// a session is dropped or explicitly shut down.
    pub fn shutdown(&mut self) {
        self.teardown_connections();
    }

    fn replace_settings(&mut self, settings: McpSettings) {
        self.teardown_connections();
        self.settings = settings;
        self.reset_states_to_pending();
        self.start_background();
    }

    /// Replace the user config file path and reload settings from disk.
    pub fn set_user_config_path(&mut self, path: Option<PathBuf>) -> Result<(), LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Err(config_error(
                "MCP settings are injected; a user config path cannot be set",
            ));
        }
        let next_config = self.config.with_user_config_path(path);
        let settings = next_config.load()?;
        self.config = next_config;
        self.replace_settings(settings);
        Ok(())
    }

    pub fn config(&self) -> &McpConfig {
        &self.config
    }

    pub fn project_trusted(&self) -> bool {
        self.config.project_trusted()
    }

    pub fn project_config_path(&self) -> Option<&Path> {
        self.config.project_config_path()
    }

    /// User MCP config file path when the host supplied one.
    pub fn user_config_path(&self) -> Option<&Path> {
        self.config.user_config_path()
    }

    pub fn config_hint_path(&self) -> Option<&Path> {
        self.config.hint_path()
    }

    pub fn settings(&self) -> &McpSettings {
        &self.settings
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    /// Current MCP tools paired with the server that owns each tool.
    pub fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.server_tools
            .iter()
            .flat_map(|(server, tools)| {
                tools
                    .iter()
                    .cloned()
                    .map(move |tool| (tool, ToolOrigin::mcp(server.clone())))
            })
            .collect()
    }

    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    pub fn client(&self, server: &str) -> Option<Arc<McpClient>> {
        self.clients.get(server).cloned()
    }

    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.settings
            .servers
            .iter()
            .map(|(name, config)| McpServerStatus {
                name: name.clone(),
                disabled: config.disabled,
                state: self
                    .state
                    .get(name)
                    .cloned()
                    .unwrap_or(McpServerState::Pending),
                last_error: self.last_errors.get(name).cloned(),
            })
            .collect()
    }

    /// Render server statuses as lines. An empty configuration points at the
    /// host-supplied config path when one is configured.
    pub fn status_text(&self) -> String {
        format_statuses_with_hint(&self.statuses(), self.config.hint_path())
    }

    /// Spawn concurrent connection tasks when a Tokio runtime is already
    /// running; otherwise connections run lazily inside [`Self::ensure_ready`].
    pub fn start_background(&mut self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let entries: Vec<(String, McpServerConfig)> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                !config.disabled
                    && !self.pending.contains_key(*name)
                    && matches!(self.state.get(*name), Some(McpServerState::Pending) | None)
            })
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        for (name, config) in entries {
            let task_name = name.clone();
            let oauth_store = self.oauth_store.clone();
            let timeout = self.connect_timeout;
            let join = handle.spawn(async move {
                guarded_connect(task_name, config, timeout, oauth_store).await
            });
            self.pending.insert(name, join);
        }
    }

    /// Await in-flight connections (or run them now), then wait for pending
    /// notification-driven refreshes and incorporate their results. Returns
    /// true when new tools, resources, or groups became available.
    pub async fn ensure_ready(&mut self) -> bool {
        self.ensure_ready_with_cancel(&CancellationToken::new())
            .await
    }

    /// Cancellable variant of [`Self::ensure_ready`]. When `cancel` fires, the
    /// wait stops promptly, in-flight connection tasks are aborted, and
    /// unfinished servers stay `Pending` for a later attempt. Cancellation is
    /// bounded by the per-server connect timeout otherwise.
    pub async fn ensure_ready_with_cancel(&mut self, cancel: &CancellationToken) -> bool {
        let mut changed = false;
        if cancel.is_cancelled() {
            self.abort_pending();
            return false;
        }
        let pending = std::mem::take(&mut self.pending);
        let mut pending = pending.into_iter();
        while let Some((name, mut join)) = pending.next() {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    join.abort();
                    for (_, remaining) in pending {
                        remaining.abort();
                    }
                    return changed;
                }
                result = &mut join => result,
            };
            let result = match result {
                Ok(result) => result,
                Err(error) => Err(LoomError::new(
                    ErrorKind::Internal,
                    format!("MCP server `{name}` connection task failed: {error}"),
                )),
            };
            changed |= self.apply_outcome(name, result);
        }
        let remaining: Vec<(String, McpServerConfig)> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                !config.disabled
                    && !self.pending.contains_key(*name)
                    && matches!(self.state.get(*name), Some(McpServerState::Pending) | None)
            })
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        if !remaining.is_empty() {
            let oauth_store = self.oauth_store.clone();
            let timeout = self.connect_timeout;
            let futures = remaining.into_iter().map(|(name, config)| {
                let oauth_store = oauth_store.clone();
                let task_name = name.clone();
                async move {
                    let result = guarded_connect(task_name, config, timeout, oauth_store).await;
                    (name, result)
                }
            });
            let futures: Vec<_> = futures.collect();
            let results = tokio::select! {
                biased;
                _ = cancel.cancelled() => return changed,
                results = futures::future::join_all(futures) => results,
            };
            for (name, result) in results {
                changed |= self.apply_outcome(name, result);
            }
        }
        let synced = tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            _ = self.sync_listeners() => true,
        };
        if !synced {
            return changed;
        }
        changed |= self.drain_refresh_outcomes();
        changed
    }

    async fn sync_listeners(&mut self) {
        let names: Vec<String> = self.listeners.keys().cloned().collect();
        let mut acks = Vec::new();
        for name in names {
            let Some(listener) = self.listeners.get(&name) else {
                continue;
            };
            let (tx, rx) = oneshot::channel();
            if listener.commands.send(ListenerCommand::Sync(tx)).is_ok() {
                acks.push(rx);
            } else if let Some(listener) = self.listeners.remove(&name) {
                listener.handle.abort();
            }
        }
        if acks.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(self.connect_timeout, futures::future::join_all(acks)).await;
    }

    fn drain_refresh_outcomes(&mut self) -> bool {
        let mut changed = false;
        while let Ok((name, result)) = self.refresh_rx.try_recv() {
            if !self.settings.servers.contains_key(&name) || !self.clients.contains_key(&name) {
                continue;
            }
            changed |= self.apply_refresh_outcome(name, result);
        }
        changed
    }

    fn apply_outcome(&mut self, name: String, result: Result<ServerSetup, LoomError>) -> bool {
        match result {
            Ok(setup) => {
                let ServerSetup { client, discovered } = setup;
                self.last_errors.remove(&name);
                self.state.insert(
                    name.clone(),
                    McpServerState::Connected {
                        tools: discovered.tool_count,
                        resources: discovered.resource_count,
                    },
                );
                if let Some(previous) = self.clients.insert(name.clone(), client.clone()) {
                    close_clients_detached(std::iter::once(previous));
                }
                let _ = self.set_server_contents(&name, discovered);
                self.start_listener(&name, client);
                true
            }
            Err(error) => {
                self.state.insert(
                    name,
                    McpServerState::Failed {
                        error: error.message,
                    },
                );
                false
            }
        }
    }

    fn apply_refresh_outcome(
        &mut self,
        name: String,
        result: Result<DiscoveredServer, LoomError>,
    ) -> bool {
        match result {
            Ok(discovered) => {
                self.last_errors.remove(&name);
                self.state.insert(
                    name.clone(),
                    McpServerState::Connected {
                        tools: discovered.tool_count,
                        resources: discovered.resource_count,
                    },
                );
                self.set_server_contents(&name, discovered)
            }
            Err(error) => {
                // Keep the previously discovered tools usable; record the
                // refresh error so `/mcp` surfaces it.
                self.last_errors.insert(name, error.message);
                false
            }
        }
    }

    fn set_server_contents(&mut self, name: &str, discovered: DiscoveredServer) -> bool {
        let old_signature = self
            .server_tools
            .get(name)
            .map(|tools| tool_signature(tools));
        self.server_tools.insert(name.to_string(), discovered.tools);
        self.server_groups
            .insert(name.to_string(), discovered.group);
        self.tools = self
            .server_tools
            .values()
            .flat_map(|tools| tools.iter().cloned())
            .collect();
        self.groups = self.server_groups.values().cloned().collect();
        let new_signature = self
            .server_tools
            .get(name)
            .map(|tools| tool_signature(tools));
        old_signature != new_signature
    }

    fn start_listener(&mut self, name: &str, client: Arc<McpClient>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(notifications) = client.take_notifications() else {
            return;
        };
        let (commands_tx, commands_rx) = unbounded_channel();
        let results = self.refresh_tx.clone();
        let task_name = name.to_string();
        let timeout = self.connect_timeout;
        let join = handle.spawn(async move {
            listen_for_refreshes(
                task_name,
                client,
                notifications,
                commands_rx,
                results,
                timeout,
            )
            .await;
        });
        if let Some(previous) = self.listeners.insert(
            name.to_string(),
            ListenerHandle {
                commands: commands_tx,
                handle: join,
            },
        ) {
            previous.handle.abort();
        }
    }

    /// Reload settings from the host-supplied config paths, replacing
    /// connections and tools with freshly loaded servers.
    pub fn reload(&mut self) -> Result<(), LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Err(config_error(
                "MCP settings are injected; config files cannot be reloaded",
            ));
        }
        let settings = self.config.load()?;
        self.replace_settings(settings);
        Ok(())
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.teardown_connections();
    }
}
