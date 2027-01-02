//! Background list-change notification listener for connected MCP servers.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_mcp::{McpClient, ServerNotification};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::connect::{RawDiscovered, discover_raw};

const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";
const RESOURCES_LIST_CHANGED: &str = "notifications/resources/list_changed";

pub(super) enum RefreshEvent {
    Refreshed(Result<RawDiscovered, LoomError>),
    Disconnected(String),
}

pub(super) type RefreshOutcome = (String, RefreshEvent);

pub(super) enum ListenerCommand {
    /// Run any pending refresh and acknowledge once its result is queued.
    Sync(oneshot::Sender<()>),
}

pub(super) struct ListenerHandle {
    pub(super) commands: UnboundedSender<ListenerCommand>,
    pub(super) handle: JoinHandle<()>,
}

/// Spawn a list-change listener task for `client` when a Tokio runtime is
/// active and the transport exposes a notification stream.
pub(super) fn spawn_listener(
    listeners: &mut BTreeMap<String, ListenerHandle>,
    refresh_tx: &UnboundedSender<RefreshOutcome>,
    name: &str,
    client: Arc<McpClient>,
    timeout: Duration,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Some(notifications) = client.take_notifications() else {
        return;
    };
    let (commands_tx, commands_rx) = unbounded_channel();
    let results = refresh_tx.clone();
    let task_name = name.to_string();
    let join = handle.spawn(async move {
        listen_for_refreshes(
            task_name,
            client,
            notifications,
            commands_rx,
            results,
            timeout,
        )
        .await;
    });
    if let Some(previous) = listeners.insert(
        name.to_string(),
        ListenerHandle {
            commands: commands_tx,
            handle: join,
        },
    ) {
        previous.handle.abort();
    }
}

/// Ask every live listener to flush any pending list-change notification and
/// wait up to `timeout` for acknowledgements.
pub(super) async fn sync_all_listeners(
    listeners: &mut BTreeMap<String, ListenerHandle>,
    timeout: Duration,
) {
    let names: Vec<String> = listeners.keys().cloned().collect();
    let mut acks = Vec::new();
    for name in names {
        let Some(listener) = listeners.get(&name) else {
            continue;
        };
        let (tx, rx) = oneshot::channel();
        if listener.commands.send(ListenerCommand::Sync(tx)).is_ok() {
            acks.push(rx);
        } else if let Some(listener) = listeners.remove(&name) {
            listener.handle.abort();
        }
    }
    if acks.is_empty() {
        return;
    }
    let _ = tokio::time::timeout(timeout, futures::future::join_all(acks)).await;
}

fn is_list_changed(method: &str) -> bool {
    matches!(method, TOOLS_LIST_CHANGED | RESOURCES_LIST_CHANGED)
}

async fn refresh_discovery_raw(
    name: &str,
    client: &Arc<McpClient>,
    timeout: Duration,
) -> Result<RawDiscovered, LoomError> {
    match tokio::time::timeout(timeout, discover_raw(client)).await {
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

/// Watch one server's notification stream and refresh its raw tools/resources
/// on list-change notifications. The manager applies the current wrapper config
/// when draining the result so wrapper-only updates never need a listener
/// restart.
pub(super) async fn listen_for_refreshes(
    name: String,
    client: Arc<McpClient>,
    mut notifications: Receiver<ServerNotification>,
    mut commands: UnboundedReceiver<ListenerCommand>,
    results: UnboundedSender<RefreshOutcome>,
    timeout: Duration,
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
                    let result = refresh_discovery_raw(&name, &client, timeout).await;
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
                    let result = refresh_discovery_raw(&name, &client, timeout).await;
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
