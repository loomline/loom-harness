use loom_core::{
    CancellationToken, ContentBlock, MediaKind, MediaSource, Message, ModelParams, ModelRequest,
    Role,
};
use loom_providers::{
    OpenAiChatCompat, build_openai_chat_request, build_openai_chat_request_with_compat,
};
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

#[test]
fn assistant_after_tool_result_inserts_separator_across_s2_to_s3_boundary_only_when_s3_emits_user()
{
    let s2 = vec![
        Message::user("check status"),
        assistant(vec![ContentBlock::tool_call("c1", "status", json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("status".into()),
            vec![ContentBlock::text("ok")],
            false,
        )]),
    ];

    let compat_enabled = OpenAiChatCompat {
        assistant_after_tool_result: true,
        ..OpenAiChatCompat::openai_default()
    };

    // 1. Non-empty S3 after trailing S2 Role::Tool -> inserts assistant separator.
    let mut with_s3 = request(s2.clone());
    with_s3.ephemeral_tail = vec![Message::user("[s3] active goal")];
    let body = build_openai_chat_request_with_compat(&with_s3, &compat_enabled).unwrap();
    let roles: Vec<&str> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant", "tool", "assistant", "user"],
        "must never emit bare tool -> user across S2/S3 boundary: {body}"
    );
    assert_eq!(body["messages"][3]["content"], json!(""));
    assert_eq!(body["messages"][4]["content"], json!("[s3] active goal"));

    // 2. Empty S3 (and unrenderable S3) -> no spurious trailing assistant separator.
    let without_s3 = request(s2.clone());
    let body_no_s3 = build_openai_chat_request_with_compat(&without_s3, &compat_enabled).unwrap();
    let roles_no_s3: Vec<&str> = body_no_s3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_no_s3,
        vec!["user", "assistant", "tool"],
        "empty ephemeral_tail must not emit trailing assistant separator: {body_no_s3}"
    );

    let mut empty_s3 = request(s2.clone());
    empty_s3.ephemeral_tail = vec![Message::user("")];
    let body_empty_s3 = build_openai_chat_request_with_compat(&empty_s3, &compat_enabled).unwrap();
    let roles_empty_s3: Vec<&str> = body_empty_s3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_empty_s3,
        vec!["user", "assistant", "tool"],
        "empty user message in ephemeral_tail must not emit trailing assistant separator: {body_empty_s3}"
    );

    // 3. Flag disabled -> leaves tool -> user(S3) untouched.
    let compat_disabled = OpenAiChatCompat {
        assistant_after_tool_result: false,
        ..OpenAiChatCompat::openai_default()
    };
    let body_disabled = build_openai_chat_request_with_compat(&with_s3, &compat_disabled).unwrap();
    let roles_disabled: Vec<&str> = body_disabled["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles_disabled, vec!["user", "assistant", "tool", "user"]);

    // 4. Enabled alongside cache_control_format -> separator sits between S2 and S3, zero S3 breakpoints.
    let compat_cached = OpenAiChatCompat {
        assistant_after_tool_result: true,
        cache_control_format: true,
        ..OpenAiChatCompat::openai_default()
    };
    let body_cached = build_openai_chat_request_with_compat(&with_s3, &compat_cached).unwrap();
    let roles_cached: Vec<&str> = body_cached["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_cached,
        vec!["user", "assistant", "tool", "assistant", "user"]
    );
    assert!(
        body_cached["messages"][4].get("cache_control").is_none()
            && !serde_json::to_string(&body_cached["messages"][4])
                .unwrap()
                .contains("cache_control"),
        "S3 message must not carry cache_control: {body_cached}"
    );

    // 5. Tool result carrying media -> synthetic follow-up user message also gets
    //    the assistant separator when `assistant_after_tool_result = true`.
    let media_tool_req = request(vec![
        Message::user("capture screen"),
        assistant(vec![ContentBlock::tool_call("c2", "screenshot", json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c2",
            Some("screenshot".into()),
            vec![
                ContentBlock::text("captured"),
                ContentBlock::Media {
                    kind: MediaKind::Image,
                    media_type: "image/png".into(),
                    source: MediaSource::Base64 {
                        data: "AAAA".into(),
                    },
                    name: Some("screen.png".into()),
                },
            ],
            false,
        )]),
    ]);
    let body_media =
        build_openai_chat_request_with_compat(&media_tool_req, &compat_enabled).unwrap();
    let roles_media: Vec<&str> = body_media["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_media,
        vec!["user", "assistant", "tool", "assistant", "user"],
        "tool media follow-up user message must be preceded by assistant separator: {body_media}"
    );
    assert_eq!(body_media["messages"][3]["content"], json!(""));
}
