//! Shell state: connections, tabs, event routing, and background detach
//! watchers for sessions that are still busy when their tab closes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use loom_app_client::{
    AppClient, ClientError, ClientEvent, ExtensionUiShowParams, SessionEvent, SessionEventParams,
    SessionUnsubscribeResult,
};

use crate::app::{AppState, Effect, OpenedSession, TabBarState, TabSummary};
use crate::mouse::MouseSettings;
use crate::notify::NotificationSettings;

use super::reconnect::{ReconnectBackoff, Reconnector};
use super::tab_sync::EventBuffer;
use super::{RunOptions, apply_run_options};

/// One live app-server connection owned by the shell.
pub(crate) struct ConnectionRuntime {
    pub id: String,
    pub label: String,
    pub workspace: Option<String>,
    pub client: AppClient,
    pub connected: bool,
    pub reconnect: Option<Arc<dyn Reconnector>>,
    pub reconnect_backoff: ReconnectBackoff,
    pub reconnecting: bool,
    pub resubscribing: bool,
    pub pending_resubscribes: usize,
    pub generation: u64,
}

/// One open tab with an independent application state.
pub(crate) struct Tab {
    pub id: u64,
    pub connection_id: String,
    pub state: AppState,
    pub unread: bool,
    pub disconnected: bool,
    pub resubscribing: bool,
    /// Switch effects (`OpenSession`, `ReloadTranscript`,
    /// `ResyncTranscript`) whose outcome is still outstanding; see
    /// `tab_sync`.
    pub pending_switches: usize,
    /// Events held back while a switch or resubscribe is in flight.
    pub buffered_events: EventBuffer,
    pub copy_requests: VecDeque<String>,
}

/// Work request for one async `session/unsubscribe` call.
pub(crate) struct UnsubscribeTask {
    pub connection_id: String,
    pub session_id: String,
    pub is_watcher: bool,
    pub wait_on_busy: bool,
    pub cancel: bool,
}

/// Result of an async `session/unsubscribe` call.
pub(crate) struct UnsubscribeOutcome {
    pub connection_id: String,
    pub session_id: String,
    pub is_watcher: bool,
    pub wait_on_busy: bool,
    pub result: Result<SessionUnsubscribeResult, ClientError>,
}

/// Effects produced for one tab.
pub(crate) struct TabEffects {
    pub tab_id: u64,
    pub effects: Vec<Effect>,
}

/// Routed output of one client event.
#[derive(Default)]
pub(crate) struct ShellEventResult {
    pub effects: Vec<TabEffects>,
    pub unsubscribe_tasks: Vec<UnsubscribeTask>,
    pub changed: bool,
}

/// Background unsubscribe watcher for a session whose tab has closed.
struct DetachWatcher {
    in_flight: bool,
    retry_due: bool,
    idle_seen: bool,
}

/// Multi-tab shell state owned by the async runner.
pub(crate) struct Shell {
    pub connections: Vec<ConnectionRuntime>,
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_tab_id: u64,
    detach_watchers: BTreeMap<(String, String), DetachWatcher>,
}

impl Shell {
    pub(crate) fn new(connections: Vec<ConnectionRuntime>, tabs: Vec<Tab>) -> Self {
        let next_tab_id = tabs.iter().map(|tab| tab.id).max().unwrap_or(0) + 1;
        let mut shell = Self {
            connections,
            tabs,
            active: 0,
            next_tab_id,
            detach_watchers: BTreeMap::new(),
        };
        shell.sync_active_flags();
        shell
    }

    pub(crate) fn next_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    pub(crate) fn connection(&self, id: &str) -> Option<&ConnectionRuntime> {
        self.connections
            .iter()
            .find(|connection| connection.id == id)
    }

    pub(crate) fn connection_connected(&self, id: &str) -> bool {
        self.connection(id)
            .is_some_and(|connection| connection.connected)
    }

    pub(crate) fn connection_client(&self, id: &str) -> Option<AppClient> {
        self.connection(id)
            .map(|connection| connection.client.clone())
    }

    #[cfg(test)]
    pub(crate) fn all_connections_disconnected(&self) -> bool {
        !self.connections.is_empty()
            && self
                .connections
                .iter()
                .all(|connection| !connection.connected)
    }

    pub(crate) fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub(crate) fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    pub(crate) fn tab_index_by_id(&self, tab_id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == tab_id)
    }

    pub(crate) fn tab_for_session(&self, connection_id: &str, session_id: &str) -> Option<usize> {
        self.tabs.iter().position(|tab| {
            tab.connection_id == connection_id && tab.state.session_id == session_id
        })
    }

    /// Focus the tab at `index`, clearing its unread marker and updating
    /// background flags and the tab bar snapshot on every tab.
    pub(crate) fn set_active(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.active = index;
        self.sync_active_flags();
        true
    }

    pub(crate) fn focus_session(&mut self, connection_id: &str, session_id: &str) -> bool {
        match self.tab_for_session(connection_id, session_id) {
            Some(index) => self.set_active(index),
            None => false,
        }
    }

    pub(crate) fn next_tab(&mut self) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let index = (self.active + 1) % self.tabs.len();
        self.set_active(index)
    }

    pub(crate) fn previous_tab(&mut self) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let index = (self.active + self.tabs.len() - 1) % self.tabs.len();
        self.set_active(index)
    }

    /// Remove a tab by id and keep the active index and flags consistent.
    pub(crate) fn remove_tab(&mut self, tab_id: u64) -> Option<Tab> {
        let index = self.tab_index_by_id(tab_id)?;
        let was_active = index == self.active;
        let tab = self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if index < self.active {
            self.active -= 1;
        } else if was_active {
            self.active = index.min(self.tabs.len() - 1);
        }
        self.sync_active_flags();
        Some(tab)
    }

    pub(crate) fn drop_watcher(&mut self, connection_id: &str, session_id: &str) -> bool {
        self.detach_watchers
            .remove(&(connection_id.to_string(), session_id.to_string()))
            .is_some()
    }

    pub(crate) fn install_watcher(&mut self, connection_id: String, session_id: String) {
        if !self.connection_connected(&connection_id) {
            return;
        }
        self.detach_watchers.insert(
            (connection_id, session_id),
            DetachWatcher {
                in_flight: false,
                retry_due: true,
                idle_seen: false,
            },
        );
    }

    pub(crate) fn has_watchers(&self) -> bool {
        !self.detach_watchers.is_empty()
    }

    /// Session ids that should receive `session/unsubscribe` on shutdown:
    /// every open tab plus still-busy detached watchers, deduplicated.
    pub(crate) fn session_cleanup_targets(&self) -> Vec<(String, String)> {
        let mut targets = Vec::new();
        for tab in &self.tabs {
            let key = (tab.connection_id.clone(), tab.state.session_id.clone());
            if !targets.contains(&key) {
                targets.push(key);
            }
        }
        for (connection_id, session_id) in self.detach_watchers.keys() {
            let key = (connection_id.clone(), session_id.clone());
            if !targets.contains(&key) {
                targets.push(key);
            }
        }
        targets
    }

    /// Return unsubscribe tasks for watchers whose retry is due.
    pub(crate) fn due_watcher_tasks(&mut self) -> Vec<UnsubscribeTask> {
        let connected: BTreeMap<String, bool> = self
            .connections
            .iter()
            .map(|connection| (connection.id.clone(), connection.connected))
            .collect();
        let mut tasks = Vec::new();
        for ((connection_id, session_id), watcher) in self.detach_watchers.iter_mut() {
            if watcher.in_flight || !watcher.retry_due {
                continue;
            }
            if !connected.get(connection_id).copied().unwrap_or(false) {
                continue;
            }
            watcher.in_flight = true;
            watcher.retry_due = false;
            watcher.idle_seen = false;
            tasks.push(UnsubscribeTask {
                connection_id: connection_id.clone(),
                session_id: session_id.clone(),
                is_watcher: true,
                wait_on_busy: true,
                cancel: false,
            });
        }
        tasks
    }

    /// Apply the result of an unsubscribe task.
    ///
    /// A watcher stays installed only while its connection is live and the
    /// session is still busy. An initial close attempt installs a watcher on a
    /// busy error when `keep_watching_if_busy` is set.
    pub(crate) fn apply_unsubscribe_outcome(
        &mut self,
        outcome: UnsubscribeOutcome,
        keep_watching_if_busy: bool,
    ) {
        let busy = is_invalid_state(&outcome.result);
        let key = (outcome.connection_id.clone(), outcome.session_id.clone());
        if outcome.is_watcher {
            if busy
                && self.connection_connected(&outcome.connection_id)
                && let Some(watcher) = self.detach_watchers.get_mut(&key)
            {
                watcher.in_flight = false;
                // Retry only when an idle event was missed while the attempt
                // was in flight; otherwise wait for the next one.
                watcher.retry_due = watcher.idle_seen;
                watcher.idle_seen = false;
            } else {
                self.detach_watchers.remove(&key);
            }
        } else if busy && keep_watching_if_busy {
            self.install_watcher(outcome.connection_id, outcome.session_id);
        }
    }

    fn sync_active_flags(&mut self) {
        let active = self.active;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let is_active = index == active;
            tab.state.set_background(!is_active);
            if is_active {
                tab.unread = false;
            }
        }
        self.refresh_tab_bar();
    }

    /// Rebuild the tab bar snapshot on every tab and attach it when at least
    /// two tabs exist; a single tab clears it so its layout stays unchanged.
    pub(crate) fn refresh_tab_bar(&mut self) {
        if self.tabs.len() <= 1 {
            for tab in &mut self.tabs {
                tab.state.set_tab_bar(None);
            }
            return;
        }
        let active = self.active;
        let summaries: Vec<TabSummary> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let connection_label = self
                    .connection(&tab.connection_id)
                    .map(|connection| connection.label.clone())
                    .unwrap_or_else(|| tab.connection_id.clone());
                TabSummary {
                    id: format!("tab-{}", tab.id),
                    label: tab.state.tab_label(),
                    connection_label,
                    active: index == active,
                    unread: tab.unread,
                    disconnected: tab.disconnected,
                }
            })
            .collect();
        let bar = TabBarState::new(summaries);
        for tab in &mut self.tabs {
            tab.state.set_tab_bar(Some(bar.clone()));
        }
    }

    /// Route one client event from `connection_id` to the tabs it belongs to.
    pub(crate) fn handle_connection_event(
        &mut self,
        connection_id: &str,
        event: ClientEvent,
    ) -> ShellEventResult {
        let mut result = ShellEventResult::default();
        if !self
            .connections
            .iter()
            .any(|connection| connection.id == connection_id)
        {
            return result;
        }
        match event {
            ClientEvent::Session(params) => {
                self.route_session_event(connection_id, params, &mut result);
            }
            ClientEvent::ExtensionUiShow(params) => {
                self.route_extension_ui_show(connection_id, params, &mut result);
            }
            ClientEvent::ExtensionUiUpdate(_)
            | ClientEvent::ExtensionUiClose(_)
            | ClientEvent::ProtocolError(_)
            | ClientEvent::Notification { .. } => {
                self.route_connection_wide(connection_id, event, &mut result);
            }
            ClientEvent::Disconnected(detail) => {
                self.route_disconnected(connection_id, detail, &mut result);
            }
        }
        if result.changed {
            self.refresh_tab_bar();
        }
        result
    }

    fn route_session_event(
        &mut self,
        connection_id: &str,
        params: SessionEventParams,
        result: &mut ShellEventResult,
    ) {
        if let Some(index) = self.tab_for_session(connection_id, &params.session_id) {
            let tab = &mut self.tabs[index];
            if tab.buffers_events() {
                tab.buffered_events.push_session(params);
                return;
            }
            let effects = tab.state.handle_session_event(&params);
            if index != self.active {
                tab.unread = true;
            }
            self.detach_watchers
                .remove(&(connection_id.to_string(), params.session_id.clone()));
            push_tab_effects(result, tab.id, effects);
            result.changed = true;
            return;
        }

        // Child session events are not addressed to a shell tab. Route them to
        // the matching read-only side panel on the same connection; never mark
        // the parent tab unread or touch its session state.
        if let Some(index) = self.tabs.iter().position(|tab| {
            tab.connection_id == connection_id && tab.state.side_panel_accepts(&params)
        }) {
            if self.tabs[index].state.handle_side_panel_event(&params) {
                result.changed = true;
            }
            return;
        }

        let key = (connection_id.to_string(), params.session_id.clone());
        let idle_signal = matches!(
            params.event,
            SessionEvent::AgentEnd { .. }
                | SessionEvent::TurnEnd { .. }
                | SessionEvent::CompactionEnd { .. }
        );
        if let Some(watcher) = self.detach_watchers.get_mut(&key) {
            if idle_signal {
                if watcher.in_flight {
                    watcher.idle_seen = true;
                } else {
                    watcher.in_flight = true;
                    watcher.retry_due = false;
                    watcher.idle_seen = false;
                    result.unsubscribe_tasks.push(UnsubscribeTask {
                        connection_id: connection_id.to_string(),
                        session_id: params.session_id.clone(),
                        is_watcher: true,
                        wait_on_busy: true,
                        cancel: false,
                    });
                }
            }
            return;
        }

        let pending: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.connection_id == connection_id && tab.pending_switches > 0)
            .map(|(index, _)| index)
            .collect();
        for index in pending {
            self.tabs[index]
                .buffered_events
                .push_session(params.clone());
        }
    }

    fn route_extension_ui_show(
        &mut self,
        connection_id: &str,
        params: ExtensionUiShowParams,
        result: &mut ShellEventResult,
    ) {
        let Some(index) = self.tab_for_session(connection_id, &params.session_id) else {
            // A request for a session no tab shows yet may target a tab that
            // is switching to it; hold it like the session's events so it is
            // shown once the switch lands instead of timing out unanswered.
            for tab in &mut self.tabs {
                if tab.connection_id == connection_id && tab.pending_switches > 0 {
                    tab.buffered_events.push_extension_ui_show(params.clone());
                }
            }
            return;
        };
        let tab = &mut self.tabs[index];
        let effects = tab
            .state
            .handle_client_event(ClientEvent::ExtensionUiShow(params));
        if index != self.active {
            tab.unread = true;
        }
        push_tab_effects(result, tab.id, effects);
        result.changed = true;
    }

    fn route_connection_wide(
        &mut self,
        connection_id: &str,
        event: ClientEvent,
        result: &mut ShellEventResult,
    ) {
        let is_notification = matches!(event, ClientEvent::Notification { .. });
        let indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.connection_id == connection_id)
            .map(|(index, _)| index)
            .collect();
        for index in indices {
            let tab = &mut self.tabs[index];
            let effects = tab.state.handle_client_event(event.clone());
            let had_effects = !effects.is_empty();
            if !is_notification {
                result.changed = true;
                if index != self.active {
                    tab.unread = true;
                }
            } else if had_effects {
                result.changed = true;
            }
            push_tab_effects(result, tab.id, effects);
        }
    }

    fn route_disconnected(
        &mut self,
        connection_id: &str,
        detail: Option<String>,
        result: &mut ShellEventResult,
    ) {
        let newly_disconnected = match self
            .connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
        {
            Some(connection) if connection.connected => {
                connection.connected = false;
                connection.reconnecting = false;
                connection.resubscribing = false;
                connection.pending_resubscribes = 0;
                connection.generation = connection.generation.wrapping_add(1);
                true
            }
            Some(_) => false,
            None => return,
        };
        if !newly_disconnected {
            return;
        }
        let reconnectable = self
            .connection(connection_id)
            .is_some_and(|connection| connection.reconnect.is_some());
        let watcher_keys: Vec<(String, String)> = self
            .detach_watchers
            .keys()
            .filter(|(key_connection, _)| key_connection == connection_id)
            .cloned()
            .collect();
        for key in watcher_keys {
            self.detach_watchers.remove(&key);
        }
        let indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.connection_id == connection_id)
            .map(|(index, _)| index)
            .collect();
        for index in indices {
            let tab = &mut self.tabs[index];
            tab.disconnected = true;
            tab.resubscribing = false;
            tab.buffered_events.clear();
            if index != self.active {
                tab.unread = true;
            }
            if reconnectable {
                tab.state.mark_connection_lost(detail.clone());
            } else {
                let effects = tab
                    .state
                    .handle_client_event(ClientEvent::Disconnected(detail.clone()));
                push_tab_effects(result, tab.id, effects);
            }
        }
        result.changed = true;
    }
}

/// Execute one unsubscribe task against its connection client.
///
/// `cancel` sends `session/cancel` first so a busy turn can finish before the
/// unsubscribe attempt. Missing clients (disconnected connections) return a
/// protocol error without touching the wire.
pub(crate) async fn execute_unsubscribe(
    client: Option<&AppClient>,
    task: UnsubscribeTask,
) -> UnsubscribeOutcome {
    let UnsubscribeTask {
        connection_id,
        session_id,
        is_watcher,
        wait_on_busy,
        cancel,
    } = task;
    let result = match client {
        Some(client) => {
            if cancel {
                let _ = client.session_cancel(&session_id).await;
            }
            client.session_unsubscribe(&session_id).await
        }
        None => Err(ClientError::Protocol(format!(
            "connection unavailable: {connection_id}"
        ))),
    };
    UnsubscribeOutcome {
        connection_id,
        session_id,
        is_watcher,
        wait_on_busy,
        result,
    }
}

fn push_tab_effects(result: &mut ShellEventResult, tab_id: u64, effects: Vec<Effect>) {
    if !effects.is_empty() {
        result.effects.push(TabEffects { tab_id, effects });
    }
}

pub(crate) fn is_invalid_state(result: &Result<SessionUnsubscribeResult, ClientError>) -> bool {
    matches!(
        result,
        Err(ClientError::Rpc(error))
            if error.code == loom_app_client::error_codes::INVALID_STATE
    )
}

/// Build a fresh tab state from an opened session using the shell options and
/// the shared terminal settings; optional `template` copies focus and view
/// geometry from an existing tab.
pub(crate) fn build_state_from_opened(
    opened: OpenedSession,
    workspace: Option<String>,
    options: &RunOptions,
    mouse_settings: MouseSettings,
    notification_settings: NotificationSettings,
    template: Option<&AppState>,
) -> AppState {
    let OpenedSession {
        session_id: _,
        snapshot,
        commands,
        models,
        capabilities,
    } = opened;
    let mut state = AppState::from_snapshot_with_renderers(
        &snapshot,
        options.tool_renderers.clone(),
        options.item_renderers.clone(),
    );
    state.set_capabilities(capabilities);
    if let Some(workspace) = workspace {
        state.set_workspace(workspace);
    }
    state.set_commands(commands);
    state.set_models(models);
    apply_run_options(&mut state, options);
    state.set_notification_settings(notification_settings);
    state.set_mouse_settings(mouse_settings);
    if let Some(template) = template {
        state.terminal_mode = template.terminal_mode;
        state.viewport_width = template.viewport_width;
        state.viewport_height = template.viewport_height;
        state.focus = template.focus;
    }
    state.notify_pending_interactions();
    state
}
