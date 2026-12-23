//! Non-blocking `LazyGroupLoader` bridge for on-demand MCP server connections.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError, ToolOrigin, Toolkit};
use loom_mcp::OAuthTokenStore;

use super::connect::{ServerSetup, guarded_connect};
use super::diff::{ResolvedServerEntry, WrapperConfig};
use super::manager::close_clients_detached;
use crate::tools::{LazyGroupLoadOutcome, LazyGroupLoader, ToolOverlayPolicy};

#[derive(Clone)]
pub(crate) struct LazyServerSpec {
    pub(crate) name: String,
    pub(crate) group_name: String,
    pub(crate) description: String,
    pub(crate) entry: ResolvedServerEntry,
    pub(crate) oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    pub(crate) active_generation: Arc<AtomicU64>,
}

pub(super) struct LazyConnectResult {
    pub(super) generation: u64,
    pub(super) name: String,
    pub(super) result: Result<ServerSetup, LoomError>,
}

/// Shared lock-free-friendly mirror between [`super::McpManager`] and
/// [`McpLazyLoader`].
///
/// Reading pending groups never blocks on an async lock, and connecting inside
/// `ToolSearchTool::execute` never holds a lock on `McpManager`.
pub(crate) struct McpLazyState {
    generation: AtomicU64,
    inner: StdMutex<LazyStateInner>,
}

#[derive(Default)]
struct LazyStateInner {
    groups_mirror: Vec<(String, String)>,
    idle_specs: BTreeMap<String, LazyServerSpec>,
    in_flight: HashSet<String>,
    completed: Vec<LazyConnectResult>,
}

impl McpLazyState {
    pub(crate) fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            inner: StdMutex::new(LazyStateInner::default()),
        }
    }

    pub(crate) fn bump_generation(&self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let stale_clients = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.groups_mirror.clear();
            inner.idle_specs.clear();
            inner.in_flight.clear();
            std::mem::take(&mut inner.completed)
        };
        close_clients_detached(
            stale_clients
                .into_iter()
                .filter_map(|item| item.result.ok().map(|setup| setup.client)),
        );
        next
    }

    pub(crate) fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(crate) fn sync_idle(&self, specs: BTreeMap<String, LazyServerSpec>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.in_flight.retain(|name| specs.contains_key(name));
        let mut mirror: Vec<(String, String)> = specs
            .values()
            .filter(|spec| !inner.in_flight.contains(&spec.name))
            .map(|spec| (spec.group_name.clone(), spec.description.clone()))
            .collect();
        mirror.sort_by(|a, b| a.0.cmp(&b.0));
        inner.idle_specs = specs;
        inner.groups_mirror = mirror;
    }

    pub(crate) fn pending_groups(&self) -> Vec<(String, String)> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .groups_mirror
            .clone()
    }

    fn take_requested(&self, group_names: &[String]) -> (u64, Vec<LazyServerSpec>) {
        let requested: HashSet<&str> = group_names.iter().map(String::as_str).collect();
        let generation = self.current_generation();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut picked = Vec::new();
        let keys: Vec<String> = inner
            .idle_specs
            .iter()
            .filter(|(name, spec)| {
                !inner.in_flight.contains(*name) && requested.contains(spec.group_name.as_str())
            })
            .map(|(name, _)| name.clone())
            .collect();
        for key in keys {
            if let Some(spec) = inner.idle_specs.get(&key).cloned() {
                inner.in_flight.insert(key);
                picked.push(spec);
            }
        }
        rebuild_mirror(&mut inner);
        (generation, picked)
    }

    fn restore_cancelled(&self, generation: u64, specs: Vec<LazyServerSpec>) {
        if self.current_generation() != generation {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for spec in specs {
            inner.in_flight.remove(&spec.name);
        }
        rebuild_mirror(&mut inner);
    }

    fn record_completed(
        &self,
        generation: u64,
        name: String,
        result: Result<ServerSetup, LoomError>,
    ) {
        if self.current_generation() != generation {
            if let Ok(setup) = result {
                close_clients_detached(std::iter::once(setup.client));
            }
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.in_flight.remove(&name);
        inner.idle_specs.remove(&name);
        inner.completed.push(LazyConnectResult {
            generation,
            name,
            result,
        });
        rebuild_mirror(&mut inner);
    }

    pub(super) fn drain_completed(&self) -> Vec<LazyConnectResult> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut inner.completed)
    }
}

fn rebuild_mirror(inner: &mut LazyStateInner) {
    let mut mirror: Vec<(String, String)> = inner
        .idle_specs
        .values()
        .filter(|spec| !inner.in_flight.contains(&spec.name))
        .map(|spec| (spec.group_name.clone(), spec.description.clone()))
        .collect();
    mirror.sort_by(|a, b| a.0.cmp(&b.0));
    inner.groups_mirror = mirror;
}

/// [`LazyGroupLoader`] backed by [`McpLazyState`].
pub struct McpLazyLoader {
    state: Arc<McpLazyState>,
    disabled_tools: HashSet<String>,
    tool_policy: Option<Arc<dyn ToolOverlayPolicy>>,
}

impl McpLazyLoader {
    pub(crate) fn new(state: Arc<McpLazyState>) -> Self {
        Self {
            state,
            disabled_tools: HashSet::new(),
            tool_policy: None,
        }
    }

    pub fn with_tool_policy(
        mut self,
        disabled_tools: HashSet<String>,
        tool_policy: Arc<dyn ToolOverlayPolicy>,
    ) -> Self {
        self.disabled_tools = disabled_tools;
        self.tool_policy = Some(tool_policy);
        self
    }

    fn allows_tool(&self, name: &str, origin: &ToolOrigin) -> bool {
        if self.disabled_tools.contains(name) {
            return false;
        }
        match &self.tool_policy {
            Some(policy) => !policy.is_disabled(name) && policy.allow_external(name, origin),
            None => true,
        }
    }
}

#[async_trait]
impl LazyGroupLoader for McpLazyLoader {
    fn pending_groups(&self) -> Vec<(String, String)> {
        self.state.pending_groups()
    }

    async fn load_groups(
        &self,
        group_names: &[String],
        toolkit: &Toolkit,
        cancel: CancellationToken,
    ) -> LazyGroupLoadOutcome {
        let mut outcome = LazyGroupLoadOutcome::default();
        if cancel.is_cancelled() || group_names.is_empty() {
            return outcome;
        }
        let (generation, specs) = self.state.take_requested(group_names);
        if specs.is_empty() {
            return outcome;
        }
        let restore_specs = specs.clone();
        let futures = specs.into_iter().map(|spec| {
            let name = spec.name.clone();
            let group_name = spec.group_name.clone();
            let config = spec.entry.effective_config;
            let timeout: Duration = spec.entry.connect_timeout;
            let oauth = spec.oauth_store;
            let wrapper: WrapperConfig = spec.entry.wrapper;
            let active_generation = spec.active_generation;
            async move {
                let result = guarded_connect(
                    name.clone(),
                    config,
                    timeout,
                    oauth,
                    wrapper,
                    active_generation,
                )
                .await;
                (name, group_name, result)
            }
        });
        let results = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.state.restore_cancelled(generation, restore_specs);
                return outcome;
            }
            results = futures::future::join_all(futures) => results,
        };
        for (name, group_name, result) in results {
            match result {
                Ok(setup) => {
                    if self.state.current_generation() != generation {
                        close_clients_detached(std::iter::once(setup.client));
                        continue;
                    }
                    let origin = ToolOrigin::mcp(name.clone());
                    let allowed_tools: Vec<_> = setup
                        .discovered
                        .tools
                        .iter()
                        .filter(|tool| self.allows_tool(tool.name(), &origin))
                        .map(|tool| (Arc::clone(tool), origin.clone()))
                        .collect();
                    let member_names: Vec<String> = allowed_tools
                        .iter()
                        .map(|(tool, _)| tool.name().to_string())
                        .collect();
                    let group = loom_core::ToolGroup::new(
                        setup.discovered.group.name.clone(),
                        setup.discovered.group.description.clone(),
                        member_names,
                        setup.discovered.group.default_active,
                    );
                    toolkit.register_dynamic_group(group, allowed_tools);
                    self.state.record_completed(generation, name, Ok(setup));
                    outcome.loaded_groups.push(group_name);
                }
                Err(error) => {
                    let message = error.message.clone();
                    self.state.record_completed(generation, name, Err(error));
                    outcome.errors.push((group_name, message));
                }
            }
        }
        outcome
    }
}
