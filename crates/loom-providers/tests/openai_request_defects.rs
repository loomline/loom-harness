use loom_core::{CancellationToken, ContentBlock, Message, ModelParams, ModelRequest, Role};
use loom_providers::build_openai_chat_request;
use serde_json::json;

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "gpt-4o".into(),
        system: None,
        messages,
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn assistant(blocks: Vec<ContentBlock>) -> Message {
    Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: blocks,
        stop_reason: None,
        usage: None,
    }
}

#[test]
fn thinking_only_assistant_message_is_skipped() {
    let body = build_openai_chat_request(&request(vec![
        Message::user("hi"),
        assistant(vec![ContentBlock::Thinking {
            thinking: "internal".into(),
            signature: None,
        }]),
        Message::user("next"),
    ]))
    .unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .all(|message| message["role"] != "assistant"),
        "thinking-only assistant message must be dropped: {messages:?}"
    );
    assert_eq!(messages.len(), 2);
}

#[test]
fn adjacent_user_text_blocks_are_newline_separated() {
    let body = build_openai_chat_request(&request(vec![Message::new(
        Role::User,
        vec![ContentBlock::text("hello"), ContentBlock::text("world")],
    )]))
    .unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["content"], json!("hello\nworld"));
}

#[test]
fn user_messages_without_renderable_blocks_are_skipped() {
    let custom_only = Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::User,
        content: vec![ContentBlock::Custom {
            kind: "app".into(),
            data: json!({"x": 1}),
        }],
        stop_reason: None,
        usage: None,
    };
    let body = build_openai_chat_request(&request(vec![custom_only, Message::user("")])).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert!(
        messages.is_empty(),
        "unrenderable user messages must not emit empty content: {messages:?}"
    );
}
