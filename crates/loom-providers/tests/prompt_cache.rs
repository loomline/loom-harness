use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelParams, ModelProvider, ModelRequest, Role,
    ToolDefinition,
};
use loom_providers::{
    AnthropicProvider, build_anthropic_request, build_anthropic_request_with_cache,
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
        cancel: CancellationToken::new(),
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
    let body = build_anthropic_request_with_cache(&req, true).unwrap();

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
    let plain = build_anthropic_request(&req).unwrap();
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
    let default_body = build_anthropic_request(&req).unwrap();
    let explicit_false = build_anthropic_request_with_cache(&req, false).unwrap();
    assert_eq!(explicit_false, default_body);
    assert_eq!(default_body["system"], "cached system prompt");
    assert_eq!(cache_breakpoint_count(&default_body), 0);
}

#[test]
fn anthropic_prompt_cache_skips_missing_or_empty_parts() {
    let body = build_anthropic_request_with_cache(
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

    let body = build_anthropic_request_with_cache(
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

    let body = build_anthropic_request_with_cache(&request_with_system(None, vec![], vec![]), true)
        .unwrap();
    assert_eq!(cache_breakpoint_count(&body), 0);

    let body = build_anthropic_request_with_cache(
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

    let plain = AnthropicProvider::from_api_key("test-key").with_base_url(server.uri());
    let plain_events: Vec<_> = plain.stream(req.clone()).collect().await;
    assert!(
        plain_events
            .iter()
            .any(|event| matches!(event, loom_core::ModelEvent::Message(_)))
    );

    let cached = AnthropicProvider::from_api_key("test-key")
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
