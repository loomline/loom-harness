//! MCP connection lifecycle, config diff reconnect, background list-change
//! listeners, and on-demand lazy loading coordination.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::error::ErrorKind;
use loom_core::{CancellationToken, LoomError, Tool, ToolGroup, ToolOrigin};
use loom_mcp::{McpClient, OAuthTokenStore};
use loom_providers::ApiKeyStore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use super::config::{McpConfig, McpServerConfig, McpSettings, config_error};
use super::connect::{RawDiscovered, ServerSetup, build_discovered, guarded_connect};
use super::diff::{DiffAction, ResolvedServerEntry, classify_existing, resolve_server_entry};
use super::expose::{build_exposed_tools, tool_signature};
use super::lazy::{LazyServerSpec, McpLazyLoader, McpLazyState};
use super::listener::{
    ListenerHandle, RefreshEvent, RefreshOutcome, spawn_listener, sync_all_listeners,
};
use super::{McpConnectPolicy, McpServerState, McpServerStatus, format_statuses_with_hint};

/// Upper bound for connecting one MCP server and listing its tools/resources.
pub const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum automatic lazy reconnect attempts after a server fails or disconnects.
pub const MAX_MCP_RECONNECT_ATTEMPTS: u32 = 3;
/// Default base exponential backoff delay before automatic reconnect attempts.
pub const DEFAULT_MCP_RECONNECT_BACKOFF: Duration = Duration::from_millis(500);

/// Options configuring a [`McpManager`] constructed via [`McpManager::new_with_options`].
#[derive(Clone, Default)]
pub struct McpManagerOptions {
    pub connect_timeout: Option<Duration>,
    pub reconnect_base_backoff: Option<Duration>,
    pub oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    pub workspace_root: Option<PathBuf>,
    pub api_key_store: Option<Arc<dyn ApiKeyStore>>,
    pub connect_policy: McpConnectPolicy,
}

/// Owns MCP settings and per-server connections for one host-supplied config.
pub struct McpManager {
    config: McpConfig,
    connect_timeout: Duration,
    max_reconnect_attempts: u32,
    reconnect_base_backoff: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    workspace_root: Option<PathBuf>,
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    connect_policy: McpConnectPolicy,
    settings: McpSettings,
    resolved_entries: BTreeMap<String, ResolvedServerEntry>,
    raw_discovered: BTreeMap<String, RawDiscovered>,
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
    lazy_state: Arc<McpLazyState>,
}

/// Best-effort transport shutdown for clients leaving the manager. Each close
/// runs detached so replacing settings or dropping the manager never blocks on
/// network or process shutdown.
pub(super) fn close_clients_detached(clients: impl IntoIterator<Item = Arc<McpClient>>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    for client in clients {
        handle.spawn(async move { client.close().await });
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
    /// memory-backed store in embedded sessions).
    pub fn new_with_oauth_store(
        config: McpConfig,
        oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout_and_oauth(config, MCP_CONNECT_TIMEOUT, oauth_store)
    }

    /// Legacy constructor preserving eager background connection behavior for
    /// direct `McpManager` callers. Prefer [`Self::new_with_options`] for
    /// `McpConnectPolicy::OnDemand`, `workspace_root`, and `ApiKeyStore` plumbing.
    pub fn new_with_timeout_and_oauth(
        config: McpConfig,
        connect_timeout: Duration,
        oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    ) -> Result<Self, LoomError> {
        Self::new_with_options(
            config,
            McpManagerOptions {
                connect_timeout: Some(connect_timeout),
                oauth_store,
                connect_policy: McpConnectPolicy::Eager,
                ..McpManagerOptions::default()
            },
        )
    }

    /// Construct a manager with explicit host seams (workspace root for
    /// relative `cwd`, `ApiKeyStore` for `${VAR}` references, connect policy).
    pub fn new_with_options(
        config: McpConfig,
        options: McpManagerOptions,
    ) -> Result<Self, LoomError> {
        let settings = config.load()?;
        let (refresh_tx, refresh_rx) = unbounded_channel();
        let mut manager = Self {
            config,
            connect_timeout: options.connect_timeout.unwrap_or(MCP_CONNECT_TIMEOUT),
            max_reconnect_attempts: MAX_MCP_RECONNECT_ATTEMPTS,
            reconnect_base_backoff: options
                .reconnect_base_backoff
                .unwrap_or(DEFAULT_MCP_RECONNECT_BACKOFF),
            oauth_store: options.oauth_store,
            workspace_root: options.workspace_root,
            api_key_store: options.api_key_store,
            connect_policy: options.connect_policy,
            settings: McpSettings::default(),
            resolved_entries: BTreeMap::new(),
            raw_discovered: BTreeMap::new(),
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
            lazy_state: Arc::new(McpLazyState::new()),
        };
        let _ = manager.replace_settings(settings);
        Ok(manager)
    }

    /// Configure the base exponential backoff used before lazy reconnect
    /// attempts (each retry doubles the delay up to [`MAX_MCP_RECONNECT_ATTEMPTS`]).
    pub fn with_reconnect_backoff(mut self, base_backoff: Duration) -> Self {
        self.reconnect_base_backoff = base_backoff;
        self
    }

    /// Configure the workspace root used to resolve relative `cwd` entries and
    /// re-apply diffed settings.
    pub fn with_workspace_root(mut self, root: Option<PathBuf>) -> Self {
        self.workspace_root = root;
        let settings = self.settings.clone();
        let _ = self.replace_settings(settings);
        self
    }

    /// Configure the [`ApiKeyStore`] used to resolve `${VAR}` references and
    /// re-apply diffed settings.
    pub fn with_api_key_store(mut self, store: Option<Arc<dyn ApiKeyStore>>) -> Self {
        self.api_key_store = store;
        let settings = self.settings.clone();
        let _ = self.replace_settings(settings);
        self
    }

    pub fn connect_policy(&self) -> McpConnectPolicy {
        self.connect_policy
    }

    /// Return a non-blocking [`McpLazyLoader`] exposing currently `Idle`
    /// `mcp:<server>` groups for `ToolSearchTool`.
    pub fn lazy_loader(&self) -> McpLazyLoader {
        McpLazyLoader::new(Arc::clone(&self.lazy_state))
    }

    /// Return the default idle state for the configured [`McpConnectPolicy`].
    fn initial_state(&self) -> McpServerState {
        match self.connect_policy {
            McpConnectPolicy::OnDemand => McpServerState::Idle,
            McpConnectPolicy::Background | McpConnectPolicy::Eager => McpServerState::Pending,
        }
    }

    fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let multiplier = 1u32.checked_shl(attempt.min(30)).unwrap_or(u32::MAX);
        self.reconnect_base_backoff
            .checked_mul(multiplier)
            .unwrap_or(Duration::from_secs(60))
    }

    fn resolve_entry(&self, raw: &McpServerConfig) -> Result<ResolvedServerEntry, String> {
        let lookup = |name: &str| {
            self.api_key_store
                .as_ref()
                .and_then(|store| store.get(name))
        };
        resolve_server_entry(
            raw,
            self.connect_timeout,
            self.workspace_root.as_deref(),
            &lookup,
        )
    }

    fn sync_lazy_state(&self) {
        let mut specs = BTreeMap::new();
        for (name, config) in &self.settings.servers {
            if config.disabled {
                continue;
            }
            if !matches!(self.state.get(name), Some(McpServerState::Idle)) {
                continue;
            }
            let Some(entry) = self.resolved_entries.get(name).cloned() else {
                continue;
            };
            specs.insert(
                name.clone(),
                LazyServerSpec {
                    name: name.clone(),
                    group_name: format!("mcp:{name}"),
                    description: format!("Tools and resources from MCP server {name}"),
                    entry,
                    oauth_store: self.oauth_store.clone(),
                },
            );
        }
        self.lazy_state.sync_idle(specs);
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

    fn reset_states_to_initial(&mut self) {
        let initial = self.initial_state();
        self.state.clear();
        for name in self.settings.servers.keys() {
            self.state.insert(name.clone(), initial.clone());
        }
    }

    fn teardown_single_server(&mut self, name: &str) {
        if let Some(handle) = self.pending.remove(name) {
            handle.abort();
        }
        if let Some(listener) = self.listeners.remove(name) {
            listener.handle.abort();
        }
        if let Some(client) = self.clients.remove(name) {
            close_clients_detached(std::iter::once(client));
        }
        self.raw_discovered.remove(name);
        self.resolved_entries.remove(name);
        self.server_tools.remove(name);
        self.server_groups.remove(name);
        self.last_errors.remove(name);
        self.reconnect_attempts.remove(name);
        self.next_reconnect_at.remove(name);
    }

    /// Tear down all in-flight and established MCP connections, clear
    /// discovered tools/groups, and reset configured servers to initial state.
    /// Keeps `resolved_entries` so a subsequent `ensure_ready()` or
    /// `connect_servers()` after `cancel()`/`shutdown()` can reconnect.
    fn teardown_connections(&mut self) {
        self.lazy_state.bump_generation();
        self.abort_pending();
        self.abort_listeners();
        self.drain_refresh_channel();
        close_clients_detached(std::mem::take(&mut self.clients).into_values());
        self.raw_discovered.clear();
        self.server_tools.clear();
        self.resolved_server_tools.clear();
        self.server_groups.clear();
        self.last_errors.clear();
        self.reconnect_attempts.clear();
        self.next_reconnect_at.clear();
        self.tools.clear();
        self.groups.clear();
        self.reset_states_to_initial();
        self.sync_lazy_state();
    }

    /// Cancel MCP connection work and close connected clients. Configured
    /// servers return to `Idle` (or `Pending` for background/eager).
    pub fn cancel(&mut self) {
        self.teardown_connections();
    }

    /// Shut down MCP connections and background tasks. Idempotent.
    pub fn shutdown(&mut self) {
        self.teardown_connections();
    }

    /// Diff `new_settings` against current resolved entries:
    /// - Removed/disabled servers are torn down.
    /// - Unchanged servers keep their live transport and state untouched.
    /// - Wrapper-only changes (`trust_annotations`, `tool_filter`) re-wrap
    ///   cached raw tools without reconnecting.
    /// - Added or transport-changed servers are torn down (if previously
    ///   present) and initialized per `connect_policy`.
    ///
    /// Returns the names of previously-connected servers whose transport
    /// changed (so `/mcp reload` in `OnDemand` mode can reconnect them while
    /// leaving newly-added servers `Idle`).
    fn replace_settings(&mut self, new_settings: McpSettings) -> Vec<String> {
        let _ = self.drain_lazy_outcomes();
        self.lazy_state.bump_generation();

        let previous_names: Vec<String> = self.settings.servers.keys().cloned().collect();
        let mut previously_connected_changed = Vec::new();
        for name in previous_names {
            let removed_or_disabled = match new_settings.servers.get(&name) {
                None => true,
                Some(cfg) => cfg.disabled,
            };
            if removed_or_disabled {
                self.teardown_single_server(&name);
                self.state.remove(&name);
            }
        }

        let initial = self.initial_state();
        for (name, raw_cfg) in &new_settings.servers {
            if raw_cfg.disabled {
                self.state.insert(name.clone(), initial.clone());
                continue;
            }
            let was_connected =
                matches!(self.state.get(name), Some(McpServerState::Connected { .. }));
            match self.resolve_entry(raw_cfg) {
                Ok(entry) => {
                    let action = classify_existing(
                        self.resolved_entries.get(name),
                        &entry,
                        was_connected,
                        self.raw_discovered.contains_key(name),
                    );
                    match action {
                        DiffAction::Keep => {
                            let is_failed =
                                matches!(self.state.get(name), Some(McpServerState::Failed { .. }));
                            if is_failed {
                                // Explicit reload/re-apply resets retry budget
                                // for failed servers while keeping healthy
                                // connected servers untouched.
                                self.reconnect_attempts.remove(name);
                                self.next_reconnect_at.remove(name);
                                self.last_errors.remove(name);
                                self.state.insert(name.clone(), initial.clone());
                            } else {
                                self.state
                                    .entry(name.clone())
                                    .or_insert_with(|| initial.clone());
                            }
                            self.resolved_entries.insert(name.clone(), entry);
                        }
                        DiffAction::RewrapOnly => {
                            if let (Some(client), Some(raw)) = (
                                self.clients.get(name).cloned(),
                                self.raw_discovered.get(name),
                            ) {
                                let discovered =
                                    build_discovered(name, &client, raw, &entry.wrapper);
                                self.state.insert(
                                    name.clone(),
                                    McpServerState::Connected {
                                        tools: discovered.tool_count,
                                        resources: discovered.resource_count,
                                    },
                                );
                                self.server_tools.insert(name.clone(), discovered.tools);
                                self.server_groups.insert(name.clone(), discovered.group);
                            }
                            self.resolved_entries.insert(name.clone(), entry);
                        }
                        DiffAction::Reconnect => {
                            if was_connected {
                                previously_connected_changed.push(name.clone());
                            }
                            self.teardown_single_server(name);
                            self.resolved_entries.insert(name.clone(), entry);
                            self.state.insert(name.clone(), initial.clone());
                        }
                    }
                }
                Err(error) => {
                    self.teardown_single_server(name);
                    // Do not spin automatic retries on a missing `${VAR}` until
                    // config changes or the user explicitly runs `/mcp connect`.
                    self.reconnect_attempts
                        .insert(name.clone(), self.max_reconnect_attempts);
                    self.state
                        .insert(name.clone(), McpServerState::Failed { error });
                }
            }
        }

        self.settings = new_settings;
        self.rebuild_exposed_tools();
        self.sync_lazy_state();
        if self.connect_policy != McpConnectPolicy::OnDemand {
            self.start_background();
        }
        previously_connected_changed
    }

    /// Replace the user config file path and diff-reload settings from disk.
    pub fn set_user_config_path(&mut self, path: Option<PathBuf>) -> Result<(), LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Err(config_error(
                "MCP settings are injected; a user config path cannot be set",
            ));
        }
        let next_config = self.config.with_user_config_path(path);
        let settings = next_config.load()?;
        self.config = next_config;
        let _ = self.replace_settings(settings);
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
        let initial = self.initial_state();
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
                    .unwrap_or_else(|| initial.clone()),
                last_error: self.last_errors.get(name).cloned(),
            })
            .collect()
    }

    pub fn status_text(&self) -> String {
        format_statuses_with_hint(&self.statuses(), self.config.hint_path())
    }

    /// Return whether `name` is currently configured and waiting in `Idle` or
    /// `Pending` state (used to preserve persisted MCP activations across
    /// rebuilds before on-demand connection completes).
    pub(crate) fn is_server_unconnected(&self, name: &str) -> bool {
        self.settings.servers.get(name).is_some_and(|c| !c.disabled)
            && matches!(
                self.state.get(name),
                Some(McpServerState::Idle | McpServerState::Pending)
            )
    }

    /// Return whether a persisted group (`mcp:<server>`) or tool
    /// (`mcp__<sanitized>__*`) references an unconnected enabled server.
    pub(crate) fn matches_unconnected_activation(&self, name: &str) -> bool {
        if let Some(server) = name.strip_prefix("mcp:") {
            return self.is_server_unconnected(server);
        }
        self.settings.servers.keys().any(|server| {
            self.is_server_unconnected(server) && name.starts_with(&loom_mcp::mcp_namespace(server))
        })
    }

    /// Spawn concurrent connection tasks for `Pending` servers when a Tokio
    /// runtime is running. No-op for `Idle` servers.
    pub fn start_background(&mut self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let entries: Vec<(String, ResolvedServerEntry)> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                !config.disabled
                    && !self.pending.contains_key(*name)
                    && matches!(self.state.get(*name), Some(McpServerState::Pending))
            })
            .filter_map(|(name, _)| {
                self.resolved_entries
                    .get(name)
                    .cloned()
                    .map(|entry| (name.clone(), entry))
            })
            .collect();
        for (name, entry) in entries {
            let task_name = name.clone();
            let oauth_store = self.oauth_store.clone();
            let join = handle.spawn(async move {
                guarded_connect(
                    task_name,
                    entry.effective_config,
                    entry.connect_timeout,
                    oauth_store,
                    entry.wrapper,
                )
                .await
            });
            self.pending.insert(name, join);
        }
    }

    pub fn pending_group_names(&self) -> Vec<String> {
        self.lazy_state
            .pending_groups()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// Commit any connections finished mid-turn by [`McpLazyLoader`].
    pub fn drain_lazy_outcomes(&mut self) -> bool {
        let completed = self.lazy_state.drain_completed();
        let current_gen = self.lazy_state.current_generation();
        let mut changed = false;
        for item in completed {
            if item.generation != current_gen || !self.settings.servers.contains_key(&item.name) {
                if let Ok(setup) = item.result {
                    close_clients_detached(std::iter::once(setup.client));
                }
                continue;
            }
            changed |= self.apply_outcome(item.name, item.result);
        }
        changed
    }

    /// Non-blocking poll: commit completed lazy connects, harvest finished
    /// background connects, drain list-change refresh events, and detect closed
    /// clients without waiting on any pending or idle server.
    pub fn poll_ready_nonblocking(&mut self) -> bool {
        let mut changed = self.drain_lazy_outcomes();
        let finished_names: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, handle)| handle.is_finished())
            .map(|(name, _)| name.clone())
            .collect();
        for name in finished_names {
            if let Some(handle) = self.pending.remove(&name) {
                let result = match futures::FutureExt::now_or_never(handle) {
                    Some(Ok(result)) => result,
                    Some(Err(error)) => Err(LoomError::new(
                        ErrorKind::Internal,
                        format!("MCP server `{name}` connection task failed: {error}"),
                    )),
                    None => continue,
                };
                changed |= self.apply_outcome(name, result);
            }
        }
        changed |= self.drain_refresh_outcomes();
        let closed_servers: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, client)| client.is_closed())
            .map(|(name, _)| name.clone())
            .collect();
        for name in closed_servers {
            changed |= self.mark_disconnected(&name, "MCP server disconnected".to_string());
        }
        changed
    }

    /// Prepare for a turn under [`McpConnectPolicy::OnDemand`]: drain updates
    /// from already-connected servers without blocking, and connect only
    /// `Idle` servers explicitly requested by `config_active_groups`,
    /// `active_groups`, or `active_tools`.
    pub async fn prepare_turn_on_demand(
        &mut self,
        active_groups: &[String],
        active_tools: &[String],
        config_active_groups: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> bool {
        let mut changed = self.poll_ready_nonblocking();
        if !self.listeners.is_empty() && !cancel.is_cancelled() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = self.sync_listeners() => {}
            }
            changed |= self.drain_refresh_outcomes();
        }
        let mut requested: Vec<String> = Vec::new();
        let mut add_if_idle = |server: &str| {
            if self
                .settings
                .servers
                .get(server)
                .is_some_and(|c| !c.disabled)
                && matches!(self.state.get(server), Some(McpServerState::Idle))
                && !requested.iter().any(|existing| existing == server)
            {
                requested.push(server.to_string());
            }
        };
        if let Some(groups) = config_active_groups {
            for group in groups {
                if let Some(server) = group.strip_prefix("mcp:") {
                    add_if_idle(server);
                }
            }
        }
        for group in active_groups {
            if let Some(server) = group.strip_prefix("mcp:") {
                add_if_idle(server);
            }
        }
        for tool in active_tools {
            let matching: Vec<String> = self
                .settings
                .servers
                .keys()
                .filter(|server| tool.starts_with(&loom_mcp::mcp_namespace(server)))
                .cloned()
                .collect();
            for server in matching {
                add_if_idle(&server);
            }
        }
        if !requested.is_empty() {
            changed |= self.connect_servers(&requested, cancel).await;
        }
        changed
    }

    /// Explicitly connect the named enabled servers (even if `Idle` or
    /// previously `Failed`), resetting their backoff counters and re-resolving
    /// credentials first.
    pub async fn connect_servers(&mut self, names: &[String], cancel: &CancellationToken) -> bool {
        if cancel.is_cancelled() || names.is_empty() {
            return false;
        }
        let mut changed = self.drain_lazy_outcomes();
        let mut to_connect = Vec::new();
        for name in names {
            let Some(raw) = self.settings.servers.get(name).cloned() else {
                continue;
            };
            if raw.disabled
                || matches!(self.state.get(name), Some(McpServerState::Connected { .. }))
            {
                continue;
            }
            if self.pending.contains_key(name) {
                continue;
            }
            match self.resolve_entry(&raw) {
                Ok(entry) => {
                    self.reconnect_attempts.remove(name);
                    self.next_reconnect_at.remove(name);
                    self.resolved_entries.insert(name.clone(), entry.clone());
                    to_connect.push((name.clone(), entry));
                }
                Err(error) => {
                    self.reconnect_attempts
                        .insert(name.clone(), self.max_reconnect_attempts);
                    self.state
                        .insert(name.clone(), McpServerState::Failed { error });
                }
            }
        }
        if to_connect.is_empty() {
            self.sync_lazy_state();
            return changed;
        }
        let oauth_store = self.oauth_store.clone();
        let futures: Vec<_> = to_connect
            .into_iter()
            .map(|(name, entry)| {
                let oauth_store = oauth_store.clone();
                let task_name = name.clone();
                async move {
                    let result = guarded_connect(
                        task_name,
                        entry.effective_config,
                        entry.connect_timeout,
                        oauth_store,
                        entry.wrapper,
                    )
                    .await;
                    (name, result)
                }
            })
            .collect();
        let results = tokio::select! {
            biased;
            _ = cancel.cancelled() => return changed,
            results = futures::future::join_all(futures) => results,
        };
        for (name, result) in results {
            changed |= self.apply_outcome(name, result);
        }
        changed
    }

    /// Explicitly connect all enabled servers that are not currently connected.
    pub async fn connect_all(&mut self, cancel: &CancellationToken) -> bool {
        let names: Vec<String> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                !config.disabled
                    && !matches!(
                        self.state.get(*name),
                        Some(McpServerState::Connected { .. })
                    )
            })
            .map(|(name, _)| name.clone())
            .collect();
        self.connect_servers(&names, cancel).await
    }

    /// Await in-flight connections (or run them now), then wait for pending
    /// notification-driven refreshes and incorporate their results.
    pub async fn ensure_ready(&mut self) -> bool {
        self.ensure_ready_with_cancel(&CancellationToken::new())
            .await
    }

    /// Cancellable variant of [`Self::ensure_ready`].
    pub async fn ensure_ready_with_cancel(&mut self, cancel: &CancellationToken) -> bool {
        let mut changed = self.drain_lazy_outcomes();
        let mut disconnected_this_pass = HashSet::new();
        if cancel.is_cancelled() {
            self.abort_pending();
            return changed;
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
        let remaining: Vec<(String, ResolvedServerEntry)> = self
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
                    Some(McpServerState::Idle) => false,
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
            .filter_map(|(name, _)| {
                self.resolved_entries
                    .get(name)
                    .cloned()
                    .map(|entry| (name.clone(), entry))
            })
            .collect();
        if !remaining.is_empty() {
            let oauth_store = self.oauth_store.clone();
            let futures: Vec<_> = remaining
                .into_iter()
                .map(|(name, entry)| {
                    let oauth_store = oauth_store.clone();
                    let task_name = name.clone();
                    async move {
                        let result = guarded_connect(
                            task_name,
                            entry.effective_config,
                            entry.connect_timeout,
                            oauth_store,
                            entry.wrapper,
                        )
                        .await;
                        (name, result)
                    }
                })
                .collect();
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
        sync_all_listeners(&mut self.listeners, self.connect_timeout).await;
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
        self.raw_discovered.remove(name);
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
        self.sync_lazy_state();
        was_connected || removed_tools || removed_group || tools_changed
    }

    fn apply_outcome(&mut self, name: String, result: Result<ServerSetup, LoomError>) -> bool {
        match result {
            Ok(setup) => {
                let ServerSetup {
                    client,
                    raw,
                    discovered,
                } = setup;
                self.last_errors.remove(&name);
                self.reconnect_attempts.remove(&name);
                self.next_reconnect_at.remove(&name);
                self.raw_discovered.insert(name.clone(), raw);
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
                self.sync_lazy_state();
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
                self.sync_lazy_state();
                false
            }
        }
    }

    fn apply_refresh_outcome(
        &mut self,
        name: String,
        result: Result<RawDiscovered, LoomError>,
    ) -> bool {
        match result {
            Ok(raw) => {
                let Some(client) = self.clients.get(&name).cloned() else {
                    return false;
                };
                let wrapper = self
                    .resolved_entries
                    .get(&name)
                    .map(|entry| entry.wrapper.clone())
                    .unwrap_or_default();
                let discovered = build_discovered(&name, &client, &raw, &wrapper);
                self.raw_discovered.insert(name.clone(), raw);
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
                self.last_errors.insert(name, error.message);
                false
            }
        }
    }

    fn rebuild_exposed_tools(&mut self) -> bool {
        let old_signature = tool_signature(&self.tools);
        let exposed = build_exposed_tools(&self.server_tools, &self.server_groups);
        self.resolved_server_tools = exposed.by_server;
        self.tools = exposed.tools;
        self.groups = exposed.groups;
        old_signature != tool_signature(&self.tools)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn set_server_contents(
        &mut self,
        name: &str,
        discovered: super::connect::DiscoveredServer,
    ) -> bool {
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

    fn start_listener(&mut self, name: &str, client: Arc<McpClient>) {
        spawn_listener(
            &mut self.listeners,
            &self.refresh_tx,
            name,
            client,
            self.connect_timeout,
        );
    }

    /// Reload settings from the host-supplied config paths using diff-based
    /// reconnection: unchanged connected servers stay alive and wrapper-only
    /// changes re-wrap cached tools without reconnecting.
    pub fn reload(&mut self) -> Result<(), LoomError> {
        self.reload_diff().map(|_| ())
    }

    /// Diff-reload returning previously-connected servers whose transport
    /// changed so `/mcp reload` can reconnect them in `OnDemand` mode.
    pub(super) fn reload_diff(&mut self) -> Result<Vec<String>, LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Err(config_error(
                "MCP settings are injected; config files cannot be reloaded",
            ));
        }
        let settings = self.config.load()?;
        Ok(self.replace_settings(settings))
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.teardown_connections();
    }
}
