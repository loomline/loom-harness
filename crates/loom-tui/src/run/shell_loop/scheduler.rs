//! Effect scheduling for the shell runner.
//!
//! Ordering contract:
//!
//! - Control effects (`Cancel`, `CancelSession`, `ResolveInteraction`,
//!   `ExtensionUiResolve`) answer or abort work that another in-flight request
//!   may be blocked on. Example: `command/run` for an extension command awaits
//!   the user's `extension/ui/resolve` on the server, so queueing the resolve
//!   behind the command deadlocks until the server's UI timeout. Each control
//!   effect therefore runs on its own task immediately and never waits behind
//!   any other request. This is safe because every control effect reacts to
//!   server-originated state the tab already observed (a running turn, a
//!   pending interaction, a shown extension UI request), so the request it
//!   targets was already accepted by the server.
//! - Every other effect runs on its tab's serial lane: one request at a time,
//!   in submission order. This preserves prompt/steer order, the issue order
//!   of session switches (`OpenSession`, `ReloadTranscript`,
//!   `ResyncTranscript`) that the tab's
//!   pending-switch counter and buffered events rely on, and the order of
//!   mutations such as `SetModel` followed by `Prompt`.
//! - Lanes of different tabs are independent, so a slow request (compact,
//!   long command) on one tab never delays another tab.
//!
//! Outcomes can thus arrive out of submission order across lanes and between
//! control effects and lane effects. State handlers that apply a
//! session-scoped result check the originating session id carried by the
//! outcome against the tab's current session before applying it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use loom_app_client::{AppClient, ClientError};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinSet;

use crate::app::RpcEffect;

use super::super::effects::{execute_effect_with_workspace, failure_outcome};
use super::{EffectRequest, OutcomeEnvelope};

type Clients = Arc<RwLock<HashMap<String, AppClient>>>;

/// Runs effects for every tab under the ordering contract in the module docs.
pub(in crate::run) struct EffectScheduler {
    clients: Clients,
    connection_gens: Arc<RwLock<HashMap<String, u64>>>,
    outcome_tx: mpsc::UnboundedSender<OutcomeEnvelope>,
    lanes: HashMap<u64, mpsc::UnboundedSender<EffectRequest>>,
    tasks: JoinSet<()>,
}

impl EffectScheduler {
    pub(in crate::run) fn new(
        clients: Clients,
        outcome_tx: mpsc::UnboundedSender<OutcomeEnvelope>,
    ) -> Self {
        Self {
            clients,
            connection_gens: Arc::new(RwLock::new(HashMap::new())),
            outcome_tx,
            lanes: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    /// Record the current generation for `connection_id` so pre-disconnect
    /// lane requests cannot fire against a replacement client before resubscribe.
    pub(in crate::run) async fn set_connection_gen(&self, connection_id: &str, generation: u64) {
        self.connection_gens
            .write()
            .await
            .insert(connection_id.to_string(), generation);
    }

    #[cfg(test)]
    pub(super) fn connection_gens_for_test(&self) -> Arc<RwLock<HashMap<String, u64>>> {
        self.connection_gens.clone()
    }

    /// Start or enqueue one effect request.
    pub(in crate::run) fn submit(&mut self, request: EffectRequest) {
        if is_control_effect(&request.effect) {
            let clients = self.clients.clone();
            let gens = self.connection_gens.clone();
            let tx = self.outcome_tx.clone();
            self.tasks.spawn(async move {
                let envelope = run_request(&clients, &gens, request, true).await;
                let _ = tx.send(envelope);
            });
            return;
        }
        let tab_id = request.tab_id;
        let request = match self.lanes.get(&tab_id) {
            Some(lane) => match lane.send(request) {
                Ok(()) => return,
                // The lane worker is gone (it can only stop after a panic);
                // start a fresh lane rather than dropping the request.
                Err(mpsc::error::SendError(request)) => request,
            },
            None => request,
        };
        let lane = self.spawn_lane();
        let _ = lane.send(request);
        self.lanes.insert(tab_id, lane);
    }

    /// Drop a closed tab's lane; already queued requests still complete.
    pub(in crate::run) fn close_lane(&mut self, tab_id: u64) {
        self.lanes.remove(&tab_id);
    }

    /// Whether any lane or control task is still alive.
    pub(in crate::run) fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// Reap one finished lane or control task.
    pub(in crate::run) async fn join_next(&mut self) -> Option<()> {
        self.tasks.join_next().await.map(|_| ())
    }

    /// Close every lane, let in-flight requests finish within `budget`, then
    /// abort whatever is still running.
    pub(in crate::run) async fn shutdown(mut self, budget: Duration) {
        self.lanes.clear();
        let tasks = &mut self.tasks;
        let _ = tokio::time::timeout(budget, async { while tasks.join_next().await.is_some() {} })
            .await;
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }

    fn spawn_lane(&mut self) -> mpsc::UnboundedSender<EffectRequest> {
        let (lane_tx, mut lane_rx) = mpsc::unbounded_channel::<EffectRequest>();
        let clients = self.clients.clone();
        let gens = self.connection_gens.clone();
        let tx = self.outcome_tx.clone();
        self.tasks.spawn(async move {
            while let Some(request) = lane_rx.recv().await {
                let envelope = run_request(&clients, &gens, request, false).await;
                if tx.send(envelope).is_err() {
                    break;
                }
            }
        });
        lane_tx
    }
}

/// Effects that must never wait behind another request; see the module docs.
fn is_control_effect(effect: &RpcEffect) -> bool {
    matches!(
        effect,
        RpcEffect::Cancel
            | RpcEffect::CancelSession(_)
            | RpcEffect::TaskStop { .. }
            | RpcEffect::ResolveInteraction { .. }
            | RpcEffect::ExtensionUiResolve { .. }
            | RpcEffect::SetPermissionMode {
                quick_switch_id: Some(_),
                ..
            }
    )
}

async fn run_request(
    clients: &Clients,
    connection_gens: &Arc<RwLock<HashMap<String, u64>>>,
    request: EffectRequest,
    is_control: bool,
) -> OutcomeEnvelope {
    // Resolve the client at execution time so a request queued before a
    // reconnect uses the replacement client only when its stamped connection
    // generation still matches. Stale non-control lane requests fail fast
    // instead of firing before resubscribe completes.
    let connection_id = request.connection_id.clone();
    let read_only_open = matches!(
        &request.effect,
        RpcEffect::OpenSession {
            target: crate::app::SessionTarget::ReadOnly(_)
        }
    );
    if !is_control && let Some(expected_gen) = request.connection_gen {
        let current_gen = connection_gens.read().await.get(&connection_id).copied();
        if let Some(current_gen) = current_gen
            && current_gen != expected_gen
        {
            return OutcomeEnvelope {
                tab_id: request.tab_id,
                connection_id: connection_id.clone(),
                read_only_open,
                outcome: failure_outcome(
                    request.effect,
                    &request.session_id,
                    ClientError::Protocol(format!(
                        "connection reconnecting: {connection_id} (stale generation)"
                    )),
                ),
            };
        }
    }
    let client = clients.read().await.get(&connection_id).cloned();
    let outcome = match client {
        Some(client) => {
            execute_effect_with_workspace(
                request.effect,
                &client,
                &request.session_id,
                request.workspace.as_deref(),
            )
            .await
        }
        None => failure_outcome(
            request.effect,
            &request.session_id,
            ClientError::Protocol(format!("connection unavailable: {connection_id}")),
        ),
    };
    OutcomeEnvelope {
        tab_id: request.tab_id,
        connection_id,
        read_only_open,
        outcome,
    }
}
