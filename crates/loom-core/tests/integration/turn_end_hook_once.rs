use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ErrorKind, Hook, HookEvent, LoomError,
    Message, ModelEvent,
};
use loom_testing::ScriptedProvider;

struct FailingTurnEndHook {
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl Hook for FailingTurnEndHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        if matches!(event, HookEvent::TurnEnd { .. }) {
            *self.calls.lock().unwrap() += 1;
            return Err(LoomError::new(ErrorKind::Internal, "turn end hook failed"));
        }
        Ok(())
    }
}

#[test]
fn failing_turn_end_hook_is_not_invoked_twice() {
    let calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .hook(Arc::new(FailingTurnEndHook {
            calls: calls.clone(),
        }))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        *calls.lock().unwrap(),
        1,
        "the TurnEnd hook is attempted once even when it fails"
    );
    // Notify hooks fail open under the unified hook contract.
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}
