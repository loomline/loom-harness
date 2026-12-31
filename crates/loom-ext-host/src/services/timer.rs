//! Lazy, zero-OS-thread Tokio timer and watchdog service (`timer`).
//!
//! Spawns zero OS threads and zero Tokio tasks until [`LazyTimerService::schedule`]
//! is invoked. Every timer is bound to `(extension_id, generation, session_id)`
//! and auto-cancels on `cancel_generation`, `cancel_session`, or [`Drop`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, LifecycleEvent, SERVICE_TIMER, ServiceCall, ServiceError, ServiceHandler,
    TIMER_SCHEDULE,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::participant::{GenerationParticipant, ParticipantState};

/// Async callback invoked when a scheduled timer fires.
pub type TimerFiredSink =
    Arc<dyn Fn(LifecycleEvent, AbiExecutionScope) -> BoxFuture<'static, ()> + Send + Sync>;

/// Public snapshot of an active scheduled timer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimerInfo {
    pub timer_id: String,
    pub extension_id: String,
    pub generation: u64,
    pub session_id: String,
    pub tag: String,
    pub delay_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
    pub payload: Value,
}

struct TimerScheduleState {
    delay_ms: u64,
    deadline: Instant,
    reset_epoch: u64,
}

struct TimerEntry {
    info: TimerInfo,
    cancel: CancellationToken,
    notify: Arc<Notify>,
    state: Arc<Mutex<TimerScheduleState>>,
}

/// Parameters for scheduling a timer via [`LazyTimerService::schedule`].
#[derive(Debug, Clone)]
pub struct ScheduleTimerRequest {
    pub extension_id: String,
    pub generation: u64,
    pub scope: AbiExecutionScope,
    pub tag: String,
    pub delay_ms: u64,
    pub interval_ms: Option<u64>,
    pub payload: Value,
}

/// Lazy generation- and session-scoped timer service backed by Tokio tasks.
pub struct LazyTimerService {
    next_id: AtomicU64,
    timers: Arc<Mutex<HashMap<String, TimerEntry>>>,
    sink: Arc<RwLock<Option<TimerFiredSink>>>,
    runtime_handle: RwLock<Option<tokio::runtime::Handle>>,
}

impl LazyTimerService {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            timers: Arc::new(Mutex::new(HashMap::new())),
            sink: Arc::new(RwLock::new(None)),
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
            .unwrap_or_else(|e| e.into_inner()) = handle;
    }

    /// Installs or replaces the callback invoked with [`LifecycleEvent::TimerFired`].
    pub fn set_sink(&self, sink: Option<TimerFiredSink>) {
        *self.sink.write().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    /// Returns the total number of currently active timers across all scopes.
    pub fn active_count(&self) -> usize {
        self.timers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Lists active timers owned by `(extension_id, session_id)`.
    pub fn list_timers(&self, extension_id: &str, session_id: &str) -> Vec<TimerInfo> {
        let mut out: Vec<TimerInfo> = self
            .timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| {
                entry.info.extension_id == extension_id && entry.info.session_id == session_id
            })
            .map(|entry| entry.info.clone())
            .collect();
        out.sort_by(|left, right| left.timer_id.cmp(&right.timer_id));
        out
    }

    /// Schedules a new one-shot or repeating timer bound to `request`'s identity.
    pub fn schedule(&self, request: ScheduleTimerRequest) -> Result<String, ServiceError> {
        let ScheduleTimerRequest {
            extension_id,
            generation,
            scope,
            tag,
            delay_ms,
            interval_ms,
            payload,
        } = request;
        if tag.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "timer.schedule requires non-empty string `tag`".to_string(),
            ));
        }
        let timer_id = format!("timer-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let info = TimerInfo {
            timer_id: timer_id.clone(),
            extension_id,
            generation,
            session_id: scope.session_id.clone(),
            tag: tag.clone(),
            delay_ms,
            interval_ms,
            payload: payload.clone(),
        };
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        let deadline = Instant::now() + Duration::from_millis(delay_ms);
        let state = Arc::new(Mutex::new(TimerScheduleState {
            delay_ms,
            deadline,
            reset_epoch: 0,
        }));

        let entry = TimerEntry {
            info,
            cancel: cancel.clone(),
            notify: Arc::clone(&notify),
            state: Arc::clone(&state),
        };
        self.timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(timer_id.clone(), entry);

        let timers = Arc::clone(&self.timers);
        let sink = Arc::clone(&self.sink);
        let id_for_task = timer_id.clone();
        let task = async move {
            loop {
                let (current_deadline, current_epoch) = {
                    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    (guard.deadline, guard.reset_epoch)
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = notify.notified() => continue,
                    () = tokio::time::sleep_until(current_deadline) => {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let should_fire = {
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.reset_epoch != current_epoch || Instant::now() < guard.deadline {
                                false
                            } else {
                                if let Some(interval) = interval_ms {
                                    guard.deadline = Instant::now() + Duration::from_millis(interval);
                                    guard.delay_ms = interval;
                                }
                                true
                            }
                        };
                        if !should_fire {
                            continue;
                        }
                        if interval_ms.is_none() {
                            timers
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&id_for_task);
                        }
                        let maybe_sink = sink
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if let Some(sink) = maybe_sink {
                            sink(
                                LifecycleEvent::TimerFired {
                                    timer_id: id_for_task.clone(),
                                    tag: tag.clone(),
                                    payload: payload.clone(),
                                },
                                scope.clone(),
                            )
                            .await;
                        }
                        if interval_ms.is_none() {
                            break;
                        }
                    }
                }
            }
        };

        let handle = self
            .runtime_handle
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(handle) = handle {
            handle.spawn(task);
        } else if let Ok(current) = tokio::runtime::Handle::try_current() {
            current.spawn(task);
        } else {
            self.timers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&timer_id);
            return Err(ServiceError::Internal(
                "no active tokio runtime available to schedule timer".to_string(),
            ));
        }

        Ok(timer_id)
    }

    /// Resets the countdown of an active timer owned by `(extension_id, session_id)`.
    pub fn reset(
        &self,
        extension_id: &str,
        session_id: &str,
        timer_id: &str,
        delay_ms: Option<u64>,
    ) -> Result<(), ServiceError> {
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = timers.get_mut(timer_id) else {
            return Err(ServiceError::NotFound(format!(
                "timer `{timer_id}` not found"
            )));
        };
        if entry.info.extension_id != extension_id || entry.info.session_id != session_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot reset timer `{timer_id}`"
            )));
        }
        let next_delay = {
            let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let next = delay_ms.unwrap_or(state.delay_ms);
            state.delay_ms = next;
            state.deadline = Instant::now() + Duration::from_millis(next);
            state.reset_epoch = state.reset_epoch.wrapping_add(1);
            next
        };
        entry.info.delay_ms = next_delay;
        entry.notify.notify_one();
        Ok(())
    }

    /// Cancels and removes an active timer owned by `(extension_id, session_id)`.
    pub fn cancel(
        &self,
        extension_id: &str,
        session_id: &str,
        timer_id: &str,
    ) -> Result<(), ServiceError> {
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = timers.get(timer_id) else {
            return Err(ServiceError::NotFound(format!(
                "timer `{timer_id}` not found"
            )));
        };
        if entry.info.extension_id != extension_id || entry.info.session_id != session_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot cancel timer `{timer_id}`"
            )));
        }
        if let Some(removed) = timers.remove(timer_id) {
            removed.cancel.cancel();
        }
        Ok(())
    }

    /// Cancels and removes all timers belonging to `generation`.
    pub fn cancel_generation(&self, generation: u64) -> usize {
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = timers
            .iter()
            .filter(|(_, entry)| entry.info.generation == generation)
            .map(|(id, _)| id.clone())
            .collect();
        let count = ids.len();
        for id in ids {
            if let Some(entry) = timers.remove(&id) {
                entry.cancel.cancel();
            }
        }
        count
    }

    /// Cancels and removes all timers belonging to `session_id`.
    pub fn cancel_session(&self, session_id: &str) -> usize {
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = timers
            .iter()
            .filter(|(_, entry)| entry.info.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        let count = ids.len();
        for id in ids {
            if let Some(entry) = timers.remove(&id) {
                entry.cancel.cancel();
            }
        }
        count
    }

    /// Cancels and removes every active timer.
    pub fn cancel_all(&self) -> usize {
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        let count = timers.len();
        for (_, entry) in timers.drain() {
            entry.cancel.cancel();
        }
        count
    }
}

impl Default for LazyTimerService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LazyTimerService {
    fn drop(&mut self) {
        if let Ok(mut timers) = self.timers.lock() {
            for (_, entry) in timers.drain() {
                entry.cancel.cancel();
            }
        }
    }
}

#[async_trait]
impl ServiceHandler for LazyTimerService {
    fn service_name(&self) -> &str {
        SERVICE_TIMER
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(TIMER_SCHEDULE)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "schedule" => {
                let delay_ms = call
                    .params
                    .get("delay_ms")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "timer.schedule requires integer `delay_ms`".to_string(),
                        )
                    })?;
                let interval_ms = match call.params.get("interval_ms") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(num)) => Some(num.as_u64().ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "timer.schedule `interval_ms` must be a non-negative integer"
                                .to_string(),
                        )
                    })?),
                    Some(_) => {
                        return Err(ServiceError::InvalidParams(
                            "timer.schedule `interval_ms` must be a non-negative integer"
                                .to_string(),
                        ));
                    }
                };
                if interval_ms == Some(0) {
                    return Err(ServiceError::InvalidParams(
                        "timer.schedule `interval_ms` must be > 0".to_string(),
                    ));
                }
                let tag = call
                    .params
                    .get("tag")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "timer.schedule requires non-empty string `tag`".to_string(),
                        )
                    })?;
                let payload = call.params.get("payload").cloned().unwrap_or(Value::Null);
                let timer_id = self.schedule(ScheduleTimerRequest {
                    extension_id: call.extension_id,
                    generation: call.generation,
                    scope: call.scope,
                    tag: tag.to_string(),
                    delay_ms,
                    interval_ms,
                    payload,
                })?;
                Ok(json!({ "timer_id": timer_id }))
            }
            "reset" => {
                let timer_id = call
                    .params
                    .get("timer_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "timer.reset requires non-empty string `timer_id`".to_string(),
                        )
                    })?;
                let delay_ms = match call.params.get("delay_ms") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(num)) => Some(num.as_u64().ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "timer.reset `delay_ms` must be a non-negative integer".to_string(),
                        )
                    })?),
                    Some(_) => {
                        return Err(ServiceError::InvalidParams(
                            "timer.reset `delay_ms` must be a non-negative integer".to_string(),
                        ));
                    }
                };
                self.reset(
                    &call.extension_id,
                    &call.scope.session_id,
                    timer_id,
                    delay_ms,
                )?;
                Ok(json!({ "ok": true, "timer_id": timer_id }))
            }
            "cancel" => {
                let timer_id = call
                    .params
                    .get("timer_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "timer.cancel requires non-empty string `timer_id`".to_string(),
                        )
                    })?;
                self.cancel(&call.extension_id, &call.scope.session_id, timer_id)?;
                Ok(json!({ "ok": true, "timer_id": timer_id }))
            }
            "list" => {
                let timers = self.list_timers(&call.extension_id, &call.scope.session_id);
                Ok(json!({ "timers": timers }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown timer method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl GenerationParticipant for LazyTimerService {
    fn on_rollback_sync(&self, staged_generation: u64) {
        self.cancel_generation(staged_generation);
    }

    async fn on_quiesce(
        &self,
        outgoing_generation: u64,
        _grace: Duration,
    ) -> Option<ParticipantState> {
        self.cancel_generation(outgoing_generation);
        None
    }
}
