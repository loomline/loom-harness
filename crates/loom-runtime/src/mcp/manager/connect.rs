use std::collections::HashSet;
use std::time::Instant;

use loom_core::error::ErrorKind;
use loom_core::{CancellationToken, LoomError};

use super::super::McpServerState;
use super::super::connect::guarded_connect;
use super::super::diff::ResolvedServerEntry;
use super::{McpManager, close_clients_detached};

impl McpManager {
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
            let active_generation = self.ensure_server_generation(&name);
            let join = handle.spawn(async move {
                guarded_connect(
                    task_name,
                    entry.effective_config,
                    entry.connect_timeout,
                    oauth_store,
                    entry.wrapper,
                    active_generation,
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
                let active_generation = self.ensure_server_generation(&name);
                async move {
                    let result = guarded_connect(
                        task_name,
                        entry.effective_config,
                        entry.connect_timeout,
                        oauth_store,
                        entry.wrapper,
                        active_generation,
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
                    let active_generation = self.ensure_server_generation(&name);
                    async move {
                        let result = guarded_connect(
                            task_name,
                            entry.effective_config,
                            entry.connect_timeout,
                            oauth_store,
                            entry.wrapper,
                            active_generation,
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
}
