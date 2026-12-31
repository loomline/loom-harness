use loom_core::{
    ArtifactRef, CancellationToken, ContentBlock, ErrorKind, ErrorPhase, MediaKind, MediaSource,
    Message, ModelParams, ModelRequest,
};
use loom_providers::{
    ANTHROPIC_MEDIA_LIMITS, MediaLimits, Modality, ModelCapabilities, ModelCatalog,
    OPENAI_MEDIA_LIMITS, build_anthropic_messages_request, build_openai_chat_request,
    build_openai_responses_request, media_kind_to_modality, validate_request_capabilities,
    validate_request_media,
};
use serde_json::json;

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: None,
        messages,
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn media(kind: MediaKind, media_type: &str, source: MediaSource) -> ContentBlock {
    ContentBlock::media(kind, media_type, source)
}

fn base64(data: &str) -> MediaSource {
    MediaSource::Base64 {
        data: data.to_string(),
    }
}

fn url(url: &str) -> MediaSource {
    MediaSource::Url {
        url: url.to_string(),
    }
}

fn artifact() -> MediaSource {
    MediaSource::Artifact(ArtifactRef {
        id: "blob_1".into(),
        location: ".loom/blobs/blob_1".into(),
        bytes: 3,
        sha256: None,
    })
}

fn tool_result(call_id: &str, content: Vec<ContentBlock>, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_call_id: call_id.into(),
        tool_name: Some("read".into()),
        content,
        is_error,
        synthetic: false,
        failure: None,
    }
}

fn text_request(blocks: Vec<ContentBlock>) -> ModelRequest {
    request(vec![Message::new(loom_core::Role::User, blocks)])
}

#[test]
fn anthropic_maps_image_base64_and_url() {
    let req = text_request(vec![
        ContentBlock::text("look"),
        ContentBlock::image("image/png", "YWJj"),
        media(
            MediaKind::Image,
            "image/jpeg",
            url("https://example.com/a.jpg"),
        ),
    ]);
    let body = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(
        body["messages"][0]["content"],
        json!([
            {"type": "text", "text": "look"},
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "YWJj"}
            },
            {
                "type": "image",
                "source": {"type": "url", "url": "https://example.com/a.jpg"}
            }
        ])
    );
}

#[test]
fn openai_maps_image_base64_and_url() {
    let req = text_request(vec![
        ContentBlock::text("look"),
        ContentBlock::image("image/jpeg", "ZGF0YQ=="),
        media(
            MediaKind::Image,
            "image/png",
            url("https://example.com/a.png"),
        ),
    ]);
    let body = build_openai_chat_request(&req).unwrap();
    assert_eq!(
        body["messages"][0]["content"],
        json!([
            {"type": "text", "text": "look"},
            {
                "type": "image_url",
                "image_url": {"url": "data:image/jpeg;base64,ZGF0YQ=="}
            },
            {
                "type": "image_url",
                "image_url": {"url": "https://example.com/a.png"}
            }
        ])
    );
}

#[test]
fn providers_trim_ascii_whitespace_from_base64_media_payloads() {
    let req = text_request(vec![
        ContentBlock::image("image/png", "  YWJj\n\t"),
        media(MediaKind::File, "application/pdf", base64("\nJVBERg==  ")),
    ]);

    let anthropic = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(
        anthropic["messages"][0]["content"],
        json!([
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "YWJj"}
            },
            {
                "type": "document",
                "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERg=="}
            }
        ])
    );

    let image_req = text_request(vec![ContentBlock::image("image/png", "  YWJj\n\t")]);

    let openai = build_openai_chat_request(&image_req).unwrap();
    assert_eq!(
        openai["messages"][0]["content"],
        json!([
            {
                "type": "image_url",
                "image_url": {"url": "data:image/png;base64,YWJj"}
            }
        ])
    );

    let responses = build_openai_responses_request(&image_req).unwrap();
    assert_eq!(
        responses["input"][0]["content"],
        json!([
            {
                "type": "input_image",
                "image_url": "data:image/png;base64,YWJj"
            }
        ])
    );
}

#[test]
fn anthropic_maps_pdf_document_base64_and_rejects_url_and_other_media() {
    let req = text_request(vec![media(
        MediaKind::File,
        "application/pdf",
        base64("JVBERg=="),
    )]);
    let body = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(
        body["messages"][0]["content"],
        json!([{
            "type": "document",
            "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERg=="}
        }])
    );

    let cases = [
        media(
            MediaKind::File,
            "application/pdf",
            url("https://example.com/a.pdf"),
        ),
        media(MediaKind::File, "text/plain", base64("aGk=")),
        media(MediaKind::Audio, "audio/mpeg", base64("YWJj")),
        media(MediaKind::Video, "video/mp4", base64("YWJj")),
        media(MediaKind::Image, "image/png", artifact()),
    ];
    for block in cases {
        let req = text_request(vec![block]);
        let err = build_anthropic_messages_request(&req).unwrap_err();
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "error: {err:?}");
        assert_eq!(err.phase, Some(ErrorPhase::Setup));
    }
}

#[test]
fn openai_rejects_file_audio_video_and_artifact_media() {
    let cases = [
        media(MediaKind::File, "application/pdf", base64("JVBERg==")),
        media(MediaKind::Audio, "audio/mpeg", base64("YWJj")),
        media(MediaKind::Video, "video/mp4", base64("YWJj")),
        media(MediaKind::Image, "image/png", artifact()),
    ];
    for block in cases {
        let req = text_request(vec![block]);
        let err = build_openai_chat_request(&req).unwrap_err();
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "error: {err:?}");
        assert_eq!(err.phase, Some(ErrorPhase::Setup));
    }
}

#[test]
fn anthropic_nested_tool_result_image_is_preserved_inline() {
    let req = request(vec![
        Message::assistant(vec![ContentBlock::tool_call("call_1", "read", json!({}))]),
        Message::tool_results(vec![tool_result(
            "call_1",
            vec![
                ContentBlock::text("shot"),
                ContentBlock::image("image/png", "YWJj"),
            ],
            false,
        )]),
    ]);
    let body = build_anthropic_messages_request(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[1]["content"],
        json!([{
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": [
                {"type": "text", "text": "shot"},
                {
                    "type": "image",
                    "source": {"type": "base64", "media_type": "image/png", "data": "YWJj"}
                }
            ]
        }])
    );
}

#[test]
fn anthropic_error_tool_result_splits_media_after_tool_results() {
    let req = request(vec![
        Message::assistant(vec![
            ContentBlock::tool_call("call_1", "read", json!({})),
            ContentBlock::tool_call("call_2", "write", json!({})),
        ]),
        Message::tool_results(vec![
            tool_result(
                "call_1",
                vec![
                    ContentBlock::text("failed"),
                    ContentBlock::image("image/png", "YWJj"),
                ],
                true,
            ),
            tool_result("call_2", vec![ContentBlock::text("ok")], false),
        ]),
    ]);
    let body = build_anthropic_messages_request(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    let content = messages[1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 4);
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["tool_use_id"], "call_1");
    assert_eq!(content[0]["is_error"], true);
    assert_eq!(
        content[0]["content"],
        json!([
            {"type": "text", "text": "failed"},
            {"type": "text", "text": "(image attached after the tool results)"}
        ])
    );
    assert_eq!(content[1]["type"], "tool_result");
    assert_eq!(content[1]["tool_use_id"], "call_2");
    assert_eq!(content[2]["type"], "text");
    assert!(
        content[2]["text"]
            .as_str()
            .unwrap()
            .contains("attached here")
    );
    assert_eq!(content[3]["type"], "image");
    assert_eq!(content[3]["source"]["data"], "YWJj");
    assert!(content[1].get("is_error").is_none());
}

#[test]
fn openai_moves_tool_result_images_into_following_user_message() {
    let req = request(vec![
        Message::assistant(vec![
            ContentBlock::tool_call("call_1", "read", json!({})),
            ContentBlock::tool_call("call_2", "read", json!({})),
        ]),
        Message::tool_results(vec![
            tool_result(
                "call_1",
                vec![
                    ContentBlock::text("screenshot"),
                    ContentBlock::image("image/png", "YWJj"),
                ],
                false,
            ),
            tool_result(
                "call_2",
                vec![ContentBlock::image("image/jpeg", "ZGF0YQ==")],
                false,
            ),
        ]),
    ]);
    let body = build_openai_chat_request(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(
        messages[1],
        json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "content": "screenshot\n(images attached in the following user message)"
        })
    );
    assert_eq!(
        messages[2],
        json!({
            "role": "tool",
            "tool_call_id": "call_2",
            "content": "(see attached image)"
        })
    );
    assert_eq!(
        messages[3],
        json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "(images attached from the preceding tool results)"},
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/png;base64,YWJj"}
                },
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/jpeg;base64,ZGF0YQ=="}
                }
            ]
        })
    );
}

#[test]
fn openai_collects_media_across_consecutive_tool_messages_and_nested_results() {
    let req = request(vec![
        Message::assistant(vec![
            ContentBlock::tool_call("call_1", "read", json!({})),
            ContentBlock::tool_call("call_2", "read", json!({})),
        ]),
        Message::tool_results(vec![tool_result(
            "call_1",
            vec![ContentBlock::image("image/png", "YWJj")],
            false,
        )]),
        Message::tool_results(vec![tool_result(
            "call_2",
            vec![
                ContentBlock::text("outer"),
                ContentBlock::ToolResult {
                    tool_call_id: "call_inner".into(),
                    tool_name: None,
                    content: vec![ContentBlock::image("image/jpeg", "ZGF0YQ==")],
                    is_error: false,
                    synthetic: false,
                    failure: None,
                },
            ],
            false,
        )]),
        Message::user("continue"),
    ]);
    let body = build_openai_chat_request(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["tool_call_id"], "call_1");
    assert_eq!(messages[1]["content"], "(see attached image)");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_2");
    assert_eq!(
        messages[2]["content"],
        "outer\n(images attached in the following user message)"
    );
    assert_eq!(messages[3]["role"], "user");
    let parts = messages[3]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,YWJj");
    assert_eq!(
        parts[2]["image_url"]["url"],
        "data:image/jpeg;base64,ZGF0YQ=="
    );
    assert_eq!(messages[4], json!({"role": "user", "content": "continue"}));
}

#[test]
fn validate_request_media_checks_adapter_limits() {
    let pdf = text_request(vec![media(
        MediaKind::File,
        "application/pdf",
        base64("JVBERg=="),
    )]);
    assert!(validate_request_media(&pdf, ANTHROPIC_MEDIA_LIMITS).is_ok());
    let err = validate_request_media(&pdf, OPENAI_MEDIA_LIMITS).unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert!(err.message.contains("unsupported file media type"));

    for (kind, media_type) in [
        (MediaKind::Audio, "audio/mpeg"),
        (MediaKind::Video, "video/mp4"),
    ] {
        let req = text_request(vec![media(kind, media_type, base64("YWJj"))]);
        for limits in [ANTHROPIC_MEDIA_LIMITS, OPENAI_MEDIA_LIMITS] {
            let err = validate_request_media(&req, limits).unwrap_err();
            assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
            assert_eq!(err.phase, Some(ErrorPhase::Setup));
        }
    }

    // URL images must be http(s); artifacts must be resolved before sending.
    let good_url = text_request(vec![media(
        MediaKind::Image,
        "image/png",
        url("https://example.com/a.png"),
    )]);
    assert!(validate_request_media(&good_url, ANTHROPIC_MEDIA_LIMITS).is_ok());
    let http_url = text_request(vec![media(
        MediaKind::Image,
        "image/png",
        url("http://example.com/a.png"),
    )]);
    assert!(validate_request_media(&http_url, OPENAI_MEDIA_LIMITS).is_ok());
    for bad_url in [
        "ftp://example.com/a.png",
        "example.com/a.png",
        "https://",
        "https://example.com/a b.png",
    ] {
        let req = text_request(vec![media(MediaKind::Image, "image/png", url(bad_url))]);
        let err = validate_request_media(&req, OPENAI_MEDIA_LIMITS).unwrap_err();
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
        assert!(err.message.contains("invalid media url"), "url {bad_url:?}");
    }

    let unresolved = text_request(vec![media(MediaKind::Image, "image/png", artifact())]);
    let err = validate_request_media(&unresolved, OPENAI_MEDIA_LIMITS).unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert!(err.message.contains("unresolved media artifact"));

    // Custom byte limit is enforced against the decoded length.
    let tight = MediaLimits {
        max_image_bytes: 4,
        pdf_supported: true,
    };
    let too_big = text_request(vec![ContentBlock::image("image/png", "YWJjZGVm")]);
    let err = validate_request_media(&too_big, tight).unwrap_err();
    assert!(
        err.message
            .contains("image exceeds maximum size of 4 bytes")
    );

    let bad_pdf = text_request(vec![media(
        MediaKind::File,
        "application/pdf",
        base64("not-base64!"),
    )]);
    let err = validate_request_media(&bad_pdf, ANTHROPIC_MEDIA_LIMITS).unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert!(err.message.contains("invalid media data"));
}

fn caps(input_modalities: Vec<Modality>) -> ModelCapabilities {
    ModelCapabilities {
        context_window: 1000,
        max_output_tokens: 100,
        input_modalities,
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: Default::default(),
        pricing: None,
        ..Default::default()
    }
}

#[test]
fn capability_gating_rejects_undeclared_input_modalities() {
    assert_eq!(media_kind_to_modality(MediaKind::Image), Modality::Image);
    assert_eq!(media_kind_to_modality(MediaKind::Audio), Modality::Audio);
    assert_eq!(media_kind_to_modality(MediaKind::Video), Modality::Video);
    assert_eq!(media_kind_to_modality(MediaKind::File), Modality::File);

    let image_req = text_request(vec![ContentBlock::image("image/png", "YWJj")]);
    let err = validate_request_capabilities(&image_req, &caps(vec![Modality::Text])).unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert_eq!(err.phase, Some(ErrorPhase::Setup));
    assert!(
        err.message.contains("image input"),
        "message: {}",
        err.message
    );
    assert!(
        validate_request_capabilities(&image_req, &caps(vec![Modality::Text, Modality::Image]))
            .is_ok()
    );

    let catalog = ModelCatalog::builtin();
    let anthropic = catalog
        .get("claude-sonnet-4-5")
        .unwrap()
        .effective_capabilities();
    for (kind, media_type) in [
        (MediaKind::Audio, "audio/mpeg"),
        (MediaKind::Video, "video/mp4"),
    ] {
        let req = text_request(vec![media(kind, media_type, base64("YWJj"))]);
        let err = validate_request_capabilities(&req, anthropic).unwrap_err();
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "kind {kind:?}");
    }
    let pdf = text_request(vec![media(
        MediaKind::File,
        "application/pdf",
        base64("JVBERg=="),
    )]);
    assert!(validate_request_capabilities(&pdf, anthropic).is_ok());
    let openai = catalog.get("gpt-4o").unwrap().effective_capabilities();
    let err = validate_request_capabilities(&pdf, openai).unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert_eq!(err.phase, Some(ErrorPhase::Setup));
    // A capability declaration is honored even outside the builtin defaults.
    let video_req = text_request(vec![media(MediaKind::Video, "video/mp4", base64("YWJj"))]);
    assert!(
        validate_request_capabilities(&video_req, &caps(vec![Modality::Text, Modality::Video]))
            .is_ok()
    );

    // Nested tool-result media is gated like top-level user media.
    let nested = request(vec![Message::tool_results(vec![tool_result(
        "call_1",
        vec![ContentBlock::image("image/png", "YWJj")],
        false,
    )])]);
    let err = validate_request_capabilities(&nested, &caps(vec![Modality::Text])).unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
}
