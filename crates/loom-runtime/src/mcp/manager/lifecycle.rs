use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use loom_core::LoomError;
use loom_mcp::McpClient;

use super::super::config::{
    McpConfig, McpServerConfig, McpSettings, config_error, merge_base_and_extension_servers,
};
use super::super::connect::{RawDiscovered, ServerSetup, build_discovered};
use super::super::diff::{
    DiffAction, ResolvedServerEntry, classify_existing, resolve_server_entry,
};
use super::super::expose::{build_exposed_tools, tool_signature};
use super::super::lazy::LazyServerSpec;
use super::super::listener::{RefreshEvent, spawn_listener, sync_all_listeners};
use super::super::{McpConnectPolicy, McpServerState};
use super::{McpManager, close_clients_detached};

impl McpManager {
    pub(super) fn ensure_server_generation(&mut self, name: &str) -> Arc<AtomicU64> {
        Arc::clone(
            self.server_generations
                .entry(name.to_string())
                .or_insert_with(|| Arc::new(AtomicU64::new(1))),
        )
    }

    pub(super) fn bump_server_generation(&mut self, name: &str) -> Arc<AtomicU64> {
        let counter = self.ensure_server_generation(name);
        counter.fetch_add(1, Ordering::AcqRel);
        counter
    }

    /// Return the default idle state for the configured [`McpConnectPolicy`].
    pub(super) fn initial_state(&self) -> McpServerState {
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

    pub(super) fn resolve_entry(
        &self,
        raw: &McpServerConfig,
    ) -> Result<ResolvedServerEntry, String> {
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

    pub(super) fn sync_lazy_state(&mut self) {
        let mut specs = BTreeMap::new();
        let names: Vec<String> = self.settings.servers.keys().cloned().collect();
        for name in names {
            let Some(config) = self.settings.servers.get(&name) else {
                continue;
            };
            if config.disabled {
                continue;
            }
            if !matches!(self.state.get(&name), Some(McpServerState::Idle)) {
                continue;
            }
            let Some(entry) = self.resolved_entries.get(&name).cloned() else {
                continue;
            };
            let active_generation = self.ensure_server_generation(&name);
            specs.insert(
                name.clone(),
                LazyServerSpec {
                    name: name.clone(),
                    group_name: format!("mcp:{name}"),
                    description: format!("Tools and resources from MCP server {name}"),
                    entry,
                    oauth_store: self.oauth_store.clone(),
                    active_generation,
                },
            );
        }
        self.lazy_state.sync_idle(specs);
    }

    pub(super) fn abort_pending(&mut self) {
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

    fn disconnect_single_server(&mut self, name: &str) {
        self.bump_server_generation(name);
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
        self.server_tools.remove(name);
        self.server_groups.remove(name);
        self.last_errors.remove(name);
        self.reconnect_attempts.remove(name);
        self.next_reconnect_at.remove(name);
    }

    fn teardown_single_server(&mut self, name: &str) {
        self.disconnect_single_server(name);
        self.resolved_entries.remove(name);
    }

    /// Tear down all in-flight and established MCP connections, clear
    /// discovered tools/groups, and reset configured servers to initial state.
    /// Keeps `resolved_entries` so a subsequent `ensure_ready()` or
    /// `connect_servers()` after `cancel()`/`shutdown()` can reconnect.
    pub(super) fn teardown_connections(&mut self) {
        self.lazy_state.bump_generation();
        for counter in self.server_generations.values() {
            counter.fetch_add(1, Ordering::AcqRel);
        }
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
    pub(super) fn replace_settings(&mut self, new_settings: McpSettings) -> Vec<String> {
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
                                self.raw_discovered.get(name).cloned(),
                            ) {
                                let active_generation = self.bump_server_generation(name);
                                let discovered = build_discovered(
                                    name,
                                    &client,
                                    &raw,
                                    &entry.wrapper,
                                    active_generation,
                                );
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

    /// Replaces the active extension-contributed server layer and diff-merges
    /// it beneath `base_settings` (user/host config always takes precedence).
    pub fn set_extension_servers(
        &mut self,
        servers: BTreeMap<String, McpServerConfig>,
    ) -> Vec<String> {
        self.extension_servers = servers;
        let effective =
            merge_base_and_extension_servers(&self.base_settings, &self.extension_servers);
        self.replace_settings(effective)
    }

    /// Tears down live connections for extension-owned MCP servers (leaving
    /// user/host-configured servers untouched) and resets their state to
    /// initial so the next session reconnects cleanly on demand.
    ///
    /// Returns `true` when any exposed tool or group changed.
    pub fn shutdown_extension_servers(&mut self) -> bool {
        let base_namespaces: std::collections::BTreeSet<String> = self
            .base_settings
            .servers
            .keys()
            .map(|name| loom_mcp::mcp_namespace(name))
            .collect();
        let ext_names: Vec<String> = self
            .extension_servers
            .keys()
            .filter(|name| {
                !self.base_settings.servers.contains_key(*name)
                    && !base_namespaces.contains(&loom_mcp::mcp_namespace(name))
            })
            .cloned()
            .collect();
        if ext_names.is_empty() {
            return false;
        }
        self.lazy_state.bump_generation();
        let initial = self.initial_state();
        let mut had_surface = false;
        for name in ext_names {
            if self.server_tools.contains_key(&name)
                || self.server_groups.contains_key(&name)
                || self.clients.contains_key(&name)
                || self.pending.contains_key(&name)
            {
                had_surface = true;
            }
            self.disconnect_single_server(&name);
            self.state.insert(name, initial.clone());
        }
        let changed = self.rebuild_exposed_tools();
        self.sync_lazy_state();
        had_surface || changed
    }

    /// Replace the user config file path and diff-reload settings from disk.
    pub fn set_user_config_path(&mut self, path: Option<PathBuf>) -> Result<(), LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Err(config_error(
                "MCP settings are injected; a user config path cannot be set",
            ));
        }
        let next_config = self.config.with_user_config_path(path);
        let base_settings = next_config.load()?;
        self.config = next_config;
        self.base_settings = base_settings;
        let effective =
            merge_base_and_extension_servers(&self.base_settings, &self.extension_servers);
        let _ = self.replace_settings(effective);
        Ok(())
    }

    pub(super) async fn sync_listeners(&mut self) {
        sync_all_listeners(&mut self.listeners, self.connect_timeout).await;
    }

    pub(super) fn drain_refresh_outcomes(&mut self) -> bool {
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

    pub(super) fn mark_disconnected(&mut self, name: &str, error: String) -> bool {
        let was_connected = matches!(self.state.get(name), Some(McpServerState::Connected { .. }));
        self.bump_server_generation(name);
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

    pub(super) fn apply_outcome(
        &mut self,
        name: String,
        result: Result<ServerSetup, LoomError>,
    ) -> bool {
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
                let had_previous = self.clients.contains_key(&name);
                if let Some(previous) = self.clients.insert(name.clone(), client.clone()) {
                    close_clients_detached(std::iter::once(previous));
                }
                let discovered = if had_previous {
                    let active_generation = self.bump_server_generation(&name);
                    let wrapper = self
                        .resolved_entries
                        .get(&name)
                        .map(|entry| entry.wrapper.clone())
                        .unwrap_or_default();
                    build_discovered(
                        &name,
                        &client,
                        self.raw_discovered.get(&name).expect("raw just inserted"),
                        &wrapper,
                        active_generation,
                    )
                } else {
                    discovered
                };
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
                let surface_changed = self
                    .raw_discovered
                    .get(&name)
                    .is_none_or(|prev| prev.tools != raw.tools || prev.resources != raw.resources);
                let active_generation = if surface_changed {
                    self.bump_server_generation(&name)
                } else {
                    self.ensure_server_generation(&name)
                };
                let wrapper = self
                    .resolved_entries
                    .get(&name)
                    .map(|entry| entry.wrapper.clone())
                    .unwrap_or_default();
                let discovered =
                    build_discovered(&name, &client, &raw, &wrapper, active_generation);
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
    pub(in crate::mcp) fn set_server_contents(
        &mut self,
        name: &str,
        discovered: super::super::connect::DiscoveredServer,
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
    pub(in crate::mcp) fn reload_diff(&mut self) -> Result<Vec<String>, LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Err(config_error(
                "MCP settings are injected; config files cannot be reloaded",
            ));
        }
        let base_settings = self.config.load()?;
        self.base_settings = base_settings;
        let effective =
            merge_base_and_extension_servers(&self.base_settings, &self.extension_servers);
        Ok(self.replace_settings(effective))
    }

    /// Validate whether updating `project_trusted` on file-backed MCP configs
    /// loads cleanly without mutating live connections. Returns `Ok(true)` when
    /// a trust change would reload settings, or `Ok(false)` when injected or
    /// already matching.
    pub fn validate_project_trusted(&self, project_trusted: bool) -> Result<bool, LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Ok(false);
        }
        if self.config.project_trusted() == project_trusted {
            return Ok(false);
        }
        let next_config = self.config.with_project_trusted(project_trusted);
        let _ = next_config.load()?;
        Ok(true)
    }

    /// Update `project_trusted` on file-backed MCP configs and diff-reload
    /// base settings atomically (validation runs before mutating live state).
    pub fn set_project_trusted(&mut self, project_trusted: bool) -> Result<bool, LoomError> {
        if !matches!(self.config, McpConfig::Paths { .. }) {
            return Ok(false);
        }
        if self.config.project_trusted() == project_trusted {
            return Ok(false);
        }
        let next_config = self.config.with_project_trusted(project_trusted);
        let base_settings = next_config.load()?;
        self.config = next_config;
        self.base_settings = base_settings;
        let effective =
            merge_base_and_extension_servers(&self.base_settings, &self.extension_servers);
        self.replace_settings(effective);
        Ok(true)
    }
}
