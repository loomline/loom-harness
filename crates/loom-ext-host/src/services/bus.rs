//! Lazy Tokio-task inter-extension event bus with barrier-based drain.
//!
//! Spawns zero OS threads and zero Tokio tasks until the first event is
//! published. `drain(generation, timeout)` sends a oneshot barrier through the
//! FIFO channel so every event published before `drain` (including during
//! `session_shutdown`) finishes delivery before generation advancement.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, BUS_DRAIN, BusEnvelope, BusService, EVENT_PUBLISH, ServiceCall,
    ServiceError, ServiceHandler,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::warn;

use crate::participant::{GenerationParticipant, ParticipantState};

const DEFAULT_BUS_CAPACITY: usize = 256;

/// Callback invoked by [`LazyBusService`] to deliver each queued envelope.
pub type BusDispatcher =
    Arc<dyn Fn(BusEnvelope) -> BoxFuture<'static, Result<(), LoomError>> + Send + Sync>;

enum BusCommand {
    Deliver(Box<BusEnvelope>),
    Drain { ack: oneshot::Sender<()> },
}

/// Lazy FIFO event bus backed by a single on-demand Tokio task.
pub struct LazyBusService {
    capacity: usize,
    sender: Mutex<Option<mpsc::Sender<BusCommand>>>,
    dispatcher: Arc<RwLock<Option<BusDispatcher>>>,
    runtime_handle: RwLock<Option<tokio::runtime::Handle>>,
}

impl LazyBusService {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_BUS_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            sender: Mutex::new(None),
            dispatcher: Arc::new(RwLock::new(None)),
            runtime_handle: RwLock::new(None),
        }
    }

    pub fn with_runtime_handle(self, handle: tokio::runtime::Handle) -> Self {
        self.set_runtime_handle(Some(handle));
        self
    }

    pub fn set_runtime_handle(&self, handle: Option<tokio::runtime::Handle>) {
        *self
            .runtime_handle
            .write()
            .expect("bus runtime handle lock poisoned") = handle;
    }

    /// Attaches or replaces the downstream envelope dispatcher.
    pub fn set_dispatcher(&self, dispatcher: BusDispatcher) {
        *self
            .dispatcher
            .write()
            .expect("bus dispatcher lock poisoned") = Some(dispatcher);
    }

    /// Returns whether the background Tokio task has been spawned yet.
    pub async fn is_spawned(&self) -> bool {
        self.sender.lock().await.is_some()
    }

    async fn ensure_sender(&self) -> mpsc::Sender<BusCommand> {
        let mut guard = self.sender.lock().await;
        if let Some(tx) = guard.as_ref()
            && !tx.is_closed()
        {
            return tx.clone();
        }
        let (tx, mut rx) = mpsc::channel::<BusCommand>(self.capacity);
        let dispatcher = self.dispatcher.clone();
        let runtime_handle = self
            .runtime_handle
            .read()
            .expect("bus runtime handle lock poisoned")
            .clone();
        let task = async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    BusCommand::Deliver(envelope) => {
                        let cb = dispatcher
                            .read()
                            .expect("bus dispatcher lock poisoned")
                            .clone();
                        if let Some(cb) = cb
                            && let Err(err) = cb(*envelope).await
                        {
                            warn!(error = %err.message, "bus envelope delivery failed");
                        }
                    }
                    BusCommand::Drain { ack } => {
                        let _ = ack.send(());
                    }
                }
            }
        };
        if let Some(handle) = runtime_handle {
            handle.spawn(task);
        } else {
            tokio::spawn(task);
        }
        *guard = Some(tx.clone());
        tx
    }
}

impl Default for LazyBusService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl BusService for LazyBusService {
    async fn publish(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        topic: &str,
        payload: Value,
    ) -> Result<(), ServiceError> {
        if topic.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "bus topic must not be empty".to_string(),
            ));
        }
        let tx = self.ensure_sender().await;
        let envelope = BusEnvelope {
            topic: topic.to_string(),
            payload,
            sender: extension_id.to_string(),
            generation,
            scope: scope.clone(),
        };
        tx.send(BusCommand::Deliver(Box::new(envelope)))
            .await
            .map_err(|_| ServiceError::Internal("bus task terminated unexpectedly".to_string()))
    }

    async fn drain(&self, generation: u64, timeout: Duration) -> Result<(), ServiceError> {
        let tx = {
            let guard = self.sender.lock().await;
            match guard.as_ref() {
                Some(tx) if !tx.is_closed() => tx.clone(),
                _ => return Ok(()),
            }
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.send(BusCommand::Drain { ack: ack_tx })
            .await
            .map_err(|_| ServiceError::Internal("bus task terminated during drain".to_string()))?;
        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(ServiceError::Internal(
                "bus drain barrier dropped unexpectedly".to_string(),
            )),
            Err(_) => Err(ServiceError::Internal(format!(
                "bus drain timed out for generation {generation}"
            ))),
        }
    }
}

#[async_trait]
impl ServiceHandler for LazyBusService {
    fn service_name(&self) -> &str {
        "bus"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "publish" => Some(EVENT_PUBLISH),
            "drain" => Some(BUS_DRAIN),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "publish" => {
                let topic = call
                    .params
                    .get("topic")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams("bus.publish requires `topic` string".into())
                    })?;
                let payload = call.params.get("payload").cloned().unwrap_or(Value::Null);
                self.publish(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    topic,
                    payload,
                )
                .await?;
                Ok(json!({ "ok": true }))
            }
            "drain" => {
                let timeout_ms = call
                    .params
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(5_000);
                self.drain(call.generation, Duration::from_millis(timeout_ms))
                    .await?;
                Ok(json!({ "ok": true }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown bus method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl GenerationParticipant for LazyBusService {
    async fn on_quiesce(
        &self,
        outgoing_generation: u64,
        grace: Duration,
    ) -> Option<ParticipantState> {
        if let Err(err) = self.drain(outgoing_generation, grace).await {
            warn!(
                generation = outgoing_generation,
                error = %err,
                "bus drain failed during generation quiesce"
            );
        }
        None
    }
}
