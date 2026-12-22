//! MCP connection lifecycle, background list-change listeners, and readiness.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{
    CancellationToken, ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext, ToolExposure,
    ToolGroup, ToolOrigin, ToolResult, ToolScope,
};
use loom_mcp::{
    MAX_TOOL_NAME_LENGTH, McpClient, OAuthTokenStore, ServerNotification, create_mcp_tool_name,
};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::config::{McpConfig, McpServerConfig, McpSettings, config_error};
use super::connect::{DiscoveredServer, ServerSetup, discover_server, guarded_connect};
use super::{McpServerState, McpServerStatus, format_statuses_with_hint};

/// Upper bound for connecting one MCP server and listing its tools/resources.
pub const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum automatic lazy reconnect attempts after a server fails or disconnects.
pub const MAX_MCP_RECONNECT_ATTEMPTS: u32 = 3;
/// Default base exponential backoff delay before automatic reconnect attempts.
pub const DEFAULT_MCP_RECONNECT_BACKOFF: Duration = Duration::from_millis(500);

const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";
const RESOURCES_LIST_CHANGED: &str = "notifications/resources/list_changed";

enum RefreshEvent {
    Refreshed(Result<DiscoveredServer, LoomError>),
    Disconnected(String),
}

type RefreshOutcome = (String, RefreshEvent);

struct DisambiguatedTool {
    inner: Arc<dyn Tool>,
    exposed_name: String,
}

#[async_trait]
impl Tool for DisambiguatedTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    fn timeout(&self) -> Option<Duration> {
        self.inner.timeout()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.inner.execution_mode()
    }

    fn scope(&self) -> ToolScope {
        self.inner.scope()
    }

    fn exposure(&self) -> ToolExposure {
        self.inner.exposure()
    }

    fn namespace(&self) -> Option<&str> {
        self.inner.namespace()
    }

    fn default_active(&self) -> bool {
        self.inner.default_active()
    }

    fn annotations(&self) -> ToolAnnotations {
        self.inner.annotations()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.inner.execute(args, ctx).await
    }
}

fn disambiguate_tool_name(server: &str, original: &str, taken: &HashSet<String>) -> String {
    let candidate = create_mcp_tool_name(server, original, |name| taken.contains(name));
    if !taken.contains(&candidate) {
        return candidate;
    }
    for index in 2u64.. {
        let suffix = format!("_{index}");
        let keep = MAX_TOOL_NAME_LENGTH.saturating_sub(suffix.len());
        let prefix: String = candidate.chars().take(keep).collect();
        let indexed = format!("{prefix}{suffix}");
        if !taken.contains(&indexed) {
            return indexed;
        }
    }
    unreachable!("unbounded counter always finds a free tool name")
}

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
    max_reconnect_attempts: u32,
    reconnect_base_backoff: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    settings: McpSettings,
    state: BTreeMap<String, McpServerState>,
    pending: BTreeMap<String, JoinHandle<Result<ServerSetup, LoomError>>>,
    clients: BTreeMap<String, Arc<McpClient>>,
    server_tools: BTreeMap<String, Vec<Arc<dyn Tool>>>,
    resolved_server_tools: BTreeMap<String, Vec<Arc<dyn Tool>>>,
    server_groups: BTreeMap<String, ToolGroup>,
    listeners: BTreeMap<String, ListenerHandle>,
    refresh_tx: UnboundedSender<RefreshOutcome>,
    refresh_rx: UnboundedReceiver<RefreshOutcome>,
    last_errors: BTreeMap<String, String>,
    reconnect_attempts: BTreeMap<String, u32>,
    next_reconnect_at: BTreeMap<String, Instant>,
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
    trust_annotations: bool,
) -> Result<DiscoveredServer, LoomError> {
    match tokio::time::timeout(timeout, discover_server(name, client, trust_annotations)).await {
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
/// pending notification to be refreshed before acknowledging. When the
/// notification stream closes (EOF or transport error), a `Disconnected` event
/// is queued before exiting.
async fn listen_for_refreshes(
    name: String,
    client: Arc<McpClient>,
    mut notifications: UnboundedReceiver<ServerNotification>,
    mut commands: UnboundedReceiver<ListenerCommand>,
    results: UnboundedSender<RefreshOutcome>,
    timeout: Duration,
    trust_annotations: bool,
) {
    let mut dirty = false;
    loop {
        tokio::select! {
            biased;
            notification = notifications.recv() => {
                let Some(notification) = notification else {
                    let _ = results.send((
                        name,
                        RefreshEvent::Disconnected("MCP server disconnected".to_string()),
                    ));
                    break;
                };
                if is_list_changed(&notification.method) {
                    dirty = true;
                }
                if dirty {
                    dirty = false;
                    let result =
                        refresh_discovery(&name, &client, timeout, trust_annotations).await;
                    if results
                        .send((name.clone(), RefreshEvent::Refreshed(result)))
                        .is_err()
                    {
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
                let mut disconnected = false;
                loop {
                    match notifications.try_recv() {
                        Ok(notification) => {
                            if is_list_changed(&notification.method) {
                                dirty = true;
                            }
                        }
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if disconnected {
                    let _ = results.send((
                        name,
                        RefreshEvent::Disconnected("MCP server disconnected".to_string()),
                    ));
                    let _ = ack.send(());
                    break;
                }
                if dirty {
                    dirty = false;
                    let result =
                        refresh_discovery(&name, &client, timeout, trust_annotations).await;
                    if results
                        .send((name.clone(), RefreshEvent::Refreshed(result)))
                        .is_err()
                    {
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
            max_reconnect_attempts: MAX_MCP_RECONNECT_ATTEMPTS,
            reconnect_base_backoff: DEFAULT_MCP_RECONNECT_BACKOFF,
            oauth_store,
            settings: McpSettings::default(),
            state: BTreeMap::new(),
            pending: BTreeMap::new(),
            clients: BTreeMap::new(),
            server_tools: BTreeMap::new(),
            resolved_server_tools: BTreeMap::new(),
            server_groups: BTreeMap::new(),
            listeners: BTreeMap::new(),
            refresh_tx,
            refresh_rx,
            last_errors: BTreeMap::new(),
            reconnect_attempts: BTreeMap::new(),
            next_reconnect_at: BTreeMap::new(),
            tools: Vec::new(),
            groups: Vec::new(),
        };
        manager.replace_settings(settings);
        Ok(manager)
    }

    /// Configure the base exponential backoff used before lazy reconnect
    /// attempts (each retry doubles the delay up to [`MAX_MCP_RECONNECT_ATTEMPTS`]).
    pub fn with_reconnect_backoff(mut self, base_backoff: Duration) -> Self {
        self.reconnect_base_backoff = base_backoff;
        self
    }

    fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let multiplier = 1u32.checked_shl(attempt.min(30)).unwrap_or(u32::MAX);
        self.reconnect_base_backoff
            .checked_mul(multiplier)
            .unwrap_or(Duration::from_secs(60))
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
        self.resolved_server_tools.clear();
        self.server_groups.clear();
        self.last_errors.clear();
        self.reconnect_attempts.clear();
        self.next_reconnect_at.clear();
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
        self.resolved_server_tools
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
    /// unfinished servers stay `Pending` for a later attempt. Closed clients
    /// transition to `Failed` and drop their stale tools before bounded lazy
    /// reconnect attempts run on subsequent calls. Cancellation is bounded by
    /// the per-server connect timeout otherwise.
    pub async fn ensure_ready_with_cancel(&mut self, cancel: &CancellationToken) -> bool {
        let mut changed = false;
        let mut disconnected_this_pass = HashSet::new();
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
        let closed_servers: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, client)| client.is_closed())
            .map(|(name, _)| name.clone())
            .collect();
        for name in closed_servers {
            if self.mark_disconnected(&name, "MCP server disconnected".to_string()) {
                changed = true;
            }
            disconnected_this_pass.insert(name);
        }
        let now = Instant::now();
        let remaining: Vec<(String, McpServerConfig)> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                if config.disabled
                    || self.pending.contains_key(*name)
                    || disconnected_this_pass.contains(*name)
                {
                    return false;
                }
                match self.state.get(*name) {
                    Some(McpServerState::Pending) | None => true,
                    Some(McpServerState::Failed { .. }) => {
                        let attempts = self.reconnect_attempts.get(*name).copied().unwrap_or(0);
                        attempts < self.max_reconnect_attempts
                            && self
                                .next_reconnect_at
                                .get(*name)
                                .is_none_or(|deadline| now >= *deadline)
                    }
                    Some(McpServerState::Connected { .. }) => false,
                }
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
        let closed_after_sync: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, client)| client.is_closed())
            .map(|(name, _)| name.clone())
            .collect();
        for name in closed_after_sync {
            changed |= self.mark_disconnected(&name, "MCP server disconnected".to_string());
        }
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
        while let Ok((name, event)) = self.refresh_rx.try_recv() {
            if !self.settings.servers.contains_key(&name) || !self.clients.contains_key(&name) {
                continue;
            }
            match event {
                RefreshEvent::Refreshed(result) => {
                    changed |= self.apply_refresh_outcome(name, result);
                }
                RefreshEvent::Disconnected(error) => {
                    changed |= self.mark_disconnected(&name, error);
                }
            }
        }
        changed
    }

    fn mark_disconnected(&mut self, name: &str, error: String) -> bool {
        let was_connected = matches!(self.state.get(name), Some(McpServerState::Connected { .. }));
        if let Some(client) = self.clients.remove(name) {
            close_clients_detached(std::iter::once(client));
        }
        if let Some(listener) = self.listeners.remove(name) {
            listener.handle.abort();
        }
        let removed_tools = self.server_tools.remove(name).is_some();
        let removed_group = self.server_groups.remove(name).is_some();
        let tools_changed = self.rebuild_exposed_tools();
        self.last_errors.insert(name.to_string(), error.clone());
        self.state
            .insert(name.to_string(), McpServerState::Failed { error });
        let attempts = self.reconnect_attempts.get(name).copied().unwrap_or(0);
        if attempts < self.max_reconnect_attempts {
            self.next_reconnect_at.insert(
                name.to_string(),
                Instant::now() + self.backoff_for_attempt(attempts),
            );
        } else {
            self.next_reconnect_at.remove(name);
        }
        was_connected || removed_tools || removed_group || tools_changed
    }

    fn apply_outcome(&mut self, name: String, result: Result<ServerSetup, LoomError>) -> bool {
        match result {
            Ok(setup) => {
                let ServerSetup { client, discovered } = setup;
                let trust_annotations = self
                    .settings
                    .servers
                    .get(&name)
                    .is_some_and(|config| config.trust_annotations);
                self.last_errors.remove(&name);
                self.reconnect_attempts.remove(&name);
                self.next_reconnect_at.remove(&name);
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
                self.start_listener(&name, client, trust_annotations);
                true
            }
            Err(error) => {
                let attempts = self.reconnect_attempts.entry(name.clone()).or_insert(0);
                *attempts += 1;
                let attempt_count = *attempts;
                if attempt_count < self.max_reconnect_attempts {
                    self.next_reconnect_at.insert(
                        name.clone(),
                        Instant::now() + self.backoff_for_attempt(attempt_count),
                    );
                } else {
                    self.next_reconnect_at.remove(&name);
                }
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

    fn rebuild_exposed_tools(&mut self) -> bool {
        let old_signature = tool_signature(&self.tools);
        let mut taken: HashSet<String> = HashSet::new();
        let mut resolved_server_tools: BTreeMap<String, Vec<Arc<dyn Tool>>> = BTreeMap::new();
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut groups: Vec<ToolGroup> = Vec::new();

        // `server_tools` is a `BTreeMap`, so servers are processed in
        // deterministic sorted order and cross-server collisions are
        // disambiguated consistently.
        for (server, server_tools) in &self.server_tools {
            let mut resolved_for_server = Vec::with_capacity(server_tools.len());
            let mut member_names = Vec::with_capacity(server_tools.len());
            for tool in server_tools {
                let original = tool.name();
                let exposed: Arc<dyn Tool> = if taken.insert(original.to_string()) {
                    Arc::clone(tool)
                } else {
                    let unique = disambiguate_tool_name(server, original, &taken);
                    taken.insert(unique.clone());
                    Arc::new(DisambiguatedTool {
                        inner: Arc::clone(tool),
                        exposed_name: unique,
                    })
                };
                member_names.push(exposed.name().to_string());
                tools.push(Arc::clone(&exposed));
                resolved_for_server.push(exposed);
            }
            resolved_server_tools.insert(server.clone(), resolved_for_server);
            if let Some(group) = self.server_groups.get(server) {
                groups.push(ToolGroup::new(
                    group.name.clone(),
                    group.description.clone(),
                    member_names,
                    group.default_active,
                ));
            }
        }

        self.resolved_server_tools = resolved_server_tools;
        self.tools = tools;
        self.groups = groups;
        old_signature != tool_signature(&self.tools)
    }

    fn set_server_contents(&mut self, name: &str, discovered: DiscoveredServer) -> bool {
        let old_signature = self
            .server_tools
            .get(name)
            .map(|tools| tool_signature(tools));
        self.server_tools.insert(name.to_string(), discovered.tools);
        self.server_groups
            .insert(name.to_string(), discovered.group);
        let global_changed = self.rebuild_exposed_tools();
        let new_signature = self
            .server_tools
            .get(name)
            .map(|tools| tool_signature(tools));
        global_changed || old_signature != new_signature
    }

    fn start_listener(&mut self, name: &str, client: Arc<McpClient>, trust_annotations: bool) {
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
                trust_annotations,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct StaticTool {
        name: String,
    }

    #[async_trait]
    impl Tool for StaticTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "static"
        }

        fn parameters(&self) -> Value {
            json!({})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    #[test]
    fn rebuild_exposed_tools_disambiguates_cross_server_collisions() {
        let mut manager = McpManager::new(McpConfig::settings(McpSettings::default())).unwrap();
        let colliding = "mcp__shared__collide";
        let alpha_tool: Arc<dyn Tool> = Arc::new(StaticTool {
            name: colliding.to_string(),
        });
        let beta_tool: Arc<dyn Tool> = Arc::new(StaticTool {
            name: colliding.to_string(),
        });
        manager.set_server_contents(
            "beta",
            DiscoveredServer {
                tools: vec![beta_tool],
                tool_count: 1,
                resource_count: 0,
                group: ToolGroup::new("mcp:beta", "beta", vec![colliding.to_string()], false),
            },
        );
        let changed = manager.set_server_contents(
            "alpha",
            DiscoveredServer {
                tools: vec![alpha_tool],
                tool_count: 1,
                resource_count: 0,
                group: ToolGroup::new("mcp:alpha", "alpha", vec![colliding.to_string()], false),
            },
        );
        assert!(changed);
        let names: Vec<&str> = manager.tools().iter().map(|tool| tool.name()).collect();
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], colliding, "sorted server alpha owns plain name");
        assert_ne!(names[1], colliding, "beta collision must be disambiguated");
        assert!(names[1].len() <= MAX_TOOL_NAME_LENGTH);
        let beta_group = manager
            .groups()
            .iter()
            .find(|group| group.name == "mcp:beta")
            .unwrap();
        assert_eq!(beta_group.tools, vec![names[1].to_string()]);
        let origins: Vec<(String, ToolOrigin)> = manager
            .tools_with_origins()
            .into_iter()
            .map(|(tool, origin)| (tool.name().to_string(), origin))
            .collect();
        assert_eq!(
            origins,
            vec![
                (colliding.to_string(), ToolOrigin::mcp("alpha")),
                (names[1].to_string(), ToolOrigin::mcp("beta")),
            ]
        );
    }
}
