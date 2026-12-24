use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelParams, ModelProvider, ModelRequest, Role,
    ToolDefinition,
};
use loom_providers::{
    AnthropicMessagesProvider, build_anthropic_messages_request,
    build_anthropic_messages_request_with_cache, build_openai_chat_request,
    build_openai_responses_request,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request_with_system(
    system: Option<&str>,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: system.map(str::to_string),
        messages,
        tools,
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn sample_request() -> ModelRequest {
    request_with_system(
        Some("cached system prompt"),
        vec![
            Message::user("first"),
            Message::assistant_text("reply"),
            Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::User,
                content: vec![ContentBlock::text("one"), ContentBlock::hint("two")],
                stop_reason: None,
                usage: None,
            },
        ],
        vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }],
    )
}

fn cache_breakpoint_count(value: &Value) -> usize {
    serde_json::to_string(value)
        .unwrap()
        .matches("\"cache_control\"")
        .count()
}

#[test]
fn anthropic_prompt_cache_adds_system_and_last_message_breakpoints() {
    let req = sample_request();
    let body = build_anthropic_messages_request_with_cache(&req, true).unwrap();

    assert_eq!(
        body["system"],
        json!([{
            "type": "text",
            "text": "cached system prompt",
            "cache_control": {"type": "ephemeral"}
        }])
    );

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(
        messages[0]["content"],
        json!([{"type": "text", "text": "first"}])
    );
    assert!(messages[0]["content"][0].get("cache_control").is_none());
    assert_eq!(
        messages[1]["content"],
        json!([{"type": "text", "text": "reply"}])
    );
    assert!(messages[1]["content"][0].get("cache_control").is_none());

    let last_content = messages[2]["content"].as_array().unwrap();
    assert_eq!(last_content.len(), 2);
    assert_eq!(last_content[0], json!({"type": "text", "text": "one"}));
    assert!(last_content[0].get("cache_control").is_none());
    assert_eq!(
        last_content[1],
        json!({
            "type": "text",
            "text": "two",
            "cache_control": {"type": "ephemeral"}
        })
    );

    // Tool definitions stay structurally identical apart from the trailing
    // cache breakpoint placed on the last tool definition.
    let plain = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(body["tools"][0]["name"], plain["tools"][0]["name"]);
    assert_eq!(
        body["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(messages[0], plain["messages"][0]);
    assert_eq!(messages[1], plain["messages"][1]);
    assert_eq!(messages[2]["role"], plain["messages"][2]["role"]);

    assert_eq!(cache_breakpoint_count(&body), 3);
}

#[test]
fn anthropic_prompt_cache_disabled_preserves_exact_request_shape() {
    let req = sample_request();
    let default_body = build_anthropic_messages_request(&req).unwrap();
    let explicit_false = build_anthropic_messages_request_with_cache(&req, false).unwrap();
    assert_eq!(explicit_false, default_body);
    assert_eq!(default_body["system"], "cached system prompt");
    assert_eq!(cache_breakpoint_count(&default_body), 0);
}

#[test]
fn anthropic_prompt_cache_skips_missing_or_empty_parts() {
    let body = build_anthropic_messages_request_with_cache(
        &request_with_system(None, vec![Message::user("hi")], vec![]),
        true,
    )
    .unwrap();
    assert!(body.get("system").is_none());
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(cache_breakpoint_count(&body), 1);

    let body = build_anthropic_messages_request_with_cache(
        &request_with_system(Some("only system"), vec![], vec![]),
        true,
    )
    .unwrap();
    assert_eq!(
        body["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(body["messages"], json!([]));
    assert_eq!(cache_breakpoint_count(&body), 1);

    let body = build_anthropic_messages_request_with_cache(
        &request_with_system(None, vec![], vec![]),
        true,
    )
    .unwrap();
    assert_eq!(cache_breakpoint_count(&body), 0);

    let body = build_anthropic_messages_request_with_cache(
        &request_with_system(Some("only system"), vec![Message::user("")], vec![]),
        true,
    )
    .unwrap();
    let content = body["messages"].as_array().unwrap();
    assert!(content.is_empty());
    assert_eq!(cache_breakpoint_count(&body), 1);
}

#[tokio::test]
async fn anthropic_provider_with_prompt_cache_controls_request_body() {
    let server = MockServer::start().await;
    let sse = r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}

event: message_stop
data: {"type":"message_stop"}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let req = request_with_system(
        Some("provider system"),
        vec![Message::user("hello")],
        vec![],
    );

    let plain = AnthropicMessagesProvider::from_api_key("test-key").with_base_url(server.uri());
    let plain_events: Vec<_> = plain.stream(req.clone()).collect().await;
    assert!(
        plain_events
            .iter()
            .any(|event| matches!(event, loom_core::ModelEvent::Message(_)))
    );

    let cached = AnthropicMessagesProvider::from_api_key("test-key")
        .with_base_url(server.uri())
        .with_prompt_cache(true);
    let cached_events: Vec<_> = cached.stream(req).collect().await;
    assert!(
        cached_events
            .iter()
            .any(|event| matches!(event, loom_core::ModelEvent::Message(_)))
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);

    let plain_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(plain_body["system"], "provider system");
    assert_eq!(cache_breakpoint_count(&plain_body), 0);

    let cached_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(
        cached_body["system"],
        json!([{
            "type": "text",
            "text": "provider system",
            "cache_control": {"type": "ephemeral"}
        }])
    );
    assert_eq!(
        cached_body["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(cache_breakpoint_count(&cached_body), 2);
}

#[test]
fn anthropic_prompt_cache_anchors_s2_user_before_merging_s3_ephemeral_tail() {
    let mut req = request_with_system(
        Some("stable system"),
        vec![Message::user("s2 user message")],
        vec![],
    );
    req.ephemeral_tail = vec![Message::user("s3 dynamic goal reminder")];

    let body = build_anthropic_messages_request_with_cache(&req, true).unwrap();
    let messages = body["messages"].as_array().unwrap();
    // Consecutive S2 user + S3 user merge into a single Anthropic user message.
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    let content = messages[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{content:?}");
    assert_eq!(
        content[0],
        json!({
            "type": "text",
            "text": "s2 user message",
            "cache_control": {"type": "ephemeral"}
        })
    );
    assert_eq!(
        content[1],
        json!({
            "type": "text",
            "text": "s3 dynamic goal reminder"
        })
    );
    assert!(content[1].get("cache_control").is_none());
    // System + final S2 block = 2 breakpoints total (none on S3).
    assert_eq!(cache_breakpoint_count(&body), 2);
}

#[test]
fn anthropic_prompt_cache_anchors_s2_tool_result_before_merging_s3_ephemeral_tail() {
    let mut req = request_with_system(
        Some("stable system"),
        vec![
            Message::user("run probe"),
            Message::assistant(vec![ContentBlock::tool_call("c1", "probe", json!({}))]),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("probe".into()),
                vec![ContentBlock::text("probe output")],
                false,
            )]),
        ],
        vec![],
    );
    req.ephemeral_tail = vec![Message::user("s3 reminder after tool result")];

    let body = build_anthropic_messages_request_with_cache(&req, true).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[2]["role"], "user");
    let content = messages[2]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{content:?}");
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["tool_use_id"], "c1");
    assert_eq!(content[0]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(
        content[1],
        json!({
            "type": "text",
            "text": "s3 reminder after tool result"
        })
    );
    assert!(content[1].get("cache_control").is_none());
    assert_eq!(cache_breakpoint_count(&body), 2);
}

#[test]
fn anthropic_prompt_cache_anchors_earlier_s2_user_when_s2_ends_with_assistant() {
    let mut req = request_with_system(
        Some("stable system"),
        vec![
            Message::user("earlier s2 user"),
            Message::assistant_text("s2 assistant reply"),
        ],
        vec![],
    );
    req.ephemeral_tail = vec![Message::user("trailing s3 reminder")];

    let body = build_anthropic_messages_request_with_cache(&req, true).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(messages[1]["role"], "assistant");
    assert!(messages[1]["content"][0].get("cache_control").is_none());
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(
        messages[2]["content"][0],
        json!({"type": "text", "text": "trailing s3 reminder"})
    );
    assert!(messages[2]["content"][0].get("cache_control").is_none());
    assert_eq!(cache_breakpoint_count(&body), 2);
}

#[test]
fn openai_chat_and_responses_encode_ephemeral_tail_and_prompt_cache_key() {
    let mut req = request_with_system(
        Some("system prompt"),
        vec![
            Message::user("s2 user"),
            Message::assistant_text("s2 reply"),
        ],
        vec![],
    );
    req.ephemeral_tail = vec![Message::user("s3 ephemeral reminder")];
    req.prompt_cache_key = Some("session:abc-123".into());

    let chat = build_openai_chat_request(&req).unwrap();
    assert_eq!(chat["prompt_cache_key"], "session:abc-123");
    let chat_msgs = chat["messages"].as_array().unwrap();
    assert_eq!(chat_msgs.len(), 4, "{chat_msgs:?}");
    assert_eq!(chat_msgs[0]["role"], "system");
    assert_eq!(chat_msgs[1]["content"], "s2 user");
    assert_eq!(chat_msgs[2]["content"], "s2 reply");
    assert_eq!(chat_msgs[3]["role"], "user");
    assert_eq!(chat_msgs[3]["content"], "s3 ephemeral reminder");

    let responses = build_openai_responses_request(&req).unwrap();
    assert_eq!(responses["prompt_cache_key"], "session:abc-123");
    let input = responses["input"].as_array().unwrap();
    assert_eq!(input.len(), 3, "{input:?}");
    assert_eq!(input[0]["content"][0]["text"], "s2 user");
    assert_eq!(input[1]["content"][0]["text"], "s2 reply");
    assert_eq!(input[2]["role"], "user");
    assert_eq!(input[2]["content"][0]["text"], "s3 ephemeral reminder");

    // Empty or None prompt_cache_key must be omitted.
    req.prompt_cache_key = None;
    assert!(
        build_openai_chat_request(&req)
            .unwrap()
            .get("prompt_cache_key")
            .is_none()
    );
    assert!(
        build_openai_responses_request(&req)
            .unwrap()
            .get("prompt_cache_key")
            .is_none()
    );

    req.prompt_cache_key = Some(String::new());
    assert!(
        build_openai_chat_request(&req)
            .unwrap()
            .get("prompt_cache_key")
            .is_none()
    );
    assert!(
        build_openai_responses_request(&req)
            .unwrap()
            .get("prompt_cache_key")
            .is_none()
    );
}
