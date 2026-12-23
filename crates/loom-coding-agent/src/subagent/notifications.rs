//! Coding-agent adapter over generic subagent notification delivery.
//!
//! The shared queue, wake cap, child-event forwarder, and notification sinks
//! live in `loom-subagent`. This adapter keeps the app-server wake input type
//! and serializer trait that the coding session stack installs until that
//! stack converges on `loom-runtime`.

use std::sync::Arc;

use loom_app_server::{ChildEventSerializer, WakeInput};
use loom_core::{AgentEvent, AgentInput, LoomError, Message};
use loom_session::{SessionStore, SubagentNotificationKind};
use loom_subagent::{
    ChildEventSerializer as HostChildEventSerializer, ChildNotificationSink, NotificationWakeInput,
    SubagentNotifications as HostSubagentNotifications,
};

use super::SubagentContext;

pub use loom_subagent::ADVISORY_WAKE_TURN_LIMIT;
pub(crate) use loom_subagent::status_event_sink;

struct AppSerializerBridge(Arc<dyn ChildEventSerializer>);

impl HostChildEventSerializer for AppSerializerBridge {
    fn serialize(&self, run: &mut dyn FnMut()) {
        self.0.serialize(run);
    }
}

/// Shared handle that appends subagent notifications to a parent session log
/// and wakes the live session runtime.
#[derive(Clone)]
pub struct SubagentNotifications {
    inner: HostSubagentNotifications,
}

impl SubagentNotifications {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            inner: HostSubagentNotifications::new(store),
        }
    }

    /// Install the sink that receives every AgentEvent emitted by a child run,
    /// paired with the child session id.
    pub fn set_child_event_sink(&self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.inner.set_child_event_sink(sink);
    }

    /// Install the host serializer that runs child message persistence plus
    /// event emission under the server's child-event lock.
    pub fn set_child_event_serializer(&self, serializer: Arc<dyn ChildEventSerializer>) {
        self.inner
            .set_child_event_serializer(Arc::new(AppSerializerBridge(serializer)));
    }

    /// Run one child event's persistence and forwarding critical section under
    /// the installed serializer, so history snapshots and forwarded-event
    /// cursors stay consistent with persisted child messages.
    pub fn serialize_child_event<T>(&self, run: impl FnOnce() -> T) -> T {
        self.inner.serialize_child_event(run)
    }

    /// Forward one child run event to the installed sink without holding the
    /// slot lock while calling it.
    pub fn emit_child_event(&self, child_session_id: &str, event: &AgentEvent) {
        self.inner.emit_child_event(child_session_id, event);
    }

    pub(crate) fn set_wake_turn_limit(&self, limit: Option<u32>) {
        self.inner.set_wake_turn_limit(limit);
    }

    /// Record a notification-triggered wake turn.
    pub fn note_wake_turn(&self) {
        self.inner.note_wake_turn();
    }

    /// Reset the consecutive wake-turn counter and any unclaimed reservations
    /// on a normal user turn.
    pub fn reset_wake_turns(&self) {
        self.inner.reset_wake_turns();
    }

    pub fn consecutive_wake_turns(&self) -> u32 {
        self.inner.consecutive_wake_turns()
    }

    pub(crate) fn begin_wake_turn(&self, input: &AgentInput) {
        self.inner.begin_wake_turn(input);
    }

    pub(crate) fn release_steered(&self, message: &Message) {
        self.inner.release_steered(message);
    }

    pub(crate) fn set_owner(&self, session_id: impl Into<String>) {
        self.inner.set_owner(session_id);
    }

    pub(crate) fn set_store(&self, store: Arc<dyn SessionStore>) {
        self.inner.set_store(store);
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
        self.inner
            .deliver(parent_session_id, kind, child_session_id, definition, text)
            .map(|_| ())
    }

    /// Drain queued wake inputs in delivery order.
    pub fn take_wake_inputs(&self) -> Vec<WakeInput> {
        self.inner
            .take_wake_inputs()
            .into_iter()
            .map(wake_input_from_host)
            .collect()
    }

    /// Drop queued wake inputs; their notification entries are already in the
    /// session log.
    pub fn clear_wake_inputs(&self) {
        self.inner.clear_wake_inputs();
    }

    pub fn set_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.inner.set_waker(waker);
    }

    /// Queued notification wake inputs not yet drained by the runtime.
    pub fn pending_wake_count(&self) -> usize {
        self.inner.pending_wake_count()
    }

    fn host(&self) -> HostSubagentNotifications {
        self.inner.clone()
    }
}

fn wake_input_from_host(input: NotificationWakeInput) -> WakeInput {
    WakeInput {
        input: input.input,
        entry_backed: input.entry_backed,
        reserved_slot: input.reserved_slot,
        queue_only: input.queue_only,
    }
}

pub(crate) fn notifications_for_context(context: &SubagentContext) -> SubagentNotifications {
    context
        .notifications
        .clone()
        .unwrap_or_else(|| SubagentNotifications::new(context.store.clone()))
}

/// Convert runtime child notifications into parent session notification
/// entries and wake inputs.
pub(crate) fn notification_sink(
    notifications: SubagentNotifications,
    parent_session_id: String,
) -> ChildNotificationSink {
    loom_subagent::notification_sink(notifications.host(), parent_session_id)
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use loom_session::{EntryKind, FileSessionStore, subagent_notification_message};
    use loom_subagent::{ChildNotification, ChildNotificationKind, MAX_STATUS_TEXT_CHARS};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn status_text_truncates_at_char_boundary() {
        let short = "a".repeat(MAX_STATUS_TEXT_CHARS);
        assert_eq!(loom_subagent::truncate_status_text(&short), short);
        let long = format!("{}é", "a".repeat(MAX_STATUS_TEXT_CHARS));
        let truncated = loom_subagent::truncate_status_text(&long);
        assert_eq!(truncated.chars().count(), MAX_STATUS_TEXT_CHARS);
        assert!(truncated.ends_with("..."));
    }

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
        notifications.release_steered(&inputs[1].input.to_user_message());
        assert_eq!(notifications.consecutive_wake_turns(), 0);
        notifications.release_steered(&loom_core::Message::user("unrelated"));
        assert_eq!(notifications.consecutive_wake_turns(), 0);
        // Both reservations were released, so claiming the same input starts a
        // fresh wake turn instead of consuming a stale reservation.
        notifications.begin_wake_turn(&inputs[0].input);
        assert_eq!(notifications.consecutive_wake_turns(), 1);

        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-3",
                None,
                "three",
            )
            .unwrap();
        assert_eq!(notifications.consecutive_wake_turns(), 2);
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

        notifications.begin_wake_turn(&inputs[1].input);
        assert_eq!(
            notifications.consecutive_wake_turns(),
            1,
            "a wake turn claims one remaining identical reservation without double counting"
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
        let inputs = notifications.take_wake_inputs();
        assert_eq!(inputs.len(), 1);
        notifications.reset_wake_turns();
        assert_eq!(notifications.consecutive_wake_turns(), 0);
        notifications.begin_wake_turn(&inputs[0].input);
        assert_eq!(
            notifications.consecutive_wake_turns(),
            1,
            "reset clears unclaimed reservations so a later wake turn is counted"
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
