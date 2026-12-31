use loom_core::{CancellationToken, ContentBlock, Message, ModelParams, ModelRequest, ToolChoice};
use loom_providers::{
    build_anthropic_messages_request, build_openai_chat_request, build_openai_responses_request,
};
use serde_json::{Value, json};

fn conversation(
    provider: Option<&str>,
    model: Option<&str>,
    thinking: Option<(&str, Option<&str>)>,
) -> ModelRequest {
    let mut assistant = Message::assistant(vec![
        ContentBlock::text("visible answer"),
        ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
    ]);
    if let Some((text, signature)) = thinking {
        let mut blocks = vec![ContentBlock::Thinking {
            thinking: text.into(),
            signature: signature.map(str::to_string),
        }];
        blocks.extend(assistant.content);
        assistant.content = blocks;
    }
    if let (Some(provider), Some(model)) = (provider, model) {
        assistant = assistant.with_source(provider, model);
    }
    ModelRequest {
        model: "claude-sonnet-4-5".into(),
        system: None,
        messages: vec![
            Message::user("question"),
            assistant,
            Message::tool_results(vec![ContentBlock::tool_result(
                "call_1",
                Some("read".into()),
                vec![ContentBlock::text("contents")],
                false,
            )]),
        ],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn anthropic_same_and_foreign() -> (Value, Value) {
    let same = build_anthropic_messages_request(&conversation(
        Some("anthropic"),
        Some("claude-sonnet-4-5"),
        Some(("signed thought", Some("sig_123"))),
    ))
    .unwrap();
    let foreign = build_anthropic_messages_request(&conversation(
        Some("openai"),
        Some("gpt-4o"),
        Some(("signed thought", Some("sig_123"))),
    ))
    .unwrap();
    (same, foreign)
}

#[test]
fn anthropic_keeps_same_source_thinking_and_drops_foreign_thinking() {
    let (same, foreign) = anthropic_same_and_foreign();
    let same_assistant = &same["messages"][1]["content"];
    assert!(
        same_assistant
            .as_array()
            .unwrap()
            .iter()
            .any(|block| block["type"] == "thinking" && block["signature"] == "sig_123")
    );

    let foreign_assistant = &foreign["messages"][1]["content"];
    let blocks = foreign_assistant.as_array().unwrap();
    assert!(
        blocks
            .iter()
            .all(|block| block["type"] != "thinking" && block.get("signature").is_none())
    );
    assert!(blocks.iter().any(|block| block["type"] == "text"));
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "tool_use" && block["name"] == "read")
    );
    assert!(!foreign.to_string().contains("sig_123"));
    assert!(!foreign.to_string().contains("signed thought"));
}

#[test]
fn anthropic_legacy_message_without_source_keeps_thinking() {
    let legacy = build_anthropic_messages_request(&conversation(
        None,
        None,
        Some(("legacy thought", Some("sig_legacy"))),
    ))
    .unwrap();
    let blocks = legacy["messages"][1]["content"].as_array().unwrap();
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "thinking" && block["signature"] == "sig_legacy")
    );
}

#[test]
fn openai_and_responses_keep_same_source_behavior_and_drop_foreign_thinking() {
    let request_with = |provider: Option<&str>, model: Option<&str>, request_model: &str| {
        let mut request =
            conversation(provider, model, Some(("thought text", Some("sig_foreign"))));
        request.model = request_model.into();
        request
    };

    let chat_same =
        build_openai_chat_request(&request_with(Some("openai"), Some("gpt-4o"), "gpt-4o")).unwrap();
    let chat_legacy = build_openai_chat_request(&request_with(None, None, "gpt-4o")).unwrap();
    // OpenAI adapters never serialize thinking blocks; same-source and legacy
    // bodies stay identical, while foreign-source messages still keep text/tools.
    assert_eq!(chat_same, chat_legacy);
    assert!(!chat_same.to_string().contains("thought text"));
    assert!(!chat_same.to_string().contains("sig_foreign"));

    let chat_foreign = build_openai_chat_request(&request_with(
        Some("anthropic"),
        Some("claude-sonnet-4-5"),
        "gpt-4o",
    ))
    .unwrap();
    assert_eq!(chat_foreign, chat_same);
    let assistant = chat_foreign["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("assistant message present");
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["content"], "visible answer");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        Value::String("read".into())
    );

    let responses_same = build_openai_responses_request(&request_with(
        Some("openai-responses"),
        Some("gpt-4.1"),
        "gpt-4.1",
    ))
    .unwrap();
    let responses_legacy =
        build_openai_responses_request(&request_with(None, None, "gpt-4.1")).unwrap();
    assert_eq!(responses_same, responses_legacy);
    assert!(!responses_same.to_string().contains("thought text"));
    assert!(!responses_same.to_string().contains("sig_foreign"));

    let responses_foreign = build_openai_responses_request(&request_with(
        Some("anthropic"),
        Some("claude-sonnet-4-5"),
        "gpt-4.1",
    ))
    .unwrap();
    assert_eq!(responses_foreign, responses_same);
    let input = responses_foreign["input"].as_array().unwrap();
    assert!(input.iter().any(|item| {
        item["role"] == "assistant"
            && item["content"][0]["type"] == "output_text"
            && item["content"][0]["text"] == "visible answer"
    }));
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "function_call" && item["name"] == "read")
    );
}

#[test]
fn openai_request_bodies_ignore_thinking_for_metadata_and_legacy_messages() {
    for (provider, model) in [
        (Some("openai"), Some("gpt-4o")),
        (Some("openai-responses"), Some("gpt-4.1")),
        (None, None),
    ] {
        let mut request = conversation(provider, model, Some(("thought", Some("sig"))));
        request.model = "gpt-4o".into();
        let chat = build_openai_chat_request(&request).unwrap();
        assert!(!chat.to_string().contains("thought"));
        let responses = build_openai_responses_request(&request).unwrap();
        assert!(!responses.to_string().contains("thought"));
    }
}

#[test]
fn tool_choice_none_is_supported_by_all_adapters_for_handoff() {
    for body in [
        build_anthropic_messages_request(&request_with_choice(ToolChoice::None)).unwrap(),
        build_openai_chat_request(&request_with_choice(ToolChoice::None)).unwrap(),
        build_openai_responses_request(&request_with_choice(ToolChoice::None)).unwrap(),
    ] {
        assert!(body.get("tool_choice").is_some());
    }
}

fn request_with_choice(choice: ToolChoice) -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: ModelParams {
            tool_choice: Some(choice),
            ..Default::default()
        },
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}
