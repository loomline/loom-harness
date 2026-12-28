//! MCP connection lifecycle, config diff reconnect, background list-change
//! listeners, and on-demand lazy loading coordination.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use loom_core::{LoomError, Tool, ToolGroup, ToolOrigin};
use loom_mcp::{McpClient, OAuthTokenStore};
use loom_providers::ApiKeyStore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use super::config::{McpConfig, McpServerConfig, McpSettings};
use super::connect::{RawDiscovered, ServerSetup};
use super::diff::ResolvedServerEntry;
use super::lazy::{McpLazyLoader, McpLazyState};
use super::listener::{ListenerHandle, RefreshOutcome};
use super::{McpConnectPolicy, McpServerState, McpServerStatus, format_statuses_with_hint};

mod connect;
mod lifecycle;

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
    base_settings: McpSettings,
    extension_servers: BTreeMap<String, McpServerConfig>,
    settings: McpSettings,
    resolved_entries: BTreeMap<String, ResolvedServerEntry>,
    raw_discovered: BTreeMap<String, RawDiscovered>,
    state: BTreeMap<String, McpServerState>,
    pending: BTreeMap<String, JoinHandle<Result<ServerSetup, LoomError>>>,
    clients: BTreeMap<String, Arc<McpClient>>,
    server_generations: BTreeMap<String, Arc<AtomicU64>>,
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
        let base_settings = config.load()?;
        let effective = base_settings.clone();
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
            base_settings,
            extension_servers: BTreeMap::new(),
            settings: McpSettings::default(),
            resolved_entries: BTreeMap::new(),
            raw_discovered: BTreeMap::new(),
            state: BTreeMap::new(),
            pending: BTreeMap::new(),
            clients: BTreeMap::new(),
            server_generations: BTreeMap::new(),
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
        let _ = manager.replace_settings(effective);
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

    pub fn base_settings(&self) -> &McpSettings {
        &self.base_settings
    }

    pub fn extension_servers(&self) -> &BTreeMap<String, McpServerConfig> {
        &self.extension_servers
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

    /// Shared monotonic generation counter bound into adapters for `server`.
    pub fn server_generation(&self, server: &str) -> Option<Arc<AtomicU64>> {
        self.server_generations.get(server).cloned()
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

    /// Structured diagnostics for failed or degraded MCP servers.
    /// Verbose stderr blocks are moved from `summary` into `detail`.
    pub fn diagnostics(&self) -> Vec<loom_protocol::DiagnosticEntry> {
        let mut entries = Vec::new();
        for status in self.statuses() {
            if status.disabled {
                continue;
            }
            let (level, raw_error) = match (&status.state, &status.last_error) {
                (McpServerState::Failed { error }, _) => {
                    (loom_protocol::DiagnosticLevel::Error, error.as_str())
                }
                (McpServerState::Connected { .. }, Some(error)) => {
                    (loom_protocol::DiagnosticLevel::Warning, error.as_str())
                }
                _ => continue,
            };
            let (headline, detail) = split_mcp_stderr(raw_error);
            entries.push(loom_protocol::DiagnosticEntry {
                key: format!("mcp:{}", status.name),
                source: "mcp".to_string(),
                level,
                summary: format!("{}: {headline}", status.name),
                detail,
                remediation: Some("run /mcp to inspect or reconnect".to_string()),
            });
        }
        entries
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
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.teardown_connections();
    }
}

/// Separate a trailing `recent stderr:` block from an MCP error headline so
/// summaries stay concise while full stderr remains available in `detail`.
fn split_mcp_stderr(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some((head, stderr)) = trimmed.split_once("\nrecent stderr:\n") {
        let head = head.trim().to_string();
        let stderr = stderr.trim();
        let detail = (!stderr.is_empty()).then(|| stderr.to_string());
        (head, detail)
    } else if let Some((head, stderr)) = trimmed.split_once("recent stderr:\n") {
        let head = head.trim().trim_end_matches(';').trim().to_string();
        let stderr = stderr.trim();
        let detail = (!stderr.is_empty()).then(|| stderr.to_string());
        (head, detail)
    } else if let Some((head, stderr)) = trimmed.split_once("recent stderr:") {
        let head = head.trim().trim_end_matches(';').trim().to_string();
        let stderr = stderr.trim();
        let detail = (!stderr.is_empty()).then(|| stderr.to_string());
        (head, detail)
    } else {
        (trimmed.to_string(), None)
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::split_mcp_stderr;

    #[test]
    fn split_mcp_stderr_moves_stderr_block_to_detail() {
        let raw = "MCP server exited with code 1\nrecent stderr:\nline one\nline two";
        let (summary, detail) = split_mcp_stderr(raw);
        assert_eq!(summary, "MCP server exited with code 1");
        assert_eq!(detail.as_deref(), Some("line one\nline two"));

        let plain = "connection refused";
        let (summary, detail) = split_mcp_stderr(plain);
        assert_eq!(summary, "connection refused");
        assert_eq!(detail, None);
    }
}
