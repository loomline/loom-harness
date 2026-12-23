mod session_support;

use std::sync::Arc;

use loom_core::{AgentEndReason, AgentEvent, ContentBlock, ModelEvent, Role};
use loom_runtime::RuntimeHooks;
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, bypass_config};

#[tokio::test]
async fn pre_cancelled_turn_returns_cancelled_without_calling_provider() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("never"),
    )]]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        RuntimeHooks::new(),
    );
    let cancel = loom_core::CancellationToken::new();
    cancel.cancel();
    let mut events = Vec::new();
    let reason = session
        .run_turn("cancelled prompt", cancel, &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert!(provider.requests().is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    )));
    // Because user input is persisted only after `transform_input` and turn 1
    // echoes `MessageEnd`, a pre-cancelled turn that ends before turn 1 starts
    // leaves the session log untouched.
    let projected = session.project().unwrap();
    assert!(projected.is_empty());
}

#[tokio::test]
async fn steering_input_is_delivered_and_persisted() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "first",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "second",
        ))],
    ]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        RuntimeHooks::new(),
    );
    let handle = session.steering_handle();
    let mut steered = false;
    let reason = session
        .run_turn("start", loom_core::CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                handle.steer("steered input");
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(last.content, vec![ContentBlock::text("steered input")]);
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::User, Role::Assistant]
    );
    assert_eq!(
        projected[2].content,
        vec![ContentBlock::text("steered input")]
    );
}
