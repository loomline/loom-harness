use super::*;
use std::sync::Mutex;

use async_trait::async_trait;
use loom_core::{AgentEndReason, LoomError, PermissionBroker};
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind,
    subagent_notification_message,
};

use crate::backend::{SessionBackend, SteerSink, WakeInput};

struct WakeBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    wake_inputs: Vec<WakeInput>,
}

#[async_trait]
impl SessionBackend for WakeBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        None
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        unimplemented!("steering handle is installed by the active turn test")
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        std::mem::take(&mut self.wake_inputs)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        unreachable!("this test only exercises steering an active turn")
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

struct RecordingSteer(Arc<Mutex<Vec<AgentInput>>>);

impl SteerSink for RecordingSteer {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.lock().unwrap().push(input);
        true
    }
}

#[tokio::test]
async fn active_steerable_turn_receives_wake_input_as_steer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let (outbound, mut rx) = mpsc::channel(8);
    let shared = Arc::new(RuntimeShared::new(
        "wake-test".to_string(),
        store.clone(),
        outbound,
        8,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: tokio::sync::Mutex::new(Box::new(WakeBackend {
            session_id: "wake-test".to_string(),
            store,
            wake_inputs: vec![WakeInput::new(AgentInput::text("wake steer"))],
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    let steers = Arc::new(Mutex::new(Vec::new()));
    {
        let mut state = shared.state.lock().await;
        let mut active = ActiveTurnState::new("turn-1".to_string(), false);
        active.steer = Some(Box::new(RecordingSteer(steers.clone())));
        state.set_active_turn(active);
    }

    handle_wake_signal(&runtime).await;

    let steered = steers.lock().unwrap().clone();
    assert_eq!(steered.len(), 1);
    assert!(format!("{:?}", steered[0]).contains("wake steer"));
    assert!(
        rx.try_recv().is_err(),
        "wake steer must wait for Translator emission instead of emitting eagerly"
    );
    let state = shared.state.lock().await;
    assert!(state.pending_user_messages.is_empty());
    assert_eq!(state.active_turn().expect("active turn").turn_id, "turn-1");
    assert!(state.follow_ups.is_empty());
}

#[tokio::test]
async fn entry_backed_wake_steer_skips_synthetic_user_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().expect("session").id;
    let framed =
        subagent_notification_message(SubagentNotificationKind::Completed, "child-1", None, "done");
    store
        .append(
            &session_id,
            EntryKind::SubagentNotification {
                child_session_id: "child-1".to_string(),
                kind: SubagentNotificationKind::Completed,
                text: "done".to_string(),
                definition: None,
                tool_use_id: None,
                usage: None,
            },
        )
        .expect("append notification");
    let (outbound, mut rx) = mpsc::channel(8);
    let shared = Arc::new(RuntimeShared::new(
        session_id.clone(),
        store.clone(),
        outbound,
        8,
    ));
    let inspect = store.clone();
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: tokio::sync::Mutex::new(Box::new(WakeBackend {
            session_id: session_id.clone(),
            store,
            wake_inputs: vec![WakeInput::entry_backed(AgentInput::text(framed))],
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    let steers = Arc::new(Mutex::new(Vec::new()));
    {
        let mut state = shared.state.lock().await;
        let mut active = ActiveTurnState::new("turn-1".to_string(), false);
        active.steer = Some(Box::new(RecordingSteer(steers.clone())));
        state.set_active_turn(active);
    }

    handle_wake_signal(&runtime).await;

    let steered = steers.lock().unwrap().clone();
    assert_eq!(steered.len(), 1);
    assert!(format!("{:?}", steered[0]).contains("[subagent notification: completed]"));
    assert!(
        rx.try_recv().is_err(),
        "entry-backed steer must not emit user message events"
    );
    let state = shared.state.lock().await;
    assert!(
        state.pending_user_messages.is_empty(),
        "entry-backed steer must not add a pending synthetic message"
    );
    let stored = inspect.load(&session_id).expect("load session");
    assert!(
        stored
            .entries
            .iter()
            .all(|entry| !matches!(entry.kind, EntryKind::Message { .. })),
        "entry-backed steer must not persist a synthetic user message"
    );
}

#[tokio::test]
async fn unreserved_wake_input_is_not_promoted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let (outbound, mut rx) = mpsc::channel(8);
    let shared = Arc::new(RuntimeShared::new(
        "wake-test".to_string(),
        store.clone(),
        outbound,
        8,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: tokio::sync::Mutex::new(Box::new(WakeBackend {
            session_id: "wake-test".to_string(),
            store,
            wake_inputs: vec![
                WakeInput::new(AgentInput::text("unreserved wake")).with_reserved_slot(false),
            ],
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    let steers = Arc::new(Mutex::new(Vec::new()));
    {
        let mut state = shared.state.lock().await;
        let mut active = ActiveTurnState::new("turn-1".to_string(), false);
        active.steer = Some(Box::new(RecordingSteer(steers.clone())));
        state.set_active_turn(active);
    }

    handle_wake_signal(&runtime).await;

    assert!(steers.lock().unwrap().is_empty());
    assert!(rx.try_recv().is_err());
    let state = shared.state.lock().await;
    assert!(state.follow_ups.is_empty());
}
