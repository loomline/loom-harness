use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::ArtifactRef;
use loom_core::LoomError;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::ModelEvent;
use loom_core::hooks::Hook;
use loom_core::message::{AgentInput, ContentBlock, MediaKind, MediaSource, Message, Role};
use loom_testing::ScriptedProvider;

fn assert_roundtrip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_value(value).unwrap();
    let back: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(&back, value, "roundtrip failed for {json}");
}

#[test]
fn media_blocks_roundtrip_for_every_kind_and_source() {
    let blocks = vec![
        ContentBlock::image("image/png", "YWJj"),
        ContentBlock::media(
            MediaKind::Audio,
            "audio/mpeg",
            MediaSource::Url {
                url: "https://example.com/a.mp3".into(),
            },
        ),
        ContentBlock::media(
            MediaKind::Video,
            "video/mp4",
            MediaSource::Base64 {
                data: "AAAA".into(),
            },
        ),
        ContentBlock::Media {
            kind: MediaKind::File,
            media_type: "application/pdf".into(),
            source: MediaSource::Artifact(ArtifactRef {
                id: "blob-1".into(),
                location: "file:///blobs/blob-1".into(),
                bytes: 42,
                sha256: Some("deadbeef".into()),
            }),
            name: Some("report.pdf".into()),
        },
    ];
    for block in &blocks {
        assert_roundtrip(block);
    }

    let v = serde_json::to_value(&blocks[0]).unwrap();
    assert_eq!(
        v,
        json!({
            "type": "media",
            "kind": "image",
            "media_type": "image/png",
            "source": {"type": "base64", "data": "YWJj"}
        })
    );
    let v = serde_json::to_value(&blocks[1]).unwrap();
    assert_eq!(
        v,
        json!({
            "type": "media",
            "kind": "audio",
            "media_type": "audio/mpeg",
            "source": {"type": "url", "url": "https://example.com/a.mp3"}
        })
    );
    // Artifact source flattens the ArtifactRef fields alongside its type tag.
    let v = serde_json::to_value(&blocks[3]).unwrap();
    assert_eq!(
        v,
        json!({
            "type": "media",
            "kind": "file",
            "media_type": "application/pdf",
            "source": {
                "type": "artifact",
                "id": "blob-1",
                "location": "file:///blobs/blob-1",
                "bytes": 42,
                "sha256": "deadbeef"
            },
            "name": "report.pdf"
        })
    );
    let no_sha = ContentBlock::media(
        MediaKind::File,
        "text/plain",
        MediaSource::Artifact(ArtifactRef {
            id: "b2".into(),
            location: "mem://b2".into(),
            bytes: 1,
            sha256: None,
        }),
    );
    let v = serde_json::to_value(&no_sha).unwrap();
    assert!(v["source"].get("sha256").is_none());
    assert_roundtrip(&no_sha);
}

#[test]
fn legacy_image_block_deserializes_to_media() {
    let legacy = json!({"type": "image", "media_type": "image/png", "data": "YWJj"});
    let block: ContentBlock = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(block, ContentBlock::image("image/png", "YWJj"));
    assert_eq!(
        block,
        ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".into(),
            source: MediaSource::Base64 {
                data: "YWJj".into()
            },
            name: None,
        }
    );
    // Re-serialization uses the canonical media shape.
    assert_eq!(
        serde_json::to_value(&block).unwrap(),
        json!({
            "type": "media",
            "kind": "image",
            "media_type": "image/png",
            "source": {"type": "base64", "data": "YWJj"}
        })
    );
}

#[test]
fn legacy_image_inside_tool_result_and_message_normalizes() {
    let tool_result = json!({
        "type": "tool_result",
        "tool_call_id": "c1",
        "tool_name": "read",
        "content": [
            {"type": "text", "text": "see image"},
            {"type": "image", "media_type": "image/jpeg", "data": "QUJD"}
        ],
        "is_error": false
    });
    let block: ContentBlock = serde_json::from_value(tool_result).unwrap();
    match &block {
        ContentBlock::ToolResult { content, .. } => {
            assert_eq!(content[0], ContentBlock::text("see image"));
            assert_eq!(content[1], ContentBlock::image("image/jpeg", "QUJD"));
        }
        other => panic!("expected tool result, got {other:?}"),
    }

    let message = json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "look"},
            {"type": "image", "media_type": "image/png", "data": "QQ=="}
        ]
    });
    let message: Message = serde_json::from_value(message).unwrap();
    assert_eq!(message.role, Role::User);
    assert_eq!(message.content[1], ContentBlock::image("image/png", "QQ=="));
    assert_roundtrip(&message);

    let input: AgentInput = serde_json::from_value(json!({
        "content": [
            {"type": "text", "text": "attach"},
            {"type": "image", "media_type": "image/png", "data": "Qg=="}
        ]
    }))
    .unwrap();
    assert_eq!(input.content[1], ContentBlock::image("image/png", "Qg=="));
    assert_roundtrip(&input);
}

#[test]
fn agent_input_conversions_and_helpers() {
    assert!(AgentInput::new(vec![]).is_empty());
    assert!(AgentInput::default().is_empty());
    let text = AgentInput::text("hello");
    assert!(!text.is_empty());
    assert_eq!(text.content, vec![ContentBlock::text("hello")]);
    assert_eq!(AgentInput::from("hello"), text);
    assert_eq!(AgentInput::from("hello".to_string()), text);
    let user = text.to_user_message();
    assert_eq!(user.role, Role::User);
    assert_eq!(user.content, text.content);

    let blocks = vec![
        ContentBlock::text("see"),
        ContentBlock::image("image/png", "QQ=="),
    ];
    let input: AgentInput = blocks.clone().into();
    assert_eq!(input.content, blocks);
    let from_message: AgentInput = Message::new(Role::User, blocks.clone()).into();
    assert_eq!(from_message.content, blocks);
}

#[derive(Default)]
struct RecordingTransformHook {
    seen: Mutex<Vec<Vec<ContentBlock>>>,
}

#[async_trait]
impl Hook for RecordingTransformHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        self.seen.lock().unwrap().push(input.content.clone());
        input.content.push(ContentBlock::hint("hooked"));
        Ok(())
    }
}

#[test]
fn content_blocks_flow_through_transform_input_transcript_and_steering() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let hook = Arc::new(RecordingTransformHook::default());
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(hook.clone())
        .build();

    let input = AgentInput::new(vec![
        ContentBlock::text("describe"),
        ContentBlock::image("image/png", "QUJD"),
    ]);
    let cancel = CancellationToken::new();
    let (run, steer) = agent.start(vec![], input, cancel).unwrap();
    assert!(steer.steer(AgentInput::new(vec![
        ContentBlock::text("steered"),
        ContentBlock::media(
            MediaKind::File,
            "text/plain",
            MediaSource::Url {
                url: "https://example.com/file.txt".into(),
            },
        ),
    ])));
    let events: Vec<_> = block_on(run.collect());
    assert!(events.iter().any(|event| matches!(
        event,
        loom_core::AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        }
    )));

    // Hook saw both the initial input and the steered input, appending a hint
    // block to each.
    let seen = hook.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0],
        vec![
            ContentBlock::text("describe"),
            ContentBlock::image("image/png", "QUJD")
        ]
    );
    assert_eq!(seen[1][0], ContentBlock::text("steered"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first_user = &requests[0].messages[0];
    assert_eq!(first_user.role, Role::User);
    assert_eq!(
        first_user.content,
        vec![
            ContentBlock::text("describe"),
            ContentBlock::image("image/png", "QUJD"),
            ContentBlock::hint("hooked")
        ]
    );
    let steered = requests[1].messages.last().unwrap();
    assert_eq!(steered.role, Role::User);
    assert_eq!(steered.content[0], ContentBlock::text("steered"));
    assert!(matches!(
        &steered.content[1],
        ContentBlock::Media {
            kind: MediaKind::File,
            source: MediaSource::Url { .. },
            ..
        }
    ));
    assert_eq!(steered.content[2], ContentBlock::hint("hooked"));
}

#[test]
fn steer_handle_stores_media_inputs_and_closes() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let agent = Agent::builder(provider, "m").build();
    let (run, steer) = agent
        .start(vec![], "start", CancellationToken::new())
        .unwrap();
    assert!(steer.steer("plain"));
    assert!(steer.steer(AgentInput::new(vec![ContentBlock::image(
        "image/png",
        "QQ==",
    )])));
    steer.close();
    assert!(!steer.steer("rejected"));
    let drained = steer.drain_undelivered();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0], AgentInput::text("plain"));
    assert_eq!(
        drained[1].content,
        vec![ContentBlock::image("image/png", "QQ==")]
    );
    assert!(steer.drain_undelivered().is_empty());
    drop(run);
    let _ = Value::Null;
}
