//! Reconnect and resubscribe support for reconnectable shell connections.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use loom_app_client::{
    AppClient, ClientError, EventStream as ClientEventStream, SessionCursor, error_codes,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::shell::{Shell, TabEffects};
pub(crate) use super::shell_loop::{ReconnectedOutcome, ResubscribeOutcome, ShellOutcome};

/// Boxed future returned by [`Reconnector::reconnect`].
pub type ReconnectFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(AppClient, ClientEventStream), String>> + Send + 'a>>;

/// Factory that opens a fresh client and event stream after a connection is
/// lost.
///
/// Reconnectable connections keep their open tabs while the runner retries
/// `reconnect` with backoff and resubscribes each tab after a new client is
/// available. Connections without a reconnector keep the fatal disconnect
/// behavior.
pub trait Reconnector: Send + Sync {
    /// Establish a fresh app client and matching event stream.
    fn reconnect(&self) -> ReconnectFuture<'_>;
}

/// Delay schedule between reconnect attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectBackoff {
    /// Delay before retrying after the first failed attempt.
    pub initial: Duration,
    /// Upper bound; the delay doubles after each failure until it reaches this
    /// value.
    pub max: Duration,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(500),
            max: Duration::from_secs(10),
        }
    }
}

/// Request to resubscribe one tab's current session on a fresh connection.
pub(crate) struct ResubscribeRequest {
    pub connection_id: String,
    pub tab_id: u64,
    pub session_id: String,
    pub cursor: Option<SessionCursor>,
    pub generation: u64,
}

/// Shell-side effects of applying one resubscribe outcome.
#[derive(Default)]
pub(crate) struct ResubscribeApplied {
    pub effects: Vec<TabEffects>,
    pub unsubscribe_tasks: Vec<super::shell::UnsubscribeTask>,
    pub changed: bool,
    pub restart_reconnect: bool,
}

async fn reconnect_once(
    reconnector: &dyn Reconnector,
) -> Result<(AppClient, ClientEventStream), String> {
    let (client, events) = reconnector.reconnect().await?;
    client
        .initialize()
        .await
        .map_err(|error| error.to_string())?;
    Ok((client, events))
}

fn next_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max)
}

/// Spawn a task that retries until a reconnect succeeds, sending one
/// [`ShellOutcome::Reconnected`] outcome. Aborting the task cancels retries.
pub(crate) fn spawn_reconnect_task(
    connection_id: String,
    reconnector: Arc<dyn Reconnector>,
    backoff: ReconnectBackoff,
    tx: mpsc::UnboundedSender<ShellOutcome>,
    tasks: &mut JoinSet<()>,
) {
    tasks.spawn(async move {
        let mut delay = backoff.initial;
        let mut attempt: u32 = 0;
        loop {
            match reconnect_once(&*reconnector).await {
                Ok((client, events)) => {
                    let _ = tx.send(ShellOutcome::Reconnected(ReconnectedOutcome {
                        connection_id,
                        client,
                        events,
                    }));
                    return;
                }
                Err(detail) => {
                    attempt = attempt.saturating_add(1);
                    let _ = tx.send(ShellOutcome::ReconnectFailed {
                        connection_id: connection_id.clone(),
                        attempt,
                        detail,
                    });
                    tokio::time::sleep(delay).await;
                    delay = next_backoff(delay, backoff.max);
                }
            }
        }
    });
}

/// Subscribe one tab's session at the cursor recorded in its state.
pub(crate) async fn execute_resubscribe(
    client: &AppClient,
    request: &ResubscribeRequest,
) -> ResubscribeOutcome {
    let result = client
        .session_subscribe(&request.session_id, request.cursor.as_ref())
        .await;
    ResubscribeOutcome {
        connection_id: request.connection_id.clone(),
        tab_id: request.tab_id,
        session_id: request.session_id.clone(),
        generation: request.generation,
        result,
    }
}

/// Spawn one resubscribe task and report its outcome to the runner.
pub(crate) fn spawn_resubscribe_task(
    client: AppClient,
    request: ResubscribeRequest,
    tx: mpsc::UnboundedSender<ShellOutcome>,
    tasks: &mut JoinSet<()>,
) {
    tasks.spawn(async move {
        let outcome = execute_resubscribe(&client, &request).await;
        let _ = tx.send(ShellOutcome::Resubscribed(Box::new(outcome)));
    });
}

impl Shell {
    pub(crate) fn connection_reconnectable(&self, connection_id: &str) -> bool {
        self.connection(connection_id)
            .is_some_and(|connection| connection.reconnect.is_some())
    }

    /// Claim the reconnect loop for a lost connection. Returns `None` when the
    /// connection is connected, already reconnecting, missing, or has no
    /// reconnector.
    pub(crate) fn start_reconnect(
        &mut self,
        connection_id: &str,
    ) -> Option<(Arc<dyn Reconnector>, ReconnectBackoff)> {
        let connection = self
            .connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)?;
        if connection.connected || connection.reconnecting {
            return None;
        }
        let reconnector = connection.reconnect.clone()?;
        connection.reconnecting = true;
        Some((reconnector, connection.reconnect_backoff))
    }

    /// Record one failed reconnect backoff attempt on all tabs belonging to `connection_id`.
    pub(crate) fn apply_reconnect_failed(
        &mut self,
        connection_id: &str,
        attempt: u32,
        detail: String,
    ) {
        for tab in &mut self.tabs {
            if tab.connection_id != connection_id {
                continue;
            }
            tab.disconnected = true;
            tab.state.record_reconnect_failure(attempt, detail.clone());
        }
        self.refresh_tab_bar();
    }

    /// Install a fresh client for a connection and return one resubscribe
    /// request per open tab on that connection.
    pub(crate) fn attach_reconnected(
        &mut self,
        connection_id: &str,
        client: AppClient,
    ) -> Option<Vec<ResubscribeRequest>> {
        let capabilities = client.server_capabilities().unwrap_or_default();
        let generation = {
            let connection = self
                .connections
                .iter_mut()
                .find(|connection| connection.id == connection_id)?;
            connection.client = client;
            connection.connected = true;
            connection.reconnecting = false;
            connection.generation = connection.generation.wrapping_add(1);
            connection.generation
        };
        let mut requests = Vec::new();
        for tab in &mut self.tabs {
            if tab.connection_id != connection_id {
                continue;
            }
            tab.resubscribing = true;
            tab.buffered_events.clear();
            tab.state.set_capabilities(capabilities.clone());
            requests.push(ResubscribeRequest {
                connection_id: connection_id.to_string(),
                tab_id: tab.id,
                session_id: tab.state.session_id.clone(),
                cursor: tab.state.cursor.clone(),
                generation,
            });
        }
        let pending = requests.len();
        if let Some(connection) = self
            .connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
        {
            connection.pending_resubscribes = pending;
            connection.resubscribing = pending > 0;
        }
        self.refresh_tab_bar();
        Some(requests)
    }

    /// Error reported immediately to an effect attempted while the connection
    /// is missing, disconnected, or resubscribing.
    pub(crate) fn connection_effect_error(&self, connection_id: &str) -> Option<ClientError> {
        match self.connection(connection_id) {
            None => Some(ClientError::Protocol(format!(
                "connection unavailable: {connection_id}"
            ))),
            Some(connection) if !connection.connected => Some(ClientError::Protocol(format!(
                "connection disconnected: {connection_id}"
            ))),
            Some(connection) if connection.resubscribing => Some(ClientError::Protocol(format!(
                "connection reconnecting: {connection_id}"
            ))),
            Some(_) => None,
        }
    }

    /// Connection-level effect gate for one tab.
    ///
    /// A tab whose own resubscribe already finished may act on the fresh
    /// connection while sibling tabs on the same connection are still
    /// resubscribing; effects produced by applying that resubscribe outcome
    /// (snapshot refresh, search cancel, extension UI cancel) must reach the
    /// server instead of being rejected as reconnecting.
    pub(crate) fn tab_effect_error(&self, tab_id: u64, connection_id: &str) -> Option<ClientError> {
        match self.connection(connection_id) {
            None => Some(ClientError::Protocol(format!(
                "connection unavailable: {connection_id}"
            ))),
            Some(connection) if !connection.connected => Some(ClientError::Protocol(format!(
                "connection disconnected: {connection_id}"
            ))),
            Some(connection) if connection.resubscribing => {
                let tab_resubscribing = self
                    .tabs
                    .iter()
                    .find(|tab| tab.id == tab_id)
                    .is_some_and(|tab| tab.resubscribing);
                tab_resubscribing.then(|| {
                    ClientError::Protocol(format!("connection reconnecting: {connection_id}"))
                })
            }
            Some(_) => None,
        }
    }

    /// Apply one `session/subscribe` outcome from a resubscribe task.
    pub(crate) fn apply_resubscribe_outcome(
        &mut self,
        outcome: ResubscribeOutcome,
    ) -> ResubscribeApplied {
        let mut applied = ResubscribeApplied::default();
        let ResubscribeOutcome {
            connection_id,
            tab_id,
            session_id,
            generation,
            result,
        } = outcome;
        let Some(connection_index) = self
            .connections
            .iter()
            .position(|connection| connection.id == connection_id)
        else {
            return applied;
        };
        if self.connections[connection_index].generation != generation {
            return applied;
        }
        let Some(tab_index) = self.tab_index_by_id(tab_id) else {
            if result.is_ok() {
                applied
                    .unsubscribe_tasks
                    .push(super::shell::UnsubscribeTask {
                        connection_id,
                        session_id,
                        is_watcher: false,
                        wait_on_busy: false,
                        cancel: false,
                    });
            }
            applied.effects = self.finish_resubscribe(connection_index);
            applied.changed = !applied.effects.is_empty();
            return applied;
        };
        if self.tabs[tab_index].connection_id != connection_id
            || self.tabs[tab_index].state.session_id != session_id
        {
            if result.is_ok() {
                applied
                    .unsubscribe_tasks
                    .push(super::shell::UnsubscribeTask {
                        connection_id: connection_id.clone(),
                        session_id,
                        is_watcher: false,
                        wait_on_busy: false,
                        cancel: false,
                    });
            }
            if self.tabs[tab_index].connection_id == connection_id {
                let tab = &mut self.tabs[tab_index];
                tab.resubscribing = false;
                tab.disconnected = false;
                let effects = tab.drain_buffered_if_settled();
                if !effects.is_empty() {
                    applied.effects.push(TabEffects {
                        tab_id: tab.id,
                        effects,
                    });
                }
                applied.changed = true;
            }
            let finished = self.finish_resubscribe(connection_index);
            if !finished.is_empty() {
                applied.effects.extend(finished);
                applied.changed = true;
            }
            if applied.changed {
                self.refresh_tab_bar();
            }
            return applied;
        }
        match result {
            Ok(result) => {
                let active = self.active;
                let tab = &mut self.tabs[tab_index];
                tab.resubscribing = false;
                // The subscribe snapshot is authoritative for the cursor and
                // transcript regardless of whether the server also replayed
                // events; when `replayed: false`, bypass `is_stale_snapshot`
                // and reset the cursor directly to the snapshot.
                let mut effects = if result.replayed {
                    tab.state.apply_resync(&result.snapshot)
                } else {
                    tab.state.apply_authoritative_resync(&result.snapshot)
                };
                effects.extend(tab.drain_buffered_if_settled());
                tab.disconnected = false;
                tab.state.mark_reconnected();
                if tab_index != active {
                    tab.unread = true;
                }
                let tab_id = tab.id;
                if !effects.is_empty() {
                    applied.effects.push(TabEffects { tab_id, effects });
                }
                applied
                    .effects
                    .extend(self.finish_resubscribe(connection_index));
                applied.changed = true;
            }
            Err(error) => {
                let terminal = matches!(
                    &error,
                    ClientError::Rpc(rpc)
                        if rpc.code == error_codes::SESSION_NOT_FOUND
                            || rpc.code == error_codes::INVALID_PARAMS
                );
                if terminal {
                    let tab = &mut self.tabs[tab_index];
                    tab.resubscribing = false;
                    tab.buffered_events.clear();
                    tab.state.running = false;
                    if tab.state.status != loom_app_client::SessionStatus::Killed {
                        tab.state.status = loom_app_client::SessionStatus::Idle;
                    }
                    tab.state.set_activity(crate::app::Activity::Idle);
                    tab.state.report_error("resubscribe", &error);
                    applied
                        .effects
                        .extend(self.finish_resubscribe(connection_index));
                    applied.changed = true;
                } else {
                    self.connection_lost_again(connection_index, Some(error.to_string()));
                    applied.restart_reconnect = true;
                    applied.changed = true;
                }
            }
        }
        if applied.changed {
            self.refresh_tab_bar();
        }
        applied
    }

    /// Release one pending resubscribe. When the last tab on a connection
    /// finishes, drain events that arrived for tabs whose own resubscribe
    /// already completed while the connection was still resubscribing.
    fn finish_resubscribe(&mut self, connection_index: usize) -> Vec<TabEffects> {
        let Some(connection) = self.connections.get_mut(connection_index) else {
            return Vec::new();
        };
        connection.pending_resubscribes = connection.pending_resubscribes.saturating_sub(1);
        if connection.pending_resubscribes != 0 {
            return Vec::new();
        }
        connection.resubscribing = false;
        let connection_id = connection.id.clone();
        let mut drained = Vec::new();
        for tab in &mut self.tabs {
            if tab.connection_id != connection_id || tab.buffered_events.is_empty() {
                continue;
            }
            let effects = tab.drain_buffered_if_settled();
            if !effects.is_empty() {
                drained.push(TabEffects {
                    tab_id: tab.id,
                    effects,
                });
            }
        }
        drained
    }

    fn connection_lost_again(&mut self, connection_index: usize, detail: Option<String>) {
        let Some(connection) = self.connections.get_mut(connection_index) else {
            return;
        };
        let connection_id = connection.id.clone();
        connection.connected = false;
        connection.reconnecting = false;
        connection.resubscribing = false;
        connection.pending_resubscribes = 0;
        connection.generation = connection.generation.wrapping_add(1);
        for tab in &mut self.tabs {
            if tab.connection_id != connection_id {
                continue;
            }
            tab.disconnected = true;
            tab.resubscribing = false;
            tab.buffered_events.clear();
            tab.state.mark_connection_lost(detail.clone());
        }
        self.refresh_tab_bar();
    }
}

impl super::shell_loop::Runner<'_> {
    pub(super) async fn handle_connection_event(
        &mut self,
        connection_id: String,
        event: loom_app_client::ClientEvent,
    ) -> Result<(), crate::error::TuiError> {
        let immediate = matches!(event, loom_app_client::ClientEvent::Disconnected(_));
        if immediate {
            self.clients.write().await.remove(&connection_id);
        }
        let reconnectable = self.shell.connection_reconnectable(&connection_id);
        let routed = self.shell.handle_connection_event(&connection_id, event);
        self.apply_shell_event_result(routed)?;
        if immediate {
            if let Some(conn) = self.shell.connection(&connection_id) {
                self.effects
                    .set_connection_gen(&connection_id, conn.generation)
                    .await;
            }
            if reconnectable {
                self.ensure_reconnect(&connection_id);
            } else {
                // Connections without a reconnector are not reconnected; their
                // loss is fatal so the terminal is restored and the error
                // reported.
                self.disconnected = true;
            }
            self.coalescer.request_immediate(self.start.elapsed());
        }
        Ok(())
    }

    pub(super) fn ensure_reconnect(&mut self, connection_id: &str) {
        if let Some((reconnector, backoff)) = self.shell.start_reconnect(connection_id) {
            spawn_reconnect_task(
                connection_id.to_string(),
                reconnector,
                backoff,
                self.shell_tx.clone(),
                &mut self.reconnect_tasks,
            );
        }
    }

    pub(super) async fn handle_reconnected(
        &mut self,
        outcome: ReconnectedOutcome,
    ) -> Result<(), crate::error::TuiError> {
        let ReconnectedOutcome {
            connection_id,
            client,
            mut events,
        } = outcome;
        let Some(requests) = self
            .shell
            .attach_reconnected(&connection_id, client.clone())
        else {
            return Ok(());
        };
        if let Some(conn) = self.shell.connection(&connection_id) {
            publish_reconnected_client(
                &self.effects,
                &self.clients,
                &connection_id,
                conn.generation,
                client.clone(),
            )
            .await;
        } else {
            self.clients
                .write()
                .await
                .insert(connection_id.clone(), client.clone());
        }
        let tx = self.event_tx.clone();
        self.forwarders.spawn(async move {
            super::shell_loop::forward_connection_events(connection_id, &mut events, tx).await;
        });
        for request in requests {
            spawn_resubscribe_task(
                client.clone(),
                request,
                self.shell_tx.clone(),
                &mut self.subscribe_tasks,
            );
        }
        self.coalescer.request_immediate(self.start.elapsed());
        Ok(())
    }

    pub(super) async fn handle_resubscribed(
        &mut self,
        outcome: ResubscribeOutcome,
    ) -> Result<(), crate::error::TuiError> {
        let connection_id = outcome.connection_id.clone();
        let applied = apply_resubscribed_outcome(&mut self.shell, &self.clients, outcome).await;
        for batch in applied.effects {
            self.dispatch_effects(batch.tab_id, batch.effects)?;
        }
        for task in applied.unsubscribe_tasks {
            self.spawn_unsubscribe(task);
        }
        if applied.changed {
            self.coalescer.request(self.start.elapsed());
        }
        if applied.restart_reconnect {
            self.ensure_reconnect(&connection_id);
        }
        Ok(())
    }
}

pub(super) async fn publish_reconnected_client(
    effects: &super::shell_loop::EffectScheduler,
    clients: &tokio::sync::RwLock<std::collections::HashMap<String, AppClient>>,
    connection_id: &str,
    generation: u64,
    client: AppClient,
) {
    // Publish the new generation before making the replacement client visible
    // so queued pre-disconnect lane requests never fire against it.
    effects.set_connection_gen(connection_id, generation).await;
    clients
        .write()
        .await
        .insert(connection_id.to_string(), client);
}

pub(super) async fn apply_resubscribed_outcome(
    shell: &mut Shell,
    clients: &tokio::sync::RwLock<std::collections::HashMap<String, AppClient>>,
    outcome: ResubscribeOutcome,
) -> ResubscribeApplied {
    let connection_id = outcome.connection_id.clone();
    let applied = shell.apply_resubscribe_outcome(outcome);
    if applied.restart_reconnect {
        clients.write().await.remove(&connection_id);
    }
    applied
}
