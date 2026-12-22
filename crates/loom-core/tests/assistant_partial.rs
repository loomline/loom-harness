use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Hook, HookEvent,
    LoomError, MediaKind, MediaSource, Message, ModelEvent, Role, StopReason,
};
use loom_testing::ScriptedProvider;

struct FailModelCallEndHook;

#[async_trait]
impl Hook for FailModelCallEndHook {
    async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
        if matches!(event, HookEvent::ModelCallEnd { .. }) {
            return Err(LoomError::new(ErrorKind::Internal, "model end hook failed"));
        }
        Ok(())
    }
}

fn deep_object(depth: usize) -> Value {
    let mut value = json!({"leaf": true});
    for _ in 0..depth {
        value = json!({"n": value});
    }
    value
}

#[test]
fn interrupted_assistant_message_preserves_all_blocks_and_structured_arguments() {
    let arguments = deep_object(160);
    let mut original = Message::assistant(vec![
        ContentBlock::Text { text: "hi".into() },
        ContentBlock::ToolCall {
            id: "c1".into(),
            name: "t".into(),
            arguments: arguments.clone(),
            arguments_error: None,
        },
        ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".into(),
            source: MediaSource::Url {
                url: "https://example.test/pic.png".into(),
            },
            name: Some("pic".into()),
        },
        ContentBlock::Hint {
            hint: "hint".into(),
        },
        ContentBlock::Custom {
            kind: "custom_kind".into(),
            data: json!({"x": 1}),
        },
    ]);
    original.provider = Some("prov".into());
    original.model = Some("model-x".into());
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        original.clone(),
    )]]));
    let agent = Agent::builder(provider, "m")
        .hook(Arc::new(FailModelCallEndHook))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    let end = events
        .iter()
        .rev()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("assistant message end event");
    assert_eq!(end.stop_reason, Some(StopReason::Error));
    assert_eq!(end.content, original.content);
    assert_eq!(end.provider, original.provider);
    assert_eq!(end.model, original.model);
}

#[test]
fn huge_block_index_delta_does_not_panic_or_allocate() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: usize::MAX,
            delta: "bogus".into(),
        },
        ModelEvent::Message(Message::assistant_text("ok")),
    ]]));
    let agent = Agent::builder(provider, "m").build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let end = events
        .iter()
        .rev()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("assistant message end event");
    assert_eq!(end.content, vec![ContentBlock::text("ok")]);
}
