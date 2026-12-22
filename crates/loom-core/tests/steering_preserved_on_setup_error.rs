use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, Hook, HookEvent, LoomError, Message,
    ModelEvent, Role,
};
use loom_testing::ScriptedProvider;

struct FailFirstTurnEndHook {
    failed: AtomicBool,
}

#[async_trait]
impl Hook for FailFirstTurnEndHook {
    async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
        if matches!(event, HookEvent::TurnEnd { .. }) && !self.failed.swap(true, Ordering::SeqCst) {
            return Err(LoomError::new(
                loom_core::ErrorKind::Internal,
                "turn end hook failed",
            ));
        }
        Ok(())
    }
}

#[test]
fn steering_survives_turn_end_hook_failure_in_drain_undelivered() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("x"))],
        vec![ModelEvent::Message(Message::assistant_text("y"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailFirstTurnEndHook {
            failed: AtomicBool::new(false),
        }))
        .build();

    let (mut run, steer) = agent
        .start(vec![], "start", CancellationToken::new())
        .unwrap();
    loop {
        let event = block_on(run.next()).expect("event before first message end");
        if matches!(
            &event,
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant
        ) {
            assert!(steer.steer("steered input"));
            break;
        }
    }
    let rest: Vec<AgentEvent> = block_on(run.collect());
    assert!(rest.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    )));
    assert!(!steer.steer("after close"));
    let undelivered = steer.drain_undelivered();
    assert_eq!(undelivered.len(), 1);
    assert_eq!(
        undelivered[0].to_user_message(),
        Message::user("steered input")
    );

    let (mut second_run, second_steer) = agent
        .start(vec![], "second", CancellationToken::new())
        .unwrap();
    for input in undelivered {
        assert!(second_steer.steer(input));
    }
    let events: Vec<AgentEvent> = block_on(second_run.by_ref().collect());
    drop(second_run);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 3, "second run must run the steered turn");
    let steered = requests[2]
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .expect("steered user message");
    assert_eq!(steered, &Message::user("steered input"));
}
