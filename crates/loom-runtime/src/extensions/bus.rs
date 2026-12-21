//! Ordered, best-effort, non-durable extension event bus backed by a dedicated
//! worker.
//!
//! Events are dispatched in publish order onto the host generation that
//! produced them. The worker waits briefly while a newer generation is being
//! published so outgoing events drain before generation advance; events for a
//! generation the host has already moved past are dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::{BusSink, ExecutionScope, Generation, validate_bus_topic};
use serde_json::Value;

struct PublishItem {
    generation: Generation,
    topic: String,
    payload: Value,
    scope: Option<ExecutionScope>,
}

struct HostSlot {
    host: Mutex<Option<Weak<dyn loom_ext::ExtensionRuntimeHost>>>,
    ready: Condvar,
    closed: AtomicBool,
}

/// Runtime-owned [`BusSink`] used by extension hosts for inter-extension
/// messaging.
pub struct ExtensionBusSink {
    tx: Mutex<Sender<PublishItem>>,
    slot: Arc<HostSlot>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl ExtensionBusSink {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<PublishItem>();
        let slot = Arc::new(HostSlot {
            host: Mutex::new(None),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
        });
        let worker_slot = slot.clone();
        let _ = std::thread::Builder::new()
            .name("loom-extension-bus".to_string())
            .spawn(move || run_worker(rx, worker_slot));
        Self {
            tx: Mutex::new(tx),
            slot,
        }
    }

    /// Bind the sink to the session's live extension host.
    pub fn set_host(&self, host: Arc<dyn loom_ext::ExtensionRuntimeHost>) {
        *lock(&self.slot.host) = Some(Arc::downgrade(&host));
        self.slot.ready.notify_all();
    }
}

impl Default for ExtensionBusSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ExtensionBusSink {
    fn drop(&mut self) {
        self.slot.closed.store(true, Ordering::SeqCst);
        self.slot.ready.notify_all();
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
        lock(&self.tx)
            .send(item)
            .map_err(|_| LoomError::new(ErrorKind::Config, "extension bus sink is unavailable"))?;
        Ok(())
    }
}

fn run_worker(rx: Receiver<PublishItem>, slot: Arc<HostSlot>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    else {
        return;
    };
    while let Ok(item) = rx.recv() {
        runtime.block_on(dispatch(&slot, item));
    }
}

fn resolve_host(slot: &HostSlot) -> Option<Arc<dyn loom_ext::ExtensionRuntimeHost>> {
    loop {
        {
            let guard = lock(&slot.host);
            if let Some(weak) = guard.as_ref() {
                return weak.upgrade();
            }
            if slot.closed.load(Ordering::SeqCst) {
                return None;
            }
            let _ = slot.ready.wait_timeout(guard, Duration::from_millis(10));
        }
    }
}

async fn dispatch(slot: &HostSlot, item: PublishItem) {
    let Some(host) = resolve_host(slot) else {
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

        sink.publish(
            "ext",
            Generation::new(1),
            "demo/topic",
            json!({"n": 1}),
            None,
        )
        .await
        .unwrap();
    }
}
