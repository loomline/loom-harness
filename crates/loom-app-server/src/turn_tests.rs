use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
    PermissionBroker, Role,
};
use loom_protocol::SessionEvent;
use loom_session::{FileSessionStore, SessionStore};
use tokio::sync::mpsc;

use super::*;
use crate::backend::{SessionBackend, SteerSink, WakeInput};
use crate::server::Outbound;

struct RecordingSteer(Arc<Mutex<Vec<AgentInput>>>);

impl SteerSink for RecordingSteer {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.lock().unwrap().push(input);
        true
    }
}

struct WakeThenDeliverBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    wake_inputs: Vec<WakeInput>,
    steered: Arc<Mutex<Vec<AgentInput>>>,
}

#[async_trait]
impl SessionBackend for WakeThenDeliverBackend {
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
        Box::new(RecordingSteer(self.steered.clone()))
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        std::mem::take(&mut self.wake_inputs)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let initial_msg = input.to_user_message();
        on_event(&AgentEvent::TurnStart { turn: 1 });
        on_event(&AgentEvent::MessageStart {
            message: initial_msg.clone(),
        });
        on_event(&AgentEvent::MessageEnd {
            message: initial_msg,
        });
        on_event(&AgentEvent::TurnEnd { turn: 1 });
        on_event(&AgentEvent::TurnStart { turn: 2 });
        let delivered = self.steered.lock().unwrap().clone();
        for steer in delivered {
            let msg: Message = steer.to_user_message();
            on_event(&AgentEvent::MessageStart {
                message: msg.clone(),
            });
            on_event(&AgentEvent::MessageEnd { message: msg });
        }
        on_event(&AgentEvent::TurnEnd { turn: 2 });
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[tokio::test]
async fn wake_steer_emits_single_user_message_end_through_run_turn_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let (outbound, mut rx) = mpsc::channel(32);
    let shared = Arc::new(RuntimeShared::new(
        "wake-dedup".to_string(),
        store.clone(),
        outbound,
        32,
    ));
    let steered = Arc::new(Mutex::new(Vec::new()));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: tokio::sync::Mutex::new(Box::new(WakeThenDeliverBackend {
            session_id: "wake-dedup".to_string(),
            store,
            wake_inputs: vec![WakeInput::new(AgentInput::text("wake steer once"))],
            steered: steered.clone(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    {
        let mut state = shared.state.lock().await;
        let mut active = ActiveTurnState::new("turn-1".to_string(), false);
        active.steer = Some(Box::new(RecordingSteer(steered.clone())));
        state.set_active_turn(active);
    }

    handle_wake_signal(&runtime).await;
    assert_eq!(steered.lock().unwrap().len(), 1);

    let (_pause_tx, pause_rx) = mpsc::unbounded_channel();
    run_turn_task(
        runtime,
        "turn-1".to_string(),
        TurnExecution::Prompt(AgentInput::text("initial")),
        CancellationToken::new(),
        Arc::new(AtomicUsize::new(0)),
        pause_rx,
    )
    .await;

    let mut user_message_ends = 0usize;
    while let Ok(Outbound::Notification(notification)) = rx.try_recv() {
        let Some(params) = notification.params else {
            continue;
        };
        let event_params: loom_protocol::SessionEventParams =
            serde_json::from_value(params).expect("SessionEventParams");
        if matches!(
            event_params.event,
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User
        ) {
            user_message_ends += 1;
        }
    }
    assert_eq!(
        user_message_ends, 2,
        "initial prompt + wake steer must each emit one user MessageEnd via Translator"
    );
}
