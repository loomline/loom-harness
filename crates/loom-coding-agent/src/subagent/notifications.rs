use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use loom_app_server::{ChildEventSerializer, WakeInput};
use loom_core::{AgentEvent, AgentInput, LoomError, Message};
use loom_session::{
    EntryKind, SessionStore, SubagentNotificationKind, subagent_notification_message,
};
use loom_subagent::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, SubAgentEvent,
    SubAgentEventSink,
};
use serde_json::json;

use super::SubagentContext;

pub(crate) const MAX_STATUS_TEXT_CHARS: usize = 2000;

/// Cap on consecutive notification-triggered wake turns when the rollout
/// budget is advisory, so a budget that never fails can still not wake the
/// parent forever.
pub const ADVISORY_WAKE_TURN_LIMIT: u32 = 8;

type WakerSlot = Arc<StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>>;
type ChildEventSink = Arc<dyn Fn(String, AgentEvent) + Send + Sync>;

#[derive(Default)]
struct WakeQueue {
    inputs: Vec<AgentInput>,
    /// Inputs whose wake slot is still waiting for their wake turn to start.
    /// A reserved input was counted when queued; starting its wake turn must
    /// not increment the consecutive wake-turn counter again.
    reserved: Vec<AgentInput>,
}

/// Shared handle that appends subagent notifications to a parent session log
/// and wakes the live session runtime.
#[derive(Clone)]
pub struct SubagentNotifications {
    store: Arc<dyn SessionStore>,
    wake: Arc<StdMutex<WakeQueue>>,
    waker: WakerSlot,
    /// Session id of the live runtime that owns this wake channel. Only
    /// notifications addressed to this session wake it; nested children whose
    /// parent is an intermediate child session append to that session log
    /// without waking the root runtime with an unprojected input.
    owner: Arc<StdMutex<Option<String>>>,
    /// Advisory-budget wake cap; `None` means no cap.
    wake_turn_limit: Arc<StdMutex<Option<u32>>>,
    consecutive_wake_turns: Arc<AtomicU32>,
    /// Sink receiving `(child_session_id, event)` for live child runs; hosts
    /// such as the app-server install it to stream child transcripts.
    child_event_sink: Arc<StdMutex<Option<ChildEventSink>>>,
    /// Optional host serializer that runs child message persistence and event
    /// emission atomically with `session/history` snapshots.
    child_event_serializer: Arc<StdMutex<Option<Arc<dyn ChildEventSerializer>>>>,
}

impl SubagentNotifications {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store,
            wake: Arc::new(StdMutex::new(WakeQueue::default())),
            waker: Arc::new(StdMutex::new(None)),
            owner: Arc::new(StdMutex::new(None)),
            wake_turn_limit: Arc::new(StdMutex::new(None)),
            consecutive_wake_turns: Arc::new(AtomicU32::new(0)),
            child_event_sink: Arc::new(StdMutex::new(None)),
            child_event_serializer: Arc::new(StdMutex::new(None)),
        }
    }

    /// Install the sink that receives every AgentEvent emitted by a child run,
    /// paired with the child session id.
    pub fn set_child_event_sink(&self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        *self
            .child_event_sink
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(sink);
    }

    /// Install the host serializer that runs child message persistence plus
    /// event emission under the server's child-event lock.
    pub fn set_child_event_serializer(&self, serializer: Arc<dyn ChildEventSerializer>) {
        *self
            .child_event_serializer
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(serializer);
    }

    /// Run one child event's persistence and forwarding critical section under
    /// the installed serializer, so history snapshots and forwarded-event
    /// cursors stay consistent with persisted child messages.
    pub fn serialize_child_event<T>(&self, run: impl FnOnce() -> T) -> T {
        let serializer = self
            .child_event_serializer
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

    /// Forward one child run event to the installed sink without holding the
    /// slot lock while calling it.
    pub fn emit_child_event(&self, child_session_id: &str, event: &AgentEvent) {
        let sink = self
            .child_event_sink
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(child_session_id.to_string(), event.clone());
        }
    }

    pub(crate) fn set_wake_turn_limit(&self, limit: Option<u32>) {
        *self
            .wake_turn_limit
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = limit;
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
    pub(crate) fn begin_wake_turn(&self, input: &AgentInput) {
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
    /// Steered inputs are not wake turns: they must not permanently consume
    /// the consecutive wake-turn cap, and their exact reservation must be
    /// removed so a later wake turn with identical text cannot claim it.
    pub(crate) fn release_steered(&self, message: &Message) {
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
    pub(crate) fn set_owner(&self, session_id: impl Into<String>) {
        *self.owner.lock().unwrap_or_else(|error| error.into_inner()) = Some(session_id.into());
    }

    /// Append a notification entry to `parent_session_id`, queue its framed
    /// user-role form as a wake input, then invoke the installed waker without
    /// holding any lock.
    pub fn deliver(
        &self,
        parent_session_id: &str,
        kind: SubagentNotificationKind,
        child_session_id: &str,
        definition: Option<&str>,
        text: &str,
    ) -> Result<(), LoomError> {
        let definition = definition
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let framed =
            subagent_notification_message(kind, child_session_id, definition.as_deref(), text);
        self.store.append(
            parent_session_id,
            EntryKind::SubagentNotification {
                child_session_id: child_session_id.to_string(),
                kind,
                text: text.to_string(),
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
            return Ok(());
        }
        let input = AgentInput::text(framed);
        // Reserve the wake slot under the same lock that pushes the input so a
        // burst of deliveries cannot all pass the cap before the first wake
        // turn starts.
        {
            let mut queue = self.wake.lock().unwrap_or_else(|error| error.into_inner());
            if self.wake_cap_reached() {
                return Ok(());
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
        Ok(())
    }

    /// Drain queued wake inputs in delivery order.
    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        let mut guard = self.wake.lock().unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut guard.inputs)
            .into_iter()
            .map(WakeInput::entry_backed)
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

pub(crate) fn notifications_for_context(context: &SubagentContext) -> SubagentNotifications {
    context
        .notifications
        .clone()
        .unwrap_or_else(|| SubagentNotifications::new(context.store.clone()))
}

pub(crate) fn truncate_status_text(text: &str) -> String {
    if text.chars().count() <= MAX_STATUS_TEXT_CHARS {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(MAX_STATUS_TEXT_CHARS - 3).collect();
    truncated.push_str("...");
    truncated
}

/// Status record sink shared by foreground and background delegations.
pub(crate) fn status_event_sink(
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
            } => json!({
                "record": "status",
                "child_session_id": child_session_id,
                "status": "failed",
                "error": error,
            }),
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
pub(crate) fn notification_sink(
    notifications: SubagentNotifications,
    parent_session_id: String,
) -> ChildNotificationSink {
    Arc::new(move |notification: ChildNotification| {
        let kind = match notification.kind {
            ChildNotificationKind::Completed => SubagentNotificationKind::Completed,
            ChildNotificationKind::Failed => SubagentNotificationKind::Failed,
            ChildNotificationKind::Stopped => SubagentNotificationKind::Stopped,
            ChildNotificationKind::Message => SubagentNotificationKind::Message,
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_truncates_at_char_boundary() {
        let short = "a".repeat(MAX_STATUS_TEXT_CHARS);
        assert_eq!(truncate_status_text(&short), short);
        let long = format!("{}é", "a".repeat(MAX_STATUS_TEXT_CHARS));
        let truncated = truncate_status_text(&long);
        assert_eq!(truncated.chars().count(), MAX_STATUS_TEXT_CHARS);
        assert!(truncated.ends_with("..."));
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use loom_session::FileSessionStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn notification_for_another_session_appends_without_waking() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let notifications = SubagentNotifications::new(store.clone());
        notifications.set_owner("root");
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        notifications.set_waker(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));

        let root = store.create().unwrap().id;
        let nested = store.create().unwrap().id;
        notifications.set_owner(root.clone());
        notifications
            .deliver(
                &nested,
                SubagentNotificationKind::Message,
                "child",
                None,
                "hi",
            )
            .unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        assert!(notifications.take_wake_inputs().is_empty());
        let nested_session = store.load(&nested).unwrap();
        assert!(
            nested_session
                .entries
                .iter()
                .any(|entry| matches!(&entry.kind, EntryKind::SubagentNotification { .. }))
        );

        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child",
                None,
                "done",
            )
            .unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(notifications.take_wake_inputs().len(), 1);
    }

    #[test]
    fn steered_notification_releases_reservation_and_counter() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let root = store.create().unwrap().id;
        let notifications = SubagentNotifications::new(store);
        notifications.set_owner(root.clone());
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        notifications.set_waker(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));

        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-1",
                None,
                "one",
            )
            .unwrap();
        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-2",
                None,
                "two",
            )
            .unwrap();
        assert_eq!(notifications.consecutive_wake_turns(), 2);
        let inputs = notifications.take_wake_inputs();
        assert_eq!(inputs.len(), 2);

        notifications.release_steered(&inputs[0].input.to_user_message());
        assert_eq!(notifications.consecutive_wake_turns(), 1);
        assert_eq!(
            notifications
                .wake
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .reserved
                .len(),
            1
        );
        notifications.release_steered(&inputs[1].input.to_user_message());
        assert_eq!(notifications.consecutive_wake_turns(), 0);
        assert!(
            notifications
                .wake
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .reserved
                .is_empty()
        );
        notifications.release_steered(&loom_core::Message::user("unrelated"));
        assert_eq!(notifications.consecutive_wake_turns(), 0);

        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-3",
                None,
                "three",
            )
            .unwrap();
        assert_eq!(notifications.consecutive_wake_turns(), 1);
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn identical_reservations_release_one_slot_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let root = store.create().unwrap().id;
        let notifications = SubagentNotifications::new(store);
        notifications.set_owner(root.clone());
        for _ in 0..2 {
            notifications
                .deliver(
                    &root,
                    SubagentNotificationKind::Completed,
                    "child-1",
                    None,
                    "same",
                )
                .unwrap();
        }
        assert_eq!(notifications.consecutive_wake_turns(), 2);
        let inputs = notifications.take_wake_inputs();
        assert_eq!(inputs.len(), 2);
        let message = inputs[0].input.to_user_message();
        notifications.release_steered(&message);
        assert_eq!(notifications.consecutive_wake_turns(), 1);
        assert_eq!(
            notifications
                .wake
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .reserved
                .len(),
            1
        );

        notifications.begin_wake_turn(&inputs[1].input);
        assert_eq!(
            notifications.consecutive_wake_turns(),
            1,
            "a wake turn claims one remaining identical reservation without double counting"
        );
        assert!(
            notifications
                .wake
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .reserved
                .is_empty()
        );
        notifications.begin_wake_turn(&inputs[1].input);
        assert_eq!(
            notifications.consecutive_wake_turns(),
            2,
            "a wake turn without a reservation is counted as a new consecutive wake turn"
        );
    }

    #[test]
    fn reset_wake_turns_clears_counter_and_reservations() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let root = store.create().unwrap().id;
        let notifications = SubagentNotifications::new(store);
        notifications.set_owner(root.clone());
        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-1",
                None,
                "one",
            )
            .unwrap();
        assert_eq!(notifications.take_wake_inputs().len(), 1);
        notifications.reset_wake_turns();
        assert_eq!(notifications.consecutive_wake_turns(), 0);
        assert!(
            notifications
                .wake
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .reserved
                .is_empty()
        );
    }

    #[test]
    fn deliver_queues_canonical_notification_frame() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let root = store.create().unwrap().id;
        let notifications = SubagentNotifications::new(store.clone());
        notifications.set_owner(root.clone());
        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                " child-1 ",
                Some(" reviewer "),
                "definition: body\nchild: body",
            )
            .unwrap();
        let inputs = notifications.take_wake_inputs();
        assert_eq!(inputs.len(), 1);
        let expected = subagent_notification_message(
            SubagentNotificationKind::Completed,
            " child-1 ",
            Some(" reviewer "),
            "definition: body\nchild: body",
        );
        assert_eq!(
            expected,
            "[subagent notification: completed]\nchild: child-1\ndefinition: reviewer\n\ndefinition: body\nchild: body"
        );
        assert_eq!(
            inputs[0].input.to_user_message(),
            loom_core::Message::user(&expected)
        );
        assert_eq!(
            store.load(&root).unwrap().project().unwrap(),
            vec![loom_core::Message::user(&expected)]
        );
    }

    #[test]
    fn failed_notification_includes_finalizer_diff_summary() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let root = store.create().unwrap().id;
        let sink = notification_sink(SubagentNotifications::new(store.clone()), root.clone());
        sink(ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Failed,
            text: "child failed".to_string(),
            definition: None,
            diff_summary: Some("new.txt | 1 +".to_string()),
        });
        let session = store.load(&root).unwrap();
        let text = session
            .entries
            .iter()
            .find_map(|entry| match &entry.kind {
                EntryKind::SubagentNotification { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("failed notification entry");
        assert!(text.contains("child failed"), "{text}");
        assert!(text.contains("--- subagent diff ---"), "{text}");
        assert!(text.contains("new.txt | 1 +"), "{text}");
    }
}
