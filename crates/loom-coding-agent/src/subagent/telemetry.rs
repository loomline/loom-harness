//! In-memory child telemetry (timestamps, live activity, errors, tool call id)
//! and lifecycle observer notifications for live `SubsessionUpdated` events.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use loom_session::{EntryKind, SessionStore};
use loom_subagent::{
    DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, SubAgentEvent, SubAgentEventSink,
    bound_subagent_payload_sync, truncate_status_text,
};
use serde_json::json;

use super::SubagentHost;

/// Observer invoked with `(parent_session_id, child_session_id)` whenever a
/// child session starts, changes activity, finishes, fails, times out, is
/// interrupted, or is killed.
pub type ChildLifecycleObserver = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Live telemetry captured for one child subsession on its owning host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ChildTelemetry {
    pub(crate) started_at_ms: Option<u64>,
    pub(crate) ended_at_ms: Option<u64>,
    pub(crate) last_activity_at_ms: Option<u64>,
    pub(crate) current_activity: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) tool_use_id: Option<String>,
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Default)]
pub(crate) struct ChildTelemetryStore {
    entries: StdMutex<HashMap<String, ChildTelemetry>>,
}

impl ChildTelemetryStore {
    pub(crate) fn record_started(&self, child_session_id: &str, tool_use_id: Option<String>) {
        let now = now_unix_ms();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(child_session_id.to_string()).or_default();
        if entry.started_at_ms.is_none() {
            entry.started_at_ms = Some(now);
        }
        entry.ended_at_ms = None;
        entry.last_activity_at_ms = Some(now);
        entry.error = None;
        if tool_use_id.is_some() {
            entry.tool_use_id = tool_use_id;
        }
    }

    pub(crate) fn record_activity(&self, child_session_id: &str, activity: Option<String>) {
        let now = now_unix_ms();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(child_session_id.to_string()).or_default();
        entry.last_activity_at_ms = Some(now);
        entry.current_activity = activity;
    }

    pub(crate) fn record_finished(
        &self,
        child_session_id: &str,
        error: Option<String>,
    ) -> (Option<u64>, u64) {
        let now = now_unix_ms();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(child_session_id.to_string()).or_default();
        let started = entry.started_at_ms;
        entry.ended_at_ms = Some(now);
        entry.last_activity_at_ms = Some(now);
        entry.current_activity = None;
        entry.error = error;
        (started, now)
    }

    pub(crate) fn get(&self, child_session_id: &str) -> Option<ChildTelemetry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(child_session_id)
            .cloned()
    }
}

impl SubagentHost {
    /// Installs an observer notified on child lifecycle transitions.
    pub(crate) fn set_child_lifecycle_observer(&self, observer: Option<ChildLifecycleObserver>) {
        *self
            .inner
            .child_lifecycle_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    pub(crate) fn notify_child_lifecycle(&self, parent_session_id: &str, child_session_id: &str) {
        let observer = self
            .inner
            .child_lifecycle_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(observer) = observer {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer(parent_session_id, child_session_id);
            }));
        }
    }

    pub(crate) fn record_child_started(&self, child_session_id: &str, tool_use_id: Option<String>) {
        self.inner
            .child_telemetry
            .record_started(child_session_id, tool_use_id);
    }

    pub(crate) fn record_child_activity(&self, child_session_id: &str, activity: Option<String>) {
        self.inner
            .child_telemetry
            .record_activity(child_session_id, activity);
    }

    pub(crate) fn record_child_finished(
        &self,
        child_session_id: &str,
        error: Option<String>,
    ) -> (Option<u64>, u64) {
        self.inner
            .child_telemetry
            .record_finished(child_session_id, error)
    }

    pub(crate) fn child_telemetry(&self, child_session_id: &str) -> Option<ChildTelemetry> {
        self.inner.child_telemetry.get(child_session_id)
    }
}

/// Persists a `subagent` `"status"` record enriched with timestamps/error,
/// updates in-memory telemetry on `host`, and notifies the lifecycle observer.
pub(crate) fn telemetry_status_event_sink(
    host: SubagentHost,
    store: Arc<dyn SessionStore>,
    parent_session_id: String,
    tool_use_id: Option<String>,
) -> SubAgentEventSink {
    Arc::new(move |event: SubAgentEvent| {
        let (child_id, data, finished) = match event {
            SubAgentEvent::Started {
                child_session_id, ..
            } => {
                host.record_child_started(&child_session_id, tool_use_id.clone());
                let started_at_ms = host
                    .child_telemetry(&child_session_id)
                    .and_then(|t| t.started_at_ms)
                    .unwrap_or_else(now_unix_ms);
                (
                    child_session_id.clone(),
                    json!({
                        "record": "status",
                        "child_session_id": child_session_id,
                        "status": "running",
                        "started_at_ms": started_at_ms,
                    }),
                    false,
                )
            }
            SubAgentEvent::Completed {
                child_session_id,
                summary,
            } => {
                let (started_at_ms, ended_at_ms) =
                    host.record_child_finished(&child_session_id, None);
                let mut payload = json!({
                    "record": "status",
                    "child_session_id": child_session_id,
                    "status": "completed",
                    "text": truncate_status_text(summary.as_deref().unwrap_or("")),
                    "ended_at_ms": ended_at_ms,
                });
                if let Some(started) = started_at_ms {
                    payload["started_at_ms"] = json!(started);
                    payload["duration_ms"] = json!(ended_at_ms.saturating_sub(started));
                }
                (child_session_id, payload, true)
            }
            SubAgentEvent::Failed {
                child_session_id,
                error,
            } => {
                let bounded = bound_subagent_payload_sync(
                    &error,
                    &child_session_id,
                    "subagent_failed",
                    true,
                    DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS,
                    None,
                );
                let (started_at_ms, ended_at_ms) =
                    host.record_child_finished(&child_session_id, Some(bounded.text.clone()));
                let mut payload = json!({
                    "record": "status",
                    "child_session_id": child_session_id,
                    "status": "failed",
                    "error": bounded.text,
                    "ended_at_ms": ended_at_ms,
                });
                if let Some(started) = started_at_ms {
                    payload["started_at_ms"] = json!(started);
                    payload["duration_ms"] = json!(ended_at_ms.saturating_sub(started));
                }
                (child_session_id, payload, true)
            }
            SubAgentEvent::Message { .. } => return,
        };
        if finished {
            host.remove_child_task_waker_if_no_active_tasks(&child_id);
        }
        let _ = store.append(
            &parent_session_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        );
        host.notify_child_lifecycle(&parent_session_id, &child_id);
    })
}
