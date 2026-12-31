use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ContextTrust, Message, MessageProvenance, ModelParams,
    ModelProvider, ModelRequest, Role, ToolDefinition,
};
use loom_providers::{
    ANTHROPIC_EXTENDED_CACHE_TTL_BETA, AnthropicMessagesProvider, CacheRetention, OpenAiChatCompat,
    StaticHeaderHook, build_anthropic_messages_request,
    build_anthropic_messages_request_with_cache, build_anthropic_messages_request_with_retention,
    build_openai_chat_request, build_openai_chat_request_with_retention,
    build_openai_responses_request, build_openai_responses_request_with_options,
};
use serde_json::{Value, json};
use std::sync::Arc;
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

fn trusted_s3_user(text: &str) -> Message {
    Message::user(text).with_provenance(MessageProvenance {
        source: "runtime:test".into(),
        trust: ContextTrust::Trusted,
        kind: "reminder".into(),
    })
}

fn untrusted_s3_user(text: &str) -> Message {
    Message::user(text).with_provenance(MessageProvenance {
        source: "ext:test".into(),
        trust: ContextTrust::Untrusted,
        kind: "retrieval".into(),
    })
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
    req.ephemeral_tail = vec![
        trusted_s3_user("s3 trusted reminder"),
        untrusted_s3_user("s3 untrusted note"),
        Message::user("s3 unattributed note"),
    ];
    req.prompt_cache_key = Some("session:abc-123".into());

    let chat = build_openai_chat_request(&req).unwrap();
    assert_eq!(chat["prompt_cache_key"], "session:abc-123");
    let chat_msgs = chat["messages"].as_array().unwrap();
    assert_eq!(chat_msgs.len(), 5, "{chat_msgs:?}");
    assert_eq!(chat_msgs[0]["role"], "system");
    assert_eq!(chat_msgs[1]["content"], "s2 user");
    assert_eq!(chat_msgs[2]["content"], "s2 reply");
    assert_eq!(chat_msgs[3]["role"], "developer");
    assert_eq!(chat_msgs[3]["content"], "s3 trusted reminder");
    assert_eq!(chat_msgs[4]["role"], "user");
    assert_eq!(
        chat_msgs[4]["content"],
        "s3 untrusted note\ns3 unattributed note"
    );

    let responses = build_openai_responses_request(&req).unwrap();
    assert_eq!(responses["prompt_cache_key"], "session:abc-123");
    let input = responses["input"].as_array().unwrap();
    assert_eq!(input.len(), 5, "{input:?}");
    assert_eq!(input[0]["content"][0]["text"], "s2 user");
    assert_eq!(input[1]["content"][0]["text"], "s2 reply");
    assert_eq!(input[2]["role"], "developer");
    assert_eq!(input[2]["content"][0]["text"], "s3 trusted reminder");
    assert_eq!(input[3]["role"], "user");
    assert_eq!(input[3]["content"][0]["text"], "s3 untrusted note");
    assert_eq!(input[4]["role"], "user");
    assert_eq!(input[4]["content"][0]["text"], "s3 unattributed note");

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

#[test]
fn openai_ephemeral_tail_falls_back_to_user_on_media_or_disabled_developer_role() {
    let mut req = request_with_system(
        Some("system prompt"),
        vec![Message::user("s2 question")],
        vec![],
    );
    req.ephemeral_tail = vec![
        trusted_s3_user("first reminder"),
        trusted_s3_user("   "),
        trusted_s3_user("second reminder"),
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("attached"),
                ContentBlock::image("image/png", "AAAA"),
            ],
        )
        .with_provenance(MessageProvenance {
            source: "runtime:test".into(),
            trust: ContextTrust::Trusted,
            kind: "reminder".into(),
        }),
    ];

    // Native OpenAI Chat (supports_developer_role = true): trusted text-only S3
    // items emit as `developer`, whitespace-only is dropped, media falls back to `user`.
    let chat_dev = build_openai_chat_request(&req).unwrap();
    let msgs_dev = chat_dev["messages"].as_array().unwrap();
    assert_eq!(msgs_dev.len(), 5, "{msgs_dev:?}");
    assert_eq!(msgs_dev[2]["role"], "developer");
    assert_eq!(msgs_dev[2]["content"], "first reminder");
    assert_eq!(msgs_dev[3]["role"], "developer");
    assert_eq!(msgs_dev[3]["content"], "second reminder");
    assert_eq!(msgs_dev[4]["role"], "user");

    // OpenAI-compatible gateway (supports_developer_role = false): consecutive
    // text-only S3 items merge into one `user` message before the media item.
    let compat_no_dev = OpenAiChatCompat::openai_compatible_default();
    let chat_user =
        build_openai_chat_request_with_retention(&req, &compat_no_dev, None, CacheRetention::Short)
            .unwrap();
    let msgs_user = chat_user["messages"].as_array().unwrap();
    assert_eq!(msgs_user.len(), 4, "{msgs_user:?}");
    assert_eq!(msgs_user[2]["role"], "user");
    assert_eq!(msgs_user[2]["content"], "first reminder\nsecond reminder");
    assert_eq!(msgs_user[3]["role"], "user");

    // OpenAI Responses: text-only S3 items emit as `developer`, media as `user`.
    let responses = build_openai_responses_request(&req).unwrap();
    let input = responses["input"].as_array().unwrap();
    assert_eq!(input.len(), 4, "{input:?}");
    assert_eq!(input[1]["role"], "developer");
    assert_eq!(input[1]["content"][0]["text"], "first reminder");
    assert_eq!(input[2]["role"], "developer");
    assert_eq!(input[2]["content"][0]["text"], "second reminder");
    assert_eq!(input[3]["role"], "user");
}

#[test]
fn openai_chat_cache_control_format_uses_stable_array_shape_and_marks_tool_or_skips_media() {
    let compat = OpenAiChatCompat {
        cache_control_format: true,
        supports_developer_role: false,
        ..OpenAiChatCompat::openai_compatible_default()
    };
    let mut req = request_with_system(
        Some("system prompt"),
        vec![
            Message::user("first user turn"),
            Message::assistant(vec![ContentBlock::tool_call("c1", "read", json!({}))]),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".into()),
                vec![ContentBlock::text("file contents")],
                false,
            )]),
        ],
        vec![ToolDefinition {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        }],
    );
    req.ephemeral_tail = vec![Message::user("volatile s3")];

    let body = build_openai_chat_request_with_retention(&req, &compat, None, CacheRetention::Short)
        .unwrap();
    let msgs = body["messages"].as_array().unwrap();
    // Every user message uses Array form even without cache_control on itself.
    assert_eq!(
        msgs[1]["content"],
        json!([{"type": "text", "text": "first user turn"}])
    );
    // Final S2 role: "tool" receives the cache_control breakpoint.
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(
        msgs[3]["content"],
        json!([{"type": "text", "text": "file contents", "cache_control": {"type": "ephemeral"}}])
    );
    // S3 tail uses Array form and carries zero cache_control markers.
    assert_eq!(msgs[4]["role"], "user");
    assert_eq!(
        msgs[4]["content"],
        json!([{"type": "text", "text": "volatile s3"}])
    );

    // On a subsequent turn, the earlier role: "tool" message must retain the
    // exact same Array shape (without flipping back to String).
    let mut next_turn = req.clone();
    next_turn.messages.push(Message::user("second user turn"));
    let next_body =
        build_openai_chat_request_with_retention(&next_turn, &compat, None, CacheRetention::Short)
            .unwrap();
    let next_msgs = next_body["messages"].as_array().unwrap();
    assert_eq!(
        next_msgs[3]["content"],
        json!([{"type": "text", "text": "file contents"}])
    );
    assert_eq!(
        next_msgs[4]["content"],
        json!([{"type": "text", "text": "second user turn", "cache_control": {"type": "ephemeral"}}])
    );

    // Media and whitespace-only text parts are skipped when selecting breakpoint.
    let media_req = request_with_system(
        Some("system prompt"),
        vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("caption"),
                ContentBlock::text("   "),
                ContentBlock::image("image/png", "AAAA"),
            ],
        )],
        vec![],
    );
    let media_body =
        build_openai_chat_request_with_retention(&media_req, &compat, None, CacheRetention::Short)
            .unwrap();
    let parts = media_body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_eq!(parts[0]["cache_control"], json!({"type": "ephemeral"}));
    assert!(parts[1].get("cache_control").is_none());

    // CacheRetention::None omits cache_control, prompt_cache_key, and retention.
    let mut none_req = req.clone();
    none_req.prompt_cache_key = Some("session:key".into());
    let none_body =
        build_openai_chat_request_with_retention(&none_req, &compat, None, CacheRetention::None)
            .unwrap();
    assert_eq!(cache_breakpoint_count(&none_body), 0);
    assert!(none_body.get("prompt_cache_key").is_none());
    assert!(none_body.get("prompt_cache_retention").is_none());
}

#[test]
fn openai_prompt_cache_retention_24h_is_gated_by_compat() {
    let mut req = request_with_system(Some("sys"), vec![Message::user("hi")], vec![]);
    req.prompt_cache_key = Some("session:ret".into());

    let native = OpenAiChatCompat::openai_default();
    let gateway = OpenAiChatCompat::openai_compatible_default();

    let chat_long_native =
        build_openai_chat_request_with_retention(&req, &native, None, CacheRetention::Long)
            .unwrap();
    assert_eq!(chat_long_native["prompt_cache_key"], "session:ret");
    assert_eq!(chat_long_native["prompt_cache_retention"], "24h");

    let chat_long_gateway =
        build_openai_chat_request_with_retention(&req, &gateway, None, CacheRetention::Long)
            .unwrap();
    assert_eq!(chat_long_gateway["prompt_cache_key"], "session:ret");
    assert!(chat_long_gateway.get("prompt_cache_retention").is_none());

    let chat_short =
        build_openai_chat_request_with_retention(&req, &native, None, CacheRetention::Short)
            .unwrap();
    assert_eq!(chat_short["prompt_cache_key"], "session:ret");
    assert!(chat_short.get("prompt_cache_retention").is_none());

    let chat_none =
        build_openai_chat_request_with_retention(&req, &native, None, CacheRetention::None)
            .unwrap();
    assert!(chat_none.get("prompt_cache_key").is_none());
    assert!(chat_none.get("prompt_cache_retention").is_none());

    let resp_long_supported =
        build_openai_responses_request_with_options(&req, None, CacheRetention::Long, true)
            .unwrap();
    assert_eq!(resp_long_supported["prompt_cache_key"], "session:ret");
    assert_eq!(resp_long_supported["prompt_cache_retention"], "24h");

    let resp_long_unsupported =
        build_openai_responses_request_with_options(&req, None, CacheRetention::Long, false)
            .unwrap();
    assert!(
        resp_long_unsupported
            .get("prompt_cache_retention")
            .is_none()
    );

    let resp_none =
        build_openai_responses_request_with_options(&req, None, CacheRetention::None, true)
            .unwrap();
    assert!(resp_none.get("prompt_cache_key").is_none());
    assert!(resp_none.get("prompt_cache_retention").is_none());
}

#[tokio::test]
async fn anthropic_long_cache_retention_emits_1h_ttl_and_merges_beta_header() {
    let server = MockServer::start().await;
    let sse = concat!(
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicMessagesProvider::from_api_key("test-key")
        .with_base_url(server.uri())
        .with_header("anthropic-beta", "interleaved-thinking-2025-05-14")
        .with_header_hook(Arc::new(StaticHeaderHook::new(vec![(
            "anthropic-beta".to_string(),
            format!("interleaved-thinking-2025-05-14, {ANTHROPIC_EXTENDED_CACHE_TTL_BETA}"),
        )])))
        .with_cache_retention(CacheRetention::Long);
    let _events: Vec<_> = provider.stream(sample_request()).collect().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let beta = requests[0]
        .headers
        .get("anthropic-beta")
        .expect("anthropic-beta header")
        .to_str()
        .unwrap();
    let flags: Vec<&str> = beta.split(',').map(str::trim).collect();
    assert!(flags.contains(&"interleaved-thinking-2025-05-14"), "{beta}");
    assert_eq!(
        flags
            .iter()
            .filter(|flag| **flag == ANTHROPIC_EXTENDED_CACHE_TTL_BETA)
            .count(),
        1,
        "beta header must not duplicate extended cache TTL flag: {beta}"
    );

    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let expected_cc = json!({"type": "ephemeral", "ttl": "1h"});
    assert_eq!(body["system"][0]["cache_control"], expected_cc);
    assert_eq!(body["tools"][0]["cache_control"], expected_cc);
    assert_eq!(
        body["messages"][2]["content"][1]["cache_control"],
        expected_cc
    );
}

#[test]
fn anthropic_skip_cache_write_shifts_breakpoint_before_trailing_s2_message() {
    let mut req = request_with_system(
        Some("stable system"),
        vec![
            Message::user("first"),
            Message::assistant(vec![ContentBlock::tool_call("c1", "read", json!({}))]),
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".into()),
                vec![ContentBlock::text("result")],
                false,
            )]),
            Message::user("summarize this conversation"),
        ],
        vec![ToolDefinition {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        }],
    )
    .with_skip_cache_write(true);

    let body =
        build_anthropic_messages_request_with_retention(&req, CacheRetention::Short, None).unwrap();
    let messages = body["messages"].as_array().unwrap();
    // Trailing tool_result and summarization prompt merge into messages[2],
    // while cache_control stays pinned on the prior tool_result block.
    assert_eq!(messages.len(), 3, "{messages:?}");
    let tail = messages[2]["content"].as_array().unwrap();
    assert_eq!(tail[0]["type"], "tool_result");
    assert_eq!(tail[0]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(tail[1]["text"], "summarize this conversation");
    assert!(tail[1].get("cache_control").is_none());

    // Single non-system S2 message: omit message breakpoint, keep system + tools.
    req.messages = vec![Message::user("only message")];
    let single =
        build_anthropic_messages_request_with_retention(&req, CacheRetention::Short, None).unwrap();
    assert_eq!(
        single["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        single["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert!(
        single["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert_eq!(cache_breakpoint_count(&single), 2);
}

#[test]
fn anthropic_enforces_four_breakpoint_cap_after_merging_extra() {
    let mut req = sample_request();
    let mut extra = serde_json::Map::new();
    extra.insert(
        "messages".into(),
        json!([
            {"role": "user", "content": [
                {"type": "text", "text": "m0", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "m1", "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "assistant", "content": [{"type": "text", "text": "a0"}]},
            {"role": "user", "content": [
                {"type": "text", "text": "m2", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "m3", "cache_control": {"type": "ephemeral"}}
            ]}
        ]),
    );
    req.params.extra = Some(extra);

    let body =
        build_anthropic_messages_request_with_retention(&req, CacheRetention::Short, None).unwrap();
    assert_eq!(cache_breakpoint_count(&body), 4, "{body}");
    // System and tools breakpoints are preserved; oldest message breakpoints are dropped.
    assert!(body["system"][0].get("cache_control").is_some());
    assert!(body["tools"][0].get("cache_control").is_some());
    assert!(
        body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert!(
        body["messages"][0]["content"][1]
            .get("cache_control")
            .is_none()
    );
    assert!(
        body["messages"][2]["content"][0]
            .get("cache_control")
            .is_some()
    );
    assert!(
        body["messages"][2]["content"][1]
            .get("cache_control")
            .is_some()
    );
}

#[test]
fn anthropic_enforces_four_breakpoint_cap_including_top_level_cache_control() {
    let mut req = sample_request();
    let mut extra = serde_json::Map::new();
    extra.insert("cache_control".into(), json!({"type": "ephemeral"}));
    extra.insert(
        "messages".into(),
        json!([
            {"role": "user", "content": [
                {"type": "text", "text": "m0", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "m1", "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "assistant", "content": [{"type": "text", "text": "a0"}]},
            {"role": "user", "content": [
                {"type": "text", "text": "m2", "cache_control": {"type": "ephemeral"}}
            ]}
        ]),
    );
    req.params.extra = Some(extra);

    let body =
        build_anthropic_messages_request_with_retention(&req, CacheRetention::Short, None).unwrap();
    // 1 top-level + 1 system + 1 tools + 3 messages = 6 before enforcement -> capped at 4.
    assert_eq!(cache_breakpoint_count(&body), 4, "{body}");
    assert!(body.get("cache_control").is_some());
    assert!(body["system"][0].get("cache_control").is_some());
    assert!(body["tools"][0].get("cache_control").is_some());
    assert!(
        body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert!(
        body["messages"][0]["content"][1]
            .get("cache_control")
            .is_none()
    );
    assert!(
        body["messages"][2]["content"][0]
            .get("cache_control")
            .is_some()
    );
}

#[test]
fn openai_responses_developer_role_gate_falls_back_to_user_when_disabled() {
    use loom_core::ContextTrust;
    let mut message = Message::user("trusted reminder");
    message.provenance = Some(loom_core::MessageProvenance {
        source: "runtime:context".to_string(),
        trust: ContextTrust::Trusted,
        kind: "reminder".to_string(),
    });
    let mut req = request_with_system(Some("sys"), vec![Message::user("hi")], Vec::new());
    req.ephemeral_tail = vec![message];

    let developer = loom_providers::build_openai_responses_request_with_options_and_developer(
        &req,
        None,
        CacheRetention::Short,
        false,
        true,
    )
    .unwrap();
    assert_eq!(developer["input"][1]["role"], "developer");
    let user = loom_providers::build_openai_responses_request_with_options_and_developer(
        &req,
        None,
        CacheRetention::Short,
        false,
        false,
    )
    .unwrap();
    assert_eq!(user["input"][1]["role"], "user");
}
