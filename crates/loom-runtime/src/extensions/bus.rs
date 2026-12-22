//! Ordered, best-effort, non-durable extension event bus backed by a lazy
//! async worker.
//!
//! No OS thread or task is spawned until the first event is published. Inside
//! a Tokio runtime, dispatch runs on a spawned task; outside one, it falls back
//! safely to a single lazily spawned worker thread.
//!
//! Events are dispatched in publish order onto the host generation that
//! produced them. The worker waits briefly while a newer generation is being
//! published so outgoing events drain before generation advance; events for a
//! generation the host has already moved past are dropped.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::{BusSink, ExecutionScope, Generation, validate_bus_topic};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

struct PublishItem {
    generation: Generation,
    topic: String,
    payload: Value,
    scope: Option<ExecutionScope>,
}

struct BusState {
    host: Mutex<Option<Weak<dyn loom_ext::ExtensionRuntimeHost>>>,
    ready: Notify,
    closed: AtomicBool,
    pending: AtomicUsize,
    drained: Notify,
}

impl BusState {
    fn mark_item_done(&self) {
        if self.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.drained.notify_waiters();
        }
    }
}

/// Runtime-owned [`BusSink`] used by extension hosts for inter-extension
/// messaging.
pub struct ExtensionBusSink {
    handle: Option<tokio::runtime::Handle>,
    tx: Mutex<Option<mpsc::UnboundedSender<PublishItem>>>,
    state: Arc<BusState>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl ExtensionBusSink {
    /// Creates an idle bus sink without spawning any thread or async task.
    ///
    /// Captures the enclosing Tokio runtime handle (when present) so lazy
    /// worker spawns triggered from ephemeral `block_on` bridges (such as
    /// synchronous Lua callbacks) run on the long-lived host runtime rather
    /// than dying when the ephemeral runtime drops.
    pub fn new() -> Self {
        Self {
            handle: tokio::runtime::Handle::try_current().ok(),
            tx: Mutex::new(None),
            state: Arc::new(BusState {
                host: Mutex::new(None),
                ready: Notify::new(),
                closed: AtomicBool::new(false),
                pending: AtomicUsize::new(0),
                drained: Notify::new(),
            }),
        }
    }

    /// Bind the sink to the session's live extension host.
    pub fn set_host(&self, host: Arc<dyn loom_ext::ExtensionRuntimeHost>) {
        *lock(&self.state.host) = Some(Arc::downgrade(&host));
        self.state.ready.notify_waiters();
    }

    /// Wait up to `timeout` for all currently queued or in-flight bus events
    /// to finish dispatching.
    pub async fn drain(&self, timeout: Duration) {
        let state = &self.state;
        let _ = tokio::time::timeout(timeout, async {
            loop {
                let notified = state.drained.notified();
                if state.pending.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }

    fn sender(&self) -> mpsc::UnboundedSender<PublishItem> {
        let mut guard = lock(&self.tx);
        if let Some(tx) = guard.as_ref() {
            return tx.clone();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let state = self.state.clone();
        if let Some(handle) = self.handle.as_ref() {
            handle.spawn(run_worker(rx, state));
        } else {
            let _ = std::thread::Builder::new()
                .name("loom-extension-bus".to_string())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(run_worker(rx, state));
                });
        }
        *guard = Some(tx.clone());
        tx
    }
}

impl Default for ExtensionBusSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ExtensionBusSink {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::SeqCst);
        *lock(&self.tx) = None;
        self.state.ready.notify_waiters();
        self.state.drained.notify_waiters();
    }
}

#[async_trait]
impl BusSink for ExtensionBusSink {
    async fn publish(
        &self,
        extension_id: &str,
        generation: Generation,
        topic: &str,
        payload: Value,
        scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError> {
        if extension_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "extension id must not be empty",
            ));
        }
        validate_bus_topic(topic)?;
        let item = PublishItem {
            generation,
            topic: topic.to_string(),
            payload,
            scope,
        };
        let tx = self.sender();
        self.state.pending.fetch_add(1, Ordering::SeqCst);
        if tx.send(item).is_err() {
            self.state.mark_item_done();
            return Err(LoomError::new(
                ErrorKind::Config,
                "extension bus sink is unavailable",
            ));
        }
        Ok(())
    }
}

async fn run_worker(mut rx: mpsc::UnboundedReceiver<PublishItem>, state: Arc<BusState>) {
    while let Some(item) = rx.recv().await {
        dispatch(&state, item).await;
        state.mark_item_done();
    }
}

async fn resolve_host(state: &BusState) -> Option<Arc<dyn loom_ext::ExtensionRuntimeHost>> {
    loop {
        let notified = state.ready.notified();
        {
            let guard = lock(&state.host);
            if let Some(weak) = guard.as_ref() {
                return weak.upgrade();
            }
            if state.closed.load(Ordering::SeqCst) {
                return None;
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(10), notified).await;
    }
}

async fn dispatch(state: &BusState, item: PublishItem) {
    let Some(host) = resolve_host(state).await else {
        return;
    };
    let mut waited = 0;
    loop {
        let current = host.generation();
        if current == item.generation.get() {
            let snapshot = host.snapshot();
            let result = loom_ext::publish_bus_event(
                &snapshot,
                &item.topic,
                &item.payload,
                item.scope.as_ref(),
            )
            .await;
            if let Err(error) = result {
                tracing::warn!(
                    topic = %item.topic,
                    error = %error,
                    "extension bus dispatch failed"
                );
            }
            return;
        }
        // A newer generation can be built while its session_start handlers
        // publish; wait briefly for the host to publish the swap. Once the host
        // has moved past the event's generation the event is stale.
        if current > item.generation.get() || waited >= 100 {
            return;
        }
        waited += 1;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn publish_validates_and_enqueues_before_host_is_set() {
        let sink = ExtensionBusSink::new();
        assert!(
            lock(&sink.tx).is_none(),
            "new bus sink must not spawn a worker before first publish"
        );
        let error = sink
            .publish("", Generation::new(1), "demo/topic", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("extension id"), "{}", error.message);

        let error = sink
            .publish("ext", Generation::new(1), "single", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("invalid bus topic"),
            "{}",
            error.message
        );
        assert!(
            lock(&sink.tx).is_none(),
            "rejected publishes must not spawn a worker"
        );

        sink.publish(
            "ext",
            Generation::new(1),
            "demo/topic",
            json!({"n": 1}),
            None,
        )
        .await
        .unwrap();
        assert!(lock(&sink.tx).is_some());
        // Drain times out cleanly when no host is attached.
        sink.drain(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn drain_returns_immediately_when_idle() {
        let sink = ExtensionBusSink::new();
        sink.drain(Duration::from_millis(50)).await;
        assert_eq!(sink.state.pending.load(Ordering::SeqCst), 0);
    }
}
