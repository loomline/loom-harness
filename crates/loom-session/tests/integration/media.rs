use loom_core::{ArtifactRef, ContentBlock, MediaKind, MediaSource, Message, Role};
use loom_session::{
    DEFAULT_MEDIA_HYSTERESIS_SLACK, ParsedLine, count_context_media, limit_context_media,
    limit_context_media_with_hysteresis, parse_entry_line, project_messages,
};

fn image(media_type: &str, source: MediaSource) -> ContentBlock {
    ContentBlock::media(MediaKind::Image, media_type, source)
}

fn base64_image(data: &str) -> ContentBlock {
    image(
        "image/png",
        MediaSource::Base64 {
            data: data.to_string(),
        },
    )
}

fn artifact_image(id: &str, bytes: usize) -> ContentBlock {
    image(
        "image/jpeg",
        MediaSource::Artifact(ArtifactRef {
            id: id.to_string(),
            location: format!("/blobs/{id}"),
            bytes,
            sha256: None,
        }),
    )
}

fn url_image(url: &str) -> ContentBlock {
    image(
        "image/png",
        MediaSource::Url {
            url: url.to_string(),
        },
    )
}

#[test]
fn count_context_media_counts_images_including_nested_tool_results() {
    let messages = vec![
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("hi"),
                base64_image("AAAA"),
                ContentBlock::media(
                    MediaKind::Audio,
                    "audio/wav",
                    MediaSource::Base64 {
                        data: "AAAA".to_string(),
                    },
                ),
            ],
        ),
        Message::tool_results(vec![ContentBlock::tool_result(
            "call-1",
            None,
            vec![
                ContentBlock::text("out"),
                url_image("https://example.com/a.png"),
                ContentBlock::tool_result("nested", None, vec![artifact_image("b1", 10)], false),
            ],
            false,
        )]),
    ];
    assert_eq!(count_context_media(&messages), 3);
    assert_eq!(count_context_media(&[]), 0);
}

#[test]
fn limit_context_media_keeps_newest_images_and_uses_exact_placeholders() {
    let mut messages = vec![
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("first"),
                base64_image("AAAA"),
                ContentBlock::text("same message"),
                base64_image("AA=="),
            ],
        ),
        Message::assistant_text("thinking"),
        Message::tool_results(vec![ContentBlock::tool_result(
            "call-1",
            None,
            vec![
                ContentBlock::text("tool"),
                artifact_image("blob-1", 42),
                ContentBlock::media(
                    MediaKind::Audio,
                    "audio/wav",
                    MediaSource::Base64 {
                        data: "AAAA".to_string(),
                    },
                ),
            ],
            false,
        )]),
        Message::new(Role::User, vec![url_image("https://example.com/pic.png")]),
        Message::new(
            Role::User,
            vec![
                ContentBlock::media(
                    MediaKind::File,
                    "application/pdf",
                    MediaSource::Url {
                        url: "https://example.com/doc.pdf".to_string(),
                    },
                ),
                base64_image("QUJD"),
            ],
        ),
    ];

    // 5 images total; the 3 oldest (both base64 images in the first message
    // plus the nested artifact) are replaced, keeping the url image and the
    // newest base64 image.
    let replaced = limit_context_media(&mut messages, 2);
    assert_eq!(replaced, 3);
    assert_eq!(
        messages[0].content,
        vec![
            ContentBlock::text("first"),
            ContentBlock::text("[image omitted: image/png 3 bytes; ref inline]".to_string()),
            ContentBlock::text("same message"),
            ContentBlock::text("[image omitted: image/png 1 bytes; ref inline]".to_string()),
        ]
    );
    assert_eq!(messages[1], Message::assistant_text("thinking"));
    assert_eq!(
        messages[2].content,
        vec![ContentBlock::tool_result(
            "call-1",
            None,
            vec![
                ContentBlock::text("tool"),
                ContentBlock::text("[image omitted: image/jpeg 42 bytes; ref blob-1]".to_string()),
                ContentBlock::media(
                    MediaKind::Audio,
                    "audio/wav",
                    MediaSource::Base64 {
                        data: "AAAA".to_string(),
                    },
                ),
            ],
            false,
        )]
    );
    assert_eq!(
        messages[3].content,
        vec![url_image("https://example.com/pic.png")]
    );
    assert_eq!(messages[4].content.len(), 2);
    assert_eq!(
        messages[4].content[0].clone(),
        ContentBlock::media(
            MediaKind::File,
            "application/pdf",
            MediaSource::Url {
                url: "https://example.com/doc.pdf".to_string(),
            },
        )
    );
    assert_eq!(messages[4].content[1], base64_image("QUJD"));
}

#[test]
fn limit_context_media_replaces_oldest_and_url_placeholder_has_zero_bytes() {
    let mut messages = vec![
        Message::new(Role::User, vec![url_image("https://example.com/old.png")]),
        Message::new(Role::User, vec![base64_image("QUJD")]),
        Message::new(
            Role::User,
            vec![ContentBlock::media(
                MediaKind::Video,
                "video/mp4",
                MediaSource::Url {
                    url: "https://example.com/v.mp4".to_string(),
                },
            )],
        ),
    ];
    let replaced = limit_context_media(&mut messages, 1);
    assert_eq!(replaced, 1);
    assert_eq!(
        messages[0].content,
        vec![ContentBlock::text(
            "[image omitted: image/png 0 bytes; ref https://example.com/old.png]".to_string()
        )]
    );
    assert_eq!(messages[1].content, vec![base64_image("QUJD")]);
    // Non-image media blocks are neither counted nor removed.
    assert_eq!(
        messages[2].content,
        vec![ContentBlock::media(
            MediaKind::Video,
            "video/mp4",
            MediaSource::Url {
                url: "https://example.com/v.mp4".to_string(),
            },
        )]
    );
}

#[test]
fn limit_context_media_zero_limit_replaces_all_images() {
    let mut messages = vec![Message::new(
        Role::User,
        vec![
            base64_image("QUJD"),
            ContentBlock::text("kept"),
            artifact_image("blob-2", 7),
        ],
    )];
    let replaced = limit_context_media(&mut messages, 0);
    assert_eq!(replaced, 2);
    assert_eq!(
        messages[0].content,
        vec![
            ContentBlock::text("[image omitted: image/png 3 bytes; ref inline]".to_string()),
            ContentBlock::text("kept"),
            ContentBlock::text("[image omitted: image/jpeg 7 bytes; ref blob-2]".to_string()),
        ]
    );
    assert_eq!(count_context_media(&messages), 0);
}

#[test]
fn limit_context_media_is_noop_when_under_budget() {
    let messages = vec![
        Message::new(Role::User, vec![base64_image("QUJD")]),
        Message::new(Role::User, vec![base64_image("REVG")]),
    ];
    let mut capped = messages.clone();
    assert_eq!(limit_context_media(&mut capped, 2), 0);
    assert_eq!(capped, messages);
    assert_eq!(limit_context_media(&mut capped, 10), 0);
    assert_eq!(capped, messages);
}

#[test]
fn legacy_image_blocks_in_session_lines_project_to_media_blocks() {
    let user_line = r#"{"id":"u1","v":2,"type":"message","message":{"role":"user","content":[{"type":"text","text":"look"},{"type":"image","media_type":"image/png","data":"QUJD"}]}}"#;
    let tool_line = r#"{"id":"t1","parentId":"u1","v":2,"type":"message","message":{"role":"tool","content":[{"type":"tool_result","tool_call_id":"call-1","tool_name":"read","content":[{"type":"image","media_type":"image/jpeg","data":"REVG"}],"is_error":false}]}}"#;
    let ParsedLine::Entry(user) = parse_entry_line(user_line).unwrap() else {
        panic!("expected entry");
    };
    let ParsedLine::Entry(tool) = parse_entry_line(tool_line).unwrap() else {
        panic!("expected entry");
    };
    let projected = project_messages(&[&user, &tool]).unwrap();
    assert_eq!(
        projected[0].content,
        vec![
            ContentBlock::text("look"),
            ContentBlock::image("image/png", "QUJD"),
        ]
    );
    assert_eq!(
        projected[1].content,
        vec![ContentBlock::tool_result(
            "call-1",
            Some("read".to_string()),
            vec![ContentBlock::image("image/jpeg", "REVG")],
            false,
        )]
    );
    // Legacy images serialize back out in the canonical `media` shape.
    let reserialized = serde_json::to_value(&user).unwrap();
    assert_eq!(
        reserialized["message"]["content"][1],
        serde_json::json!({
            "type": "media",
            "kind": "image",
            "media_type": "image/png",
            "source": {"type": "base64", "data": "QUJD"}
        })
    );
}

#[test]
fn limit_context_media_with_hysteresis_freezes_through_slack_and_batch_evicts_at_high_water() {
    let build = |count: usize| -> Vec<Message> {
        (0..count)
            .map(|i| Message::new(Role::User, vec![artifact_image(&format!("img-{i}"), 10)]))
            .collect()
    };

    assert_eq!(DEFAULT_MEDIA_HYSTERESIS_SLACK, 3);

    // 6th, 7th, and 8th images stay within high_water (5 + 3 = 8) so prev_omitted (0) stays frozen.
    for count in [5, 6, 7, 8] {
        let mut msgs = build(count);
        let omitted = limit_context_media_with_hysteresis(&mut msgs, 5, 3, 0, false);
        assert_eq!(omitted, 0, "count={count} must not evict");
        assert_eq!(count_context_media(&msgs), count);
    }

    // 9th image exceeds high_water (8) -> batch-evicts 4 oldest back down to 5 active.
    let mut nine = build(9);
    let omitted_9 = limit_context_media_with_hysteresis(&mut nine, 5, 3, 0, false);
    assert_eq!(omitted_9, 4);
    assert_eq!(count_context_media(&nine), 5);
    assert!(matches!(
        &nine[3].content[0],
        ContentBlock::Text { text } if text.contains("ref img-3")
    ));
    assert!(matches!(nine[4].content[0], ContentBlock::Media { .. }));

    // 10th, 11th, 12th images keep prev_omitted = 4 frozen (active = 6, 7, 8 <= 8).
    for count in [10, 11, 12] {
        let mut msgs = build(count);
        let omitted = limit_context_media_with_hysteresis(&mut msgs, 5, 3, 4, false);
        assert_eq!(omitted, 4, "count={count} must keep prev_omitted=4 frozen");
        assert_eq!(count_context_media(&msgs), count - 4);
    }

    // 13th image triggers next batch eviction down to 5 active (omitted = 8).
    let mut thirteen = build(13);
    let omitted_13 = limit_context_media_with_hysteresis(&mut thirteen, 5, 3, 4, false);
    assert_eq!(omitted_13, 8);
    assert_eq!(count_context_media(&thirteen), 5);
}

#[test]
fn limit_context_media_with_hysteresis_piggybacks_on_microcompact_and_handles_zero_cap() {
    let build = |count: usize| -> Vec<Message> {
        (0..count)
            .map(|i| Message::new(Role::User, vec![artifact_image(&format!("img-{i}"), 10)]))
            .collect()
    };

    // Piggybacking on a microcompact epoch evicts 7 down to 5 even though 7 <= high_water (8).
    let mut seven = build(7);
    let omitted = limit_context_media_with_hysteresis(&mut seven, 5, 3, 0, true);
    assert_eq!(omitted, 2);
    assert_eq!(count_context_media(&seven), 5);

    // Zero cap always omits all images immediately without underflow, even with slack > 0.
    let mut two = build(2);
    let omitted_zero = limit_context_media_with_hysteresis(&mut two, 0, 3, 0, false);
    assert_eq!(omitted_zero, 2);
    assert_eq!(count_context_media(&two), 0);

    // Never restores previously omitted images when count <= max_images + slack.
    let mut six = build(6);
    let kept_omitted = limit_context_media_with_hysteresis(&mut six, 5, 3, 4, false);
    assert_eq!(kept_omitted, 4);
    assert_eq!(count_context_media(&six), 2);
}
