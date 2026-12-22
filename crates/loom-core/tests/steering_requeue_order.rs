use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Hook, LoomError,
    Message, ModelEvent, PromptSection, Role,
};
use loom_testing::ScriptedProvider;

struct FailOnSecondSystemPrompt {
    calls: AtomicUsize,
}

#[async_trait]
impl Hook for FailOnSecondSystemPrompt {
    async fn on_system_prompt(&self, _sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "system prompt setup failed",
            ));
        }
        Ok(())
    }
}

fn user_texts(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::User => {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some(text)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn aborted_turn_setup_requeues_steering_in_arrival_order() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("turn one"))],
        vec![ModelEvent::Message(Message::assistant_text(
            "second run turn one",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "second run turn two",
        ))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailOnSecondSystemPrompt {
            calls: AtomicUsize::new(0),
        }))
        .build();

    let (run, steer) = agent
        .start(vec![], "start", CancellationToken::new())
        .unwrap();
    assert!(steer.steer("first"));
    assert!(steer.steer("second"));

    let first_run: Vec<AgentEvent> = block_on(run.collect());
    assert_eq!(
        first_run.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        }),
        "turn two setup must abort the first run"
    );
    assert_eq!(provider.requests().len(), 1);
    assert!(!steer.steer("after abort"));
    let undelivered = steer.drain_undelivered();
    assert_eq!(undelivered.len(), 2);

    let (second_run_handle, second_steer) = agent
        .start(vec![], "again", CancellationToken::new())
        .unwrap();
    for input in undelivered {
        assert!(second_steer.steer(input));
    }
    let second_run: Vec<AgentEvent> = block_on(second_run_handle.collect());
    assert_eq!(
        second_run.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 3);

    let steered = user_texts(&second_run);
    assert_eq!(steered, vec!["again", "first", "second"]);
    let mut requests = provider.requests();
    let last_request = requests.pop().unwrap();
    let request_users: Vec<String> = last_request
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(request_users, vec!["again", "first", "second"]);
}
