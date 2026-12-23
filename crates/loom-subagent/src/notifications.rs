//! Session-layer notification delivery and child event forwarding.
//!
//! One helper appends a schema v2 `SubagentNotification` entry to the parent
//! session log and then steers, queues, or wakes the live parent through a
//! host-supplied dispatcher or the fallback wake queue. Child session events
//! are forwarded with the child session id without creating a second runtime.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::json;

use loom_artifacts::BlobStore;
use loom_core::{AgentEvent, AgentInput, LoomError, Message};
use loom_session::{
    EntryKind, SessionStore, SubagentNotificationKind, subagent_notification_message,
};

use crate::budget::{
    DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, ReturnBudget, bound_child_notification,
    bound_subagent_payload_sync, notification_frame_overhead, session_notification_kind,
};
use crate::contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, SubAgentEvent,
};
use crate::runtime::SubAgentEventSink;

pub const MAX_STATUS_TEXT_CHARS: usize = 2000;

/// Cap on consecutive notification-triggered wake turns when the rollout
/// budget is advisory, so a budget that never fails can still not wake the
/// parent forever.
pub const ADVISORY_WAKE_TURN_LIMIT: u32 = 8;

/// Host-neutral counterpart of the app-server wake input. Hosts map this into
/// their backend wake type when draining [`SubagentNotifications`].
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationWakeInput {
    /// The framed user input to steer, queue, or run as a wake turn.
    pub input: AgentInput,
    /// True when the input is already backed by a persisted session entry.
    pub entry_backed: bool,
    /// True when the advisory wake slot was reserved for this input.
    pub reserved_slot: bool,
    /// True when the input must join the runtime queue instead of steering.
    pub queue_only: bool,
}

impl NotificationWakeInput {
    pub fn new(input: AgentInput) -> Self {
        Self {
            input,
            entry_backed: false,
            reserved_slot: true,
            queue_only: false,
        }
    }

    pub fn entry_backed(input: AgentInput) -> Self {
        Self {
            input,
            entry_backed: true,
            reserved_slot: true,
            queue_only: false,
        }
    }

    pub fn with_reserved_slot(mut self, reserved_slot: bool) -> Self {
        self.reserved_slot = reserved_slot;
        self
    }

    pub fn queue_only(mut self) -> Self {
        self.queue_only = true;
        self
    }
}

/// How a delivered notification reached (or failed to reach) the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDelivery {
    /// Entry appended for a non-owner parent session.
    Persisted,
    /// Entry appended but the advisory wake cap was reached.
    Capped,
    /// Dispatcher steered the input into an active parent turn.
    Steered,
    /// Dispatcher or fallback wake queue accepted the input for a later turn.
    Queued,
    /// Dispatcher or fallback waker woke an idle parent turn.
    Woke,
}

/// Host-supplied parent delivery hook. When installed it receives the owner
/// parent session id and framed input after the entry is appended and decides
/// whether to steer, queue, or wake.
pub type ParentNotificationDispatcher =
    Arc<dyn Fn(&str, AgentInput) -> Result<NotificationDelivery, LoomError> + Send + Sync>;

/// Runs a child-event persistence and forwarding critical section while holding
/// the host's serializer lock. Mirrors the app-server child-event serializer.
pub trait ChildEventSerializer: Send + Sync {
    /// Invokes `run` exactly once while holding the serializer lock.
    fn serialize(&self, run: &mut dyn FnMut());
}

/// Sink receiving `(child_session_id, event)` for live child runs.
pub type ChildEventSink = Arc<dyn Fn(String, AgentEvent) + Send + Sync>;

/// Generic child event forwarding seam shared by host notification helpers.
#[derive(Clone, Default)]
pub struct ChildEventForwarder {
    sink: Arc<StdMutex<Option<ChildEventSink>>>,
    serializer: Arc<StdMutex<Option<Arc<dyn ChildEventSerializer>>>>,
}

impl ChildEventForwarder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_sink(&self, sink: ChildEventSink) {
        *self.sink.lock().unwrap_or_else(|error| error.into_inner()) = Some(sink);
    }

    pub fn set_serializer(&self, serializer: Arc<dyn ChildEventSerializer>) {
        *self
            .serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(serializer);
    }

    /// Run `run` under the installed serializer, if any, exactly once.
    pub fn serialize<T>(&self, run: impl FnOnce() -> T) -> T {
        let serializer = self
            .serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match serializer {
            Some(serializer) => {
                let mut run = Some(run);
                let mut result: Option<T> = None;
                serializer.serialize(&mut || {
                    if result.is_none()
                        && let Some(run) = run.take()
                    {
                        result = Some(run());
                    }
                });
                result.expect("child event serializer must invoke the callback")
            }
            None => run(),
        }
    }

    /// Forward one child run event with its child session id.
    pub fn emit(&self, child_session_id: &str, event: &AgentEvent) {
        let sink = self
            .sink
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(child_session_id.to_string(), event.clone());
        }
    }

    /// Persist a child message and forward its event inside one serializer
    /// critical section. A persistence failure emits nothing.
    pub fn persist_and_forward(
        &self,
        child_session_id: &str,
        event: &AgentEvent,
        persist: impl FnOnce() -> Result<(), LoomError>,
    ) -> Result<(), LoomError> {
        self.serialize(|| {
            persist()?;
            self.emit(child_session_id, event);
            Ok(())
        })
    }
}

type WakerSlot = Arc<StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

#[derive(Default)]
struct WakeQueue {
    inputs: Vec<AgentInput>,
    /// Inputs whose wake slot is still waiting for their wake turn to start.
    reserved: Vec<AgentInput>,
}

/// Shared handle that appends subagent notifications to a parent session log
/// and delivers them to the live parent session.
#[derive(Clone)]
pub struct SubagentNotifications {
    store: Arc<StdMutex<Arc<dyn SessionStore>>>,
    wake: Arc<StdMutex<WakeQueue>>,
    waker: WakerSlot,
    /// Session id of the live runtime that owns this wake channel. Only
    /// notifications addressed to this session are delivered beyond the log.
    owner: Arc<StdMutex<Option<String>>>,
    /// Advisory-budget wake cap; `None` means no cap.
    wake_turn_limit: Arc<StdMutex<Option<u32>>>,
    consecutive_wake_turns: Arc<AtomicU32>,
    dispatcher: Arc<StdMutex<Option<ParentNotificationDispatcher>>>,
    events: ChildEventForwarder,
    return_budget: Arc<StdMutex<ReturnBudget>>,
}

impl SubagentNotifications {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store: Arc::new(StdMutex::new(store)),
            wake: Arc::new(StdMutex::new(WakeQueue::default())),
            waker: Arc::new(StdMutex::new(None)),
            owner: Arc::new(StdMutex::new(None)),
            wake_turn_limit: Arc::new(StdMutex::new(None)),
            consecutive_wake_turns: Arc::new(AtomicU32::new(0)),
            dispatcher: Arc::new(StdMutex::new(None)),
            events: ChildEventForwarder::new(),
            return_budget: Arc::new(StdMutex::new(ReturnBudget::default())),
        }
    }

    /// Replace the backing session store shared by all clones of this handle
    /// (for example to swap in a lease-scoped store once the runtime opens).
    pub fn set_store(&self, store: Arc<dyn SessionStore>) {
        *self.store.lock().unwrap_or_else(|error| error.into_inner()) = store;
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store.lock().unwrap_or_else(|error| error.into_inner()))
    }

    pub fn with_return_budget(self, budget: ReturnBudget) -> Self {
        self.set_return_budget(budget);
        self
    }

    pub fn with_return_budget_chars(self, max_chars: usize) -> Self {
        self.set_return_budget_chars(max_chars);
        self
    }

    pub fn with_blob_store(self, store: Arc<dyn BlobStore>) -> Self {
        self.set_blob_store(Some(store));
        self
    }

    pub fn set_return_budget(&self, budget: ReturnBudget) {
        *self
            .return_budget
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = budget;
    }

    pub fn set_return_budget_chars(&self, max_chars: usize) {
        self.return_budget
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .max_chars = max_chars;
    }

    pub fn set_blob_store(&self, store: Option<Arc<dyn BlobStore>>) {
        self.return_budget
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .blob_store = store;
    }

    pub fn return_budget(&self) -> ReturnBudget {
        self.return_budget
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Install the sink that receives every AgentEvent emitted by a child run,
    /// paired with the child session id.
    pub fn set_child_event_sink(&self, sink: ChildEventSink) {
        self.events.set_sink(sink);
    }

    /// Install the host serializer that runs child message persistence plus
    /// event emission atomically with history snapshots.
    pub fn set_child_event_serializer(&self, serializer: Arc<dyn ChildEventSerializer>) {
        self.events.set_serializer(serializer);
    }

    pub fn serialize_child_event<T>(&self, run: impl FnOnce() -> T) -> T {
        self.events.serialize(run)
    }

    pub fn emit_child_event(&self, child_session_id: &str, event: &AgentEvent) {
        self.events.emit(child_session_id, event);
    }

    pub fn persist_and_forward_child_event(
        &self,
        child_session_id: &str,
        event: &AgentEvent,
        persist: impl FnOnce() -> Result<(), LoomError>,
    ) -> Result<(), LoomError> {
        self.events
            .persist_and_forward(child_session_id, event, persist)
    }

    pub fn child_events(&self) -> ChildEventForwarder {
        self.events.clone()
    }

    pub fn set_wake_turn_limit(&self, limit: Option<u32>) {
        *self
            .wake_turn_limit
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = limit;
    }

    /// Install a host dispatcher that receives owner-bound notifications and
    /// decides how to steer, queue, or wake the parent.
    pub fn set_dispatcher(&self, dispatcher: Option<ParentNotificationDispatcher>) {
        *self
            .dispatcher
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = dispatcher;
    }

    /// Record a notification-triggered wake turn.
    pub fn note_wake_turn(&self) {
        let _ = self.consecutive_wake_turns.fetch_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |count| Some(count.saturating_add(1)),
        );
    }

    /// Reset the consecutive wake-turn counter and any unclaimed reservations
    /// on a normal user turn.
    pub fn reset_wake_turns(&self) {
        self.wake
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .reserved
            .clear();
        self.consecutive_wake_turns.store(0, Ordering::Release);
    }

    pub fn consecutive_wake_turns(&self) -> u32 {
        self.consecutive_wake_turns.load(Ordering::Acquire)
    }

    /// Account for a wake turn started with `input`. A queued notification
    /// input already owns its slot from delivery time, so claiming it must not
    /// double-count; direct calls without a queued input still advance the
    /// consecutive wake-turn counter.
    pub fn begin_wake_turn(&self, input: &AgentInput) {
        let reserved = {
            let mut queue = self.wake.lock().unwrap_or_else(|error| error.into_inner());
            queue
                .reserved
                .iter()
                .position(|pending| pending == input)
                .map(|index| queue.reserved.remove(index))
        };
        if reserved.is_none() {
            self.note_wake_turn();
        }
    }

    /// Release the advisory wake reservation for a notification-framed input
    /// that was steered into an active turn and delivered to the model.
    pub fn release_steered(&self, message: &Message) {
        let mut queue = self.wake.lock().unwrap_or_else(|error| error.into_inner());
        let Some(index) = queue
            .reserved
            .iter()
            .position(|pending| pending.to_user_message() == *message)
        else {
            return;
        };
        queue.reserved.remove(index);
        let _ = self.consecutive_wake_turns.fetch_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |count| Some(count.saturating_sub(1)),
        );
    }

    fn wake_cap_reached(&self) -> bool {
        let limit = *self
            .wake_turn_limit
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        limit.is_some_and(|limit| self.consecutive_wake_turns() >= limit)
    }

    /// Bind this channel to the live session id that owns the wake runtime.
    pub fn set_owner(&self, session_id: impl Into<String>) {
        *self.owner.lock().unwrap_or_else(|error| error.into_inner()) = Some(session_id.into());
    }

    /// Append a notification entry to `parent_session_id`, then steer, queue,
    /// or wake the parent through the installed dispatcher or fallback queue.
    pub fn deliver(
        &self,
        parent_session_id: &str,
        kind: SubagentNotificationKind,
        child_session_id: &str,
        definition: Option<&str>,
        text: &str,
    ) -> Result<NotificationDelivery, LoomError> {
        let definition = definition
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let budget = self.return_budget();
        let bounded_text = if budget.max_chars > 0 {
            let overhead =
                notification_frame_overhead(kind, child_session_id, definition.as_deref());
            let body_budget = if budget.max_chars > overhead {
                budget.max_chars - overhead
            } else {
                budget.max_chars
            };
            if text.chars().count() > body_budget {
                let is_error = matches!(kind, SubagentNotificationKind::Failed);
                bound_subagent_payload_sync(
                    text,
                    child_session_id,
                    "subagent_notification",
                    is_error,
                    body_budget,
                    budget.blob_store.as_deref(),
                )
                .text
            } else {
                text.to_string()
            }
        } else {
            text.to_string()
        };
        let framed = subagent_notification_message(
            kind,
            child_session_id,
            definition.as_deref(),
            &bounded_text,
        );
        self.store().append(
            parent_session_id,
            EntryKind::SubagentNotification {
                child_session_id: child_session_id.to_string(),
                kind,
                text: bounded_text,
                definition,
                tool_use_id: None,
                usage: None,
            },
        )?;
        let is_owner = self
            .owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref()
            == Some(parent_session_id);
        if !is_owner {
            return Ok(NotificationDelivery::Persisted);
        }
        let dispatcher = self
            .dispatcher
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(dispatcher) = dispatcher {
            return dispatcher(parent_session_id, AgentInput::text(framed));
        }
        let input = AgentInput::text(framed);
        // Reserve the wake slot under the same lock that pushes the input so a
        // burst of deliveries cannot all pass the cap before the first wake
        // turn starts.
        {
            let mut queue = self.wake.lock().unwrap_or_else(|error| error.into_inner());
            if self.wake_cap_reached() {
                return Ok(NotificationDelivery::Capped);
            }
            let _ = self.consecutive_wake_turns.fetch_update(
                Ordering::AcqRel,
                Ordering::Acquire,
                |count| Some(count.saturating_add(1)),
            );
            queue.inputs.push(input.clone());
            queue.reserved.push(input);
        }
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
        Ok(NotificationDelivery::Queued)
    }

    /// Drain queued wake inputs in delivery order.
    pub fn take_wake_inputs(&self) -> Vec<NotificationWakeInput> {
        let mut guard = self.wake.lock().unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut guard.inputs)
            .into_iter()
            .map(NotificationWakeInput::entry_backed)
            .collect()
    }

    /// Drop queued wake inputs; their notification entries are already in the
    /// session log.
    pub fn clear_wake_inputs(&self) {
        self.wake
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .inputs
            .clear();
    }

    pub fn set_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.waker.lock().unwrap_or_else(|error| error.into_inner()) = waker;
    }

    /// Queued notification wake inputs not yet drained by the runtime.
    pub fn pending_wake_count(&self) -> usize {
        self.wake
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .inputs
            .len()
    }
}

pub fn truncate_status_text(text: &str) -> String {
    if text.chars().count() <= MAX_STATUS_TEXT_CHARS {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(MAX_STATUS_TEXT_CHARS - 3).collect();
    truncated.push_str("...");
    truncated
}

/// Status record sink shared by foreground and background delegations.
pub fn status_event_sink(
    store: Arc<dyn SessionStore>,
    parent_session_id: String,
) -> SubAgentEventSink {
    Arc::new(move |event: SubAgentEvent| {
        let data = match event {
            SubAgentEvent::Started {
                child_session_id, ..
            } => json!({
                "record": "status",
                "child_session_id": child_session_id,
                "status": "running",
            }),
            SubAgentEvent::Completed {
                child_session_id,
                summary,
            } => json!({
                "record": "status",
                "child_session_id": child_session_id,
                "status": "completed",
                "text": truncate_status_text(summary.as_deref().unwrap_or("")),
            }),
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
                json!({
                    "record": "status",
                    "child_session_id": child_session_id,
                    "status": "failed",
                    "error": bounded.text,
                })
            }
            SubAgentEvent::Message { .. } => return,
        };
        let _ = store.append(
            &parent_session_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        );
    })
}

/// Convert runtime child notifications into parent session notification
/// entries and wake inputs.
pub fn notification_sink(
    notifications: SubagentNotifications,
    parent_session_id: String,
) -> ChildNotificationSink {
    Arc::new(move |notification: ChildNotification| {
        let budget = notifications.return_budget();
        let notification = bound_child_notification(notification, &budget);
        let kind = session_notification_kind(notification.kind);
        let text = match (notification.kind, notification.diff_summary.as_deref()) {
            (ChildNotificationKind::Completed | ChildNotificationKind::Failed, Some(diff)) => {
                format!("{}\n\n--- subagent diff ---\n{diff}", notification.text)
            }
            _ => notification.text.clone(),
        };
        let _ = notifications.deliver(
            &parent_session_id,
            kind,
            &notification.child_session_id,
            notification.definition.as_deref(),
            &text,
        );
    })
}
