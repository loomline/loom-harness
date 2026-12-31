use loom_core::{
    CancellationToken, ContentBlock, ContextTrust, MediaKind, MediaSource, Message,
    MessageProvenance, ModelParams, ModelRequest, Role,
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

    let compat_dev_enabled = OpenAiChatCompat {
        supports_developer_role: true,
        assistant_after_tool_result: true,
        ..OpenAiChatCompat::openai_default()
    };
    let compat_user_fallback = OpenAiChatCompat {
        supports_developer_role: false,
        assistant_after_tool_result: true,
        ..OpenAiChatCompat::openai_default()
    };

    // 1a. Trusted text-only S3 with `supports_developer_role = true` emits
    //     `developer` without inserting a synthetic assistant separator.
    let mut with_s3 = request(s2.clone());
    with_s3.ephemeral_tail =
        vec![
            Message::user("[s3] active goal").with_provenance(MessageProvenance {
                source: "runtime:goal".into(),
                trust: ContextTrust::Trusted,
                kind: "reminder".into(),
            }),
        ];
    let body_dev = build_openai_chat_request_with_compat(&with_s3, &compat_dev_enabled).unwrap();
    let roles_dev: Vec<&str> = body_dev["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_dev,
        vec!["user", "assistant", "tool", "developer"],
        "trusted developer-role S3 must not insert synthetic assistant separator: {body_dev}"
    );
    assert_eq!(
        body_dev["messages"][3]["content"],
        json!("[s3] active goal")
    );

    // 1b. Untrusted text-only S3 with `supports_developer_role = true` falls
    //     back to `user` and inserts the assistant separator after `tool`.
    let mut untrusted_s3 = request(s2.clone());
    untrusted_s3.ephemeral_tail =
        vec![
            Message::user("[s3] untrusted note").with_provenance(MessageProvenance {
                source: "ext:memory".into(),
                trust: ContextTrust::Untrusted,
                kind: "retrieval".into(),
            }),
        ];
    let body_untrusted =
        build_openai_chat_request_with_compat(&untrusted_s3, &compat_dev_enabled).unwrap();
    let roles_untrusted: Vec<&str> = body_untrusted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_untrusted,
        vec!["user", "assistant", "tool", "assistant", "user"],
        "untrusted S3 must fall back to user with assistant separator: {body_untrusted}"
    );
    assert_eq!(body_untrusted["messages"][3]["content"], json!(""));
    assert_eq!(
        body_untrusted["messages"][4]["content"],
        json!("[s3] untrusted note")
    );

    // 1c. Unattributed (provenance: None) text-only S3 with
    //     `supports_developer_role = true` fails closed to `user` with the
    //     assistant separator after `tool`.
    let mut unattributed_s3 = request(s2.clone());
    unattributed_s3.ephemeral_tail = vec![Message::user("[s3] unattributed note")];
    let body_unattributed =
        build_openai_chat_request_with_compat(&unattributed_s3, &compat_dev_enabled).unwrap();
    let roles_unattributed: Vec<&str> = body_unattributed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_unattributed,
        vec!["user", "assistant", "tool", "assistant", "user"],
        "unattributed S3 must fall back to user with assistant separator: {body_unattributed}"
    );
    assert_eq!(body_unattributed["messages"][3]["content"], json!(""));
    assert_eq!(
        body_unattributed["messages"][4]["content"],
        json!("[s3] unattributed note")
    );

    // 1d. Text-only S3 with `supports_developer_role = false` falls back to
    //     `user` and inserts the assistant separator after `tool`.
    let body = build_openai_chat_request_with_compat(&with_s3, &compat_user_fallback).unwrap();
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

    // 1e. Media-bearing S3 with `supports_developer_role = true` falls back to
    //     `user` and inserts the assistant separator after `tool`.
    let mut media_s3 = request(s2.clone());
    media_s3.ephemeral_tail = vec![Message::new(
        Role::User,
        vec![
            ContentBlock::text("s3 screenshot"),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".into(),
                source: MediaSource::Base64 {
                    data: "AAAA".into(),
                },
                name: None,
            },
        ],
    )];
    let body_media_s3 =
        build_openai_chat_request_with_compat(&media_s3, &compat_dev_enabled).unwrap();
    let roles_media_s3: Vec<&str> = body_media_s3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_media_s3,
        vec!["user", "assistant", "tool", "assistant", "user"],
        "media S3 must fall back to user with assistant separator: {body_media_s3}"
    );

    // 2. Empty S3 (and unrenderable S3) -> no spurious trailing assistant separator.
    let without_s3 = request(s2.clone());
    let body_no_s3 =
        build_openai_chat_request_with_compat(&without_s3, &compat_user_fallback).unwrap();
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
    empty_s3.ephemeral_tail = vec![Message::user("   ")];
    let body_empty_s3 =
        build_openai_chat_request_with_compat(&empty_s3, &compat_user_fallback).unwrap();
    let roles_empty_s3: Vec<&str> = body_empty_s3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|msg| msg["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles_empty_s3,
        vec!["user", "assistant", "tool"],
        "whitespace-only user message in ephemeral_tail must not emit trailing assistant separator: {body_empty_s3}"
    );

    // 3. Flag disabled -> leaves tool -> user(S3) untouched.
    let compat_disabled = OpenAiChatCompat {
        supports_developer_role: false,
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

    // 4. Enabled alongside cache_control_format -> separator sits between S2 and S3,
    //    breakpoint lands on S2 tool message, zero S3 breakpoints.
    let compat_cached = OpenAiChatCompat {
        supports_developer_role: false,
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
    assert_eq!(
        body_cached["messages"][2]["content"],
        json!([{"type": "text", "text": "ok", "cache_control": {"type": "ephemeral"}}])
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
                ContentBlock::text("   "),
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
        build_openai_chat_request_with_compat(&media_tool_req, &compat_user_fallback).unwrap();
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
    assert_eq!(
        body_media["messages"][2]["content"],
        json!("(see attached image)")
    );
    assert_eq!(body_media["messages"][3]["content"], json!(""));
}

#[test]
fn openai_responses_drops_whitespace_only_text_and_hint_blocks() {
    let mut req = request(vec![
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("   \n\t "),
                ContentBlock::hint("  "),
                ContentBlock::text("real text"),
            ],
        ),
        Message::new(Role::User, vec![ContentBlock::text("   ")]),
        assistant(vec![ContentBlock::text("   "), ContentBlock::text("reply")]),
        assistant(vec![ContentBlock::tool_call("c1", "img_tool", json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("img_tool".into()),
            vec![
                ContentBlock::text("  "),
                ContentBlock::image("image/png", "AAAA"),
            ],
            false,
        )]),
    ]);
    req.system = Some("   ".into());
    req.ephemeral_tail = vec![Message::user("  \n ")];

    let body = loom_providers::build_openai_responses_request(&req).unwrap();
    assert!(body.get("instructions").is_none());
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4, "{input:?}");
    assert_eq!(
        input[0]["content"],
        json!([{"type": "input_text", "text": "real text"}])
    );
    assert_eq!(
        input[1]["content"],
        json!([{"type": "output_text", "text": "reply"}])
    );
    assert_eq!(
        input[3]["output"],
        json!([{"type": "input_image", "image_url": "data:image/png;base64,AAAA"}])
    );
}
