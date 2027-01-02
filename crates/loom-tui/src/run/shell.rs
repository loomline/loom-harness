//! Shell state: connections, tabs, event routing, and background detach
//! watchers for sessions that are still busy when their tab closes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use loom_app_client::{
    AppClient, ClientError, ClientEvent, ExtensionUiCloseParams, ExtensionUiShowParams,
    ExtensionUiUpdateParams, SessionEvent, SessionEventParams, SessionUnsubscribeResult,
    error_codes,
};

use crate::app::{AppState, Effect, OpenedSession, TabBarState, TabSummary};
use crate::mouse::MouseSettings;
use crate::notify::NotificationSettings;

use super::pending_open::{PendingOpenBuffers, PendingOpenNotification};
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
    pub errored: bool,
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
    pub cancel_pending: bool,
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

const MAX_WATCHER_TRANSIENT_RETRIES: u32 = 3;
const WATCHER_TRANSIENT_RETRY_TICKS: u32 = 5;

/// Background unsubscribe watcher for a session whose tab has closed.
struct DetachWatcher {
    in_flight: bool,
    retry_due: bool,
    idle_seen: bool,
    transient_failures: u32,
    retry_after_ticks: u32,
    cancel_pending: bool,
}

/// Multi-tab shell state owned by the async runner.
pub(crate) struct Shell {
    pub connections: Vec<ConnectionRuntime>,
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_tab_id: u64,
    detach_watchers: BTreeMap<(String, String), DetachWatcher>,
    pending_open_buffers: PendingOpenBuffers,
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
            pending_open_buffers: PendingOpenBuffers::default(),
        };
        shell.sync_active_flags();
        shell
    }

    pub(crate) fn register_pending_open(&mut self, connection_id: &str, session_id: &str) {
        self.pending_open_buffers
            .register(connection_id, session_id);
    }

    pub(crate) fn take_pending_open(
        &mut self,
        connection_id: &str,
        session_id: &str,
    ) -> Vec<PendingOpenNotification> {
        self.pending_open_buffers.take(connection_id, session_id)
    }

    pub(crate) fn release_pending_open(&mut self, connection_id: &str, session_id: &str) {
        self.pending_open_buffers.release(connection_id, session_id);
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

    /// Live client for `session/cancel` and `session/unsubscribe`.
    ///
    /// Unlike [`Self::connection_effect_error`], this stays available while
    /// sibling tabs on the same connection are still resubscribing because
    /// the connection already holds a fresh live client.
    pub(crate) fn unsubscribe_client(&self, connection_id: &str) -> Option<AppClient> {
        self.connection(connection_id)
            .filter(|connection| connection.connected)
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
                transient_failures: 0,
                retry_after_ticks: 0,
                cancel_pending: false,
            },
        );
    }

    fn install_transient_watcher(
        &mut self,
        connection_id: String,
        session_id: String,
        cancel_pending: bool,
    ) {
        if !self.connection_connected(&connection_id) {
            return;
        }
        self.detach_watchers.insert(
            (connection_id, session_id),
            DetachWatcher {
                in_flight: false,
                retry_due: false,
                idle_seen: false,
                transient_failures: 1,
                retry_after_ticks: WATCHER_TRANSIENT_RETRY_TICKS,
                cancel_pending,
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
            if watcher.in_flight {
                continue;
            }
            if !connected.get(connection_id).copied().unwrap_or(false) {
                continue;
            }
            if watcher.retry_after_ticks > 0 {
                watcher.retry_after_ticks -= 1;
                if watcher.retry_after_ticks > 0 {
                    continue;
                }
                watcher.retry_due = true;
            }
            if !watcher.retry_due {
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
                cancel: watcher.cancel_pending,
            });
        }
        tasks
    }

    /// Apply the result of an unsubscribe task.
    ///
    /// A watcher stays installed while its connection is live and either the
    /// session is still busy or a transient error remains within the retry
    /// budget. Terminal outcomes (success, disconnect, session-not-found, and
    /// other non-transient RPC errors) remove the watcher immediately.
    pub(crate) fn apply_unsubscribe_outcome(
        &mut self,
        outcome: UnsubscribeOutcome,
        keep_watching_if_busy: bool,
    ) {
        let key = (outcome.connection_id.clone(), outcome.session_id.clone());
        let connected = self.connection_connected(&outcome.connection_id);
        let disposition = classify_unsubscribe_result(&outcome.result);
        // A busy unsubscribe whose cancel failed transiently must retry on
        // backoff instead of waiting forever for an idle event that may never
        // arrive on an uncancelled turn.
        let needs_transient_retry = matches!(disposition, UnsubscribeDisposition::Transient)
            || (matches!(disposition, UnsubscribeDisposition::Busy) && outcome.cancel_pending);
        if outcome.is_watcher {
            if !connected {
                self.detach_watchers.remove(&key);
                return;
            }
            if needs_transient_retry {
                let remove = match self.detach_watchers.get_mut(&key) {
                    Some(watcher) => {
                        watcher.transient_failures = watcher.transient_failures.saturating_add(1);
                        if watcher.transient_failures > MAX_WATCHER_TRANSIENT_RETRIES {
                            true
                        } else {
                            watcher.in_flight = false;
                            watcher.retry_due = false;
                            watcher.idle_seen = false;
                            watcher.cancel_pending &= outcome.cancel_pending;
                            let shift = (watcher.transient_failures - 1).min(4);
                            watcher.retry_after_ticks = WATCHER_TRANSIENT_RETRY_TICKS << shift;
                            false
                        }
                    }
                    None => false,
                };
                if remove {
                    self.detach_watchers.remove(&key);
                }
            } else if matches!(disposition, UnsubscribeDisposition::Busy)
                && let Some(watcher) = self.detach_watchers.get_mut(&key)
            {
                watcher.in_flight = false;
                watcher.transient_failures = 0;
                watcher.retry_after_ticks = 0;
                watcher.cancel_pending = false;
                // Retry only when an idle event was missed while the attempt
                // was in flight; otherwise wait for the next one.
                watcher.retry_due = watcher.idle_seen;
                watcher.idle_seen = false;
            } else {
                self.detach_watchers.remove(&key);
            }
        } else if keep_watching_if_busy && connected {
            if self
                .tab_for_session(&outcome.connection_id, &outcome.session_id)
                .is_some()
            {
                return;
            }
            if needs_transient_retry {
                self.install_transient_watcher(
                    outcome.connection_id,
                    outcome.session_id,
                    outcome.cancel_pending,
                );
            } else if matches!(disposition, UnsubscribeDisposition::Busy) {
                self.install_watcher(outcome.connection_id, outcome.session_id);
            }
        }
    }

    fn sync_active_flags(&mut self) {
        let active = self.active;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let is_active = index == active;
            tab.state.set_background(!is_active);
            if is_active {
                tab.unread = false;
                tab.errored = false;
            }
        }
        self.refresh_tab_bar();
    }

    /// Rebuild the tab bar snapshot on every tab and attach it when at least
    /// two tabs exist, or when a single tab uses a reconnectable remote
    /// connection so its host label stays visible.
    pub(crate) fn refresh_tab_bar(&mut self) {
        let single_remote = self.tabs.len() == 1
            && self
                .connection(&self.tabs[0].connection_id)
                .is_some_and(|c| c.reconnect.is_some() && !c.label.trim().is_empty());
        if self.tabs.len() <= 1 && !single_remote {
            for tab in &mut self.tabs {
                if tab.state.tab_bar().is_some() {
                    tab.state.set_tab_bar(None);
                }
            }
            return;
        }
        let active = self.active;
        let summaries: Vec<TabSummary> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let conn = self.connection(&tab.connection_id);
                let connection_label = conn
                    .map(|connection| connection.label.clone())
                    .unwrap_or_else(|| tab.connection_id.clone());
                let reconnecting = conn.is_some_and(|connection| connection.reconnecting);
                let approval_needed = !tab.state.pending.is_empty()
                    || tab.state.child_pending_approval_count() > 0
                    || !tab.state.pending_extension_ui.is_empty();
                TabSummary {
                    id: format!("tab-{}", tab.id),
                    label: tab.state.tab_label(),
                    connection_label,
                    active: index == active,
                    unread: tab.unread,
                    disconnected: tab.disconnected,
                    running: tab.state.session_busy(),
                    approval_needed,
                    errored: tab.errored,
                    reconnecting,
                }
            })
            .collect();
        let bar = TabBarState::with_single_visible(summaries, single_remote);
        for tab in &mut self.tabs {
            if tab.state.tab_bar() != Some(&bar) {
                tab.state.set_tab_bar(Some(bar.clone()));
            }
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
            ClientEvent::ExtensionUiUpdate(params) => {
                self.route_extension_ui_update(connection_id, params, &mut result);
            }
            ClientEvent::ExtensionUiClose(params) => {
                self.route_extension_ui_close(connection_id, params, &mut result);
            }
            ClientEvent::ExtensionUiResourceMessage(_)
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
        let direct_tab = self.tab_for_session(connection_id, &params.session_id);
        if let Some(index) = direct_tab {
            let tab = &mut self.tabs[index];
            if tab.buffers_events() {
                tab.buffered_events.push_session(params.clone());
            } else {
                let is_errored = matches!(
                    &params.event,
                    SessionEvent::Error { .. }
                        | SessionEvent::AgentEnd {
                            reason: loom_app_client::AgentEndReason::Error,
                            ..
                        }
                );
                let is_unread = is_errored
                    || matches!(
                        &params.event,
                        SessionEvent::InteractionPending { .. } | SessionEvent::AgentEnd { .. }
                    )
                    || matches!(
                        &params.event,
                        SessionEvent::MessageEnd { message, .. }
                            if message.role == loom_app_client::Role::Assistant
                    );
                if matches!(params.event, SessionEvent::AgentStart) {
                    tab.errored = false;
                }
                let effects = tab.state.handle_session_event(&params);
                if index != self.active {
                    if is_unread {
                        tab.unread = true;
                    }
                    if is_errored {
                        tab.errored = true;
                    }
                }
                self.detach_watchers
                    .remove(&(connection_id.to_string(), params.session_id.clone()));
                push_tab_effects(result, tab.id, effects);
                result.changed = true;
            }
        }

        // Bubbled child approvals (and direct child-envelope subsession updates)
        // carry the child's session id, epoch, and seq. Route them to owning
        // parent tabs through `handle_child_session_event` so parent cursors
        // stay untouched — including when the child tab itself is also open.
        if matches!(
            params.event,
            SessionEvent::InteractionPending { .. }
                | SessionEvent::InteractionResolved { .. }
                | SessionEvent::SubsessionUpdated { .. }
        ) {
            let active = self.active;
            let is_pending = matches!(params.event, SessionEvent::InteractionPending { .. });
            for (index, tab) in self.tabs.iter_mut().enumerate() {
                if tab.connection_id != connection_id || tab.state.session_id == params.session_id {
                    continue;
                }
                if tab.buffers_events() {
                    tab.buffered_events.push_child_session(params.clone());
                } else if tab.state.handle_child_session_event(&params) {
                    if index != active && is_pending {
                        tab.unread = true;
                    }
                    result.changed = true;
                }
            }
        }

        if direct_tab.is_some() {
            return;
        }

        // Child session events are not addressed to a shell tab. Deliver them
        // to every matching read-only side panel on the same connection without
        // marking parent tabs unread, then continue so pending switches and
        // pending-open buffers also receive live events.
        for tab in &mut self.tabs {
            if tab.connection_id == connection_id
                && tab.state.side_panel_accepts(&params)
                && tab.state.handle_side_panel_event(&params)
            {
                result.changed = true;
            }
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
                // Only AgentEnd guarantees the entire run stopped; intermediate
                // TurnEnd/CompactionEnd events must not drop a pending cancel.
                if matches!(params.event, SessionEvent::AgentEnd { .. }) {
                    watcher.cancel_pending = false;
                }
                if watcher.in_flight {
                    watcher.idle_seen = true;
                } else if watcher.retry_after_ticks == 0 {
                    watcher.in_flight = true;
                    watcher.retry_due = false;
                    watcher.idle_seen = false;
                    result.unsubscribe_tasks.push(UnsubscribeTask {
                        connection_id: connection_id.to_string(),
                        session_id: params.session_id.clone(),
                        is_watcher: true,
                        wait_on_busy: true,
                        cancel: watcher.cancel_pending,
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
        let _ = self
            .pending_open_buffers
            .buffer_session(connection_id, &params);
    }

    fn route_extension_ui_show(
        &mut self,
        connection_id: &str,
        params: ExtensionUiShowParams,
        result: &mut ShellEventResult,
    ) {
        let Some(index) = self.tab_for_session(connection_id, &params.session_id) else {
            self.pending_open_buffers
                .buffer_extension_ui_show(connection_id, &params);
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
        if tab.buffers_events() {
            tab.buffered_events.push_extension_ui_show(params);
            return;
        }
        let effects = tab
            .state
            .handle_client_event(ClientEvent::ExtensionUiShow(params));
        if index != self.active {
            tab.unread = true;
        }
        push_tab_effects(result, tab.id, effects);
        result.changed = true;
    }

    fn route_extension_ui_update(
        &mut self,
        connection_id: &str,
        params: ExtensionUiUpdateParams,
        result: &mut ShellEventResult,
    ) {
        self.pending_open_buffers
            .buffer_extension_ui_update(connection_id, &params);
        let active = self.active;
        let indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.connection_id == connection_id)
            .map(|(index, _)| index)
            .collect();
        for index in indices {
            let tab = &mut self.tabs[index];
            if tab.buffers_events() {
                tab.buffered_events.push_extension_ui_update(params.clone());
                continue;
            }
            let effects = tab
                .state
                .handle_client_event(ClientEvent::ExtensionUiUpdate(params.clone()));
            let _ = active;
            push_tab_effects(result, tab.id, effects);
            result.changed = true;
        }
    }

    fn route_extension_ui_close(
        &mut self,
        connection_id: &str,
        params: ExtensionUiCloseParams,
        result: &mut ShellEventResult,
    ) {
        self.pending_open_buffers
            .buffer_extension_ui_close(connection_id, &params);
        let active = self.active;
        let indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.connection_id == connection_id)
            .map(|(index, _)| index)
            .collect();
        for index in indices {
            let tab = &mut self.tabs[index];
            if tab.buffers_events() {
                tab.buffered_events.push_extension_ui_close(params.clone());
                continue;
            }
            let effects = tab
                .state
                .handle_client_event(ClientEvent::ExtensionUiClose(params.clone()));
            let _ = active;
            push_tab_effects(result, tab.id, effects);
            result.changed = true;
        }
    }

    /// Build an unsubscribe task when an `OpenSession` finishes for a tab that
    /// was already closed, unless it was a cold read-only open or another open
    /// tab on the same connection already shows the opened session.
    pub(crate) fn orphan_open_unsubscribe(
        &self,
        connection_id: &str,
        session_id: &str,
        read_only_open: bool,
    ) -> Option<UnsubscribeTask> {
        if read_only_open
            || connection_id.is_empty()
            || self.tab_for_session(connection_id, session_id).is_some()
        {
            return None;
        }
        Some(UnsubscribeTask {
            connection_id: connection_id.to_string(),
            session_id: session_id.to_string(),
            is_watcher: false,
            wait_on_busy: true,
            cancel: false,
        })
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
                tab.errored = true;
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
    let (result, cancel_pending) = match client {
        Some(client) => {
            let cancel_failed = if cancel {
                match client.session_cancel(&session_id).await {
                    Ok(_) => false,
                    Err(error) => is_transient_unsubscribe_error(&error),
                }
            } else {
                false
            };
            let result = client.session_unsubscribe(&session_id).await;
            (result, cancel_failed)
        }
        None => (
            Err(ClientError::Protocol(format!(
                "connection unavailable: {connection_id}"
            ))),
            cancel,
        ),
    };
    UnsubscribeOutcome {
        connection_id,
        session_id,
        is_watcher,
        wait_on_busy,
        cancel_pending,
        result,
    }
}

fn push_tab_effects(result: &mut ShellEventResult, tab_id: u64, effects: Vec<Effect>) {
    if !effects.is_empty() {
        result.effects.push(TabEffects { tab_id, effects });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnsubscribeDisposition {
    Done,
    Busy,
    Transient,
}

fn is_transient_unsubscribe_error(error: &ClientError) -> bool {
    match error {
        ClientError::Transport(_) => true,
        ClientError::Protocol(_) | ClientError::Disconnected => false,
        ClientError::Rpc(rpc) => matches!(
            rpc.code,
            error_codes::TIMED_OUT
                | error_codes::INTERNAL_ERROR
                | error_codes::CANCELLED
                | error_codes::CONFLICT
                | error_codes::STORAGE_ERROR
        ),
    }
}

fn classify_unsubscribe_result(
    result: &Result<SessionUnsubscribeResult, ClientError>,
) -> UnsubscribeDisposition {
    match result {
        Ok(_) => UnsubscribeDisposition::Done,
        Err(_) if is_invalid_state(result) => UnsubscribeDisposition::Busy,
        Err(error) if is_transient_unsubscribe_error(error) => UnsubscribeDisposition::Transient,
        Err(_) => UnsubscribeDisposition::Done,
    }
}

pub(crate) fn is_invalid_state(result: &Result<SessionUnsubscribeResult, ClientError>) -> bool {
    matches!(
        result,
        Err(ClientError::Rpc(error))
            if error.code == error_codes::INVALID_STATE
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
        command_diagnostics,
        models,
        capabilities,
        read_only,
    } = opened;
    let mut state = AppState::from_snapshot_with_renderers(
        &snapshot,
        options.tool_renderers.clone(),
        options.item_renderers.clone(),
    );
    state.set_opened_read_only(read_only);
    state.set_capabilities(capabilities);
    if let Some(workspace) = workspace {
        state.set_workspace(workspace);
    }
    state.set_commands(commands);
    state.surface_resource_diagnostics(&command_diagnostics, false);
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
