use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::StreamExt;
use loom_artifacts::BlobStore;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{CompactionSettings, Config, MediaSettings};
use loom_coding_agent::media::MediaMiddleware;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorPhase, MediaKind, MediaSource, Message,
    Middleware, ModelEvent, ModelRequest, ModelStream, Role,
};
use loom_layout::WorkspaceLayout;
use loom_providers::{Modality, ModelCapabilities};
use loom_session::{EntryKind, SessionStore};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn capabilities(input_modalities: Vec<Modality>) -> ModelCapabilities {
    ModelCapabilities {
        context_window: 100_000,
        max_output_tokens: 8192,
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

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "test-model".to_string(),
        system: None,
        messages,
        tools: Vec::new(),
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

async fn run_middleware(
    middleware: &MediaMiddleware,
    request: ModelRequest,
) -> (Vec<ModelEvent>, Option<ModelRequest>) {
    let captured: Arc<Mutex<Option<ModelRequest>>> = Arc::new(Mutex::new(None));
    let next_captured = captured.clone();
    let next = loom_core::middleware::Next::new(
        loom_core::MiddlewarePoint::ModelCall,
        "media",
        1,
        move |req: ModelRequest| {
            *next_captured.lock().unwrap() = Some(req);
            Box::pin(async move {
                let stream: ModelStream =
                    Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                        Message::assistant_text("ok"),
                    )]));
                stream
            })
        },
    );
    let attempt = request.attempt.clone();
    let exec = loom_core::ExecutionRef::new("t", "a", "i");
    let ctrl = loom_core::ExecutionControl::new(attempt.cancel.clone());
    let ctx = loom_core::MiddlewareContext::new(
        &exec,
        &ctrl,
        Some(&attempt),
        loom_core::MiddlewarePoint::ModelCall,
        1,
    );
    let stream = middleware.model_call(&ctx, request, next).await;
    let events: Vec<ModelEvent> = stream.collect().await;
    let captured = captured.lock().unwrap().clone();
    (events, captured)
}

fn artifact_media(artifact: loom_core::ArtifactRef) -> ContentBlock {
    ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Artifact(artifact),
        name: Some("pixel.png".to_string()),
    }
}

#[tokio::test]
async fn media_middleware_resolves_top_level_and_nested_artifacts() {
    let dir = tempdir().unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));
    let artifact = store.put(b"png-bytes".to_vec()).await.unwrap();
    let middleware = MediaMiddleware::new(
        Arc::new(store),
        capabilities(vec![Modality::Text, Modality::Image]),
    );
    let messages = vec![
        Message::new(
            Role::User,
            vec![ContentBlock::text("hi"), artifact_media(artifact.clone())],
        ),
        Message::new(
            Role::Tool,
            vec![ContentBlock::tool_result(
                "call-1",
                Some("read".to_string()),
                vec![artifact_media(artifact.clone())],
                false,
            )],
        ),
    ];
    let mut req = request(messages);
    req.ephemeral_tail = vec![Message::new(Role::User, vec![artifact_media(artifact)])];
    let (events, captured) = run_middleware(&middleware, req).await;
    assert_eq!(
        events,
        vec![ModelEvent::Message(Message::assistant_text("ok"))]
    );
    let sent = captured.expect("downstream must be called");
    let expected = STANDARD.encode(b"png-bytes");
    match &sent.messages[0].content[1] {
        ContentBlock::Media {
            source: MediaSource::Base64 { data },
            ..
        } => assert_eq!(*data, expected),
        other => panic!("expected resolved base64, got {other:?}"),
    }
    match &sent.messages[1].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ContentBlock::Media {
                source: MediaSource::Base64 { data },
                ..
            } => assert_eq!(*data, expected),
            other => panic!("expected resolved nested base64, got {other:?}"),
        },
        other => panic!("expected tool result, got {other:?}"),
    }
    match &sent.ephemeral_tail[0].content[0] {
        ContentBlock::Media {
            source: MediaSource::Base64 { data },
            ..
        } => assert_eq!(*data, expected),
        other => panic!("expected resolved ephemeral_tail base64, got {other:?}"),
    }
}

#[tokio::test]
async fn media_middleware_rejects_unsupported_modality_with_single_error() {
    let dir = tempdir().unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));
    let artifact = store.put(b"png-bytes".to_vec()).await.unwrap();
    let middleware = MediaMiddleware::new(Arc::new(store), capabilities(vec![Modality::Text]));
    let messages = vec![Message::new(Role::User, vec![artifact_media(artifact)])];
    let (events, captured) = run_middleware(&middleware, request(messages)).await;
    assert!(captured.is_none(), "capability failure must not call next");
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, loom_core::ErrorKind::UnsupportedMedia);
            assert_eq!(error.phase, Some(ErrorPhase::Setup));
        }
        other => panic!("expected single error event, got {other:?}"),
    }
}

#[tokio::test]
async fn media_middleware_reports_missing_blob_as_single_error() {
    let dir = tempdir().unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));
    let missing = loom_core::ArtifactRef {
        id: "a".repeat(64),
        location: dir.path().display().to_string(),
        bytes: 10,
        sha256: None,
    };
    let middleware = MediaMiddleware::new(
        Arc::new(store),
        capabilities(vec![Modality::Text, Modality::Image]),
    );
    let messages = vec![Message::new(Role::User, vec![artifact_media(missing)])];
    let (events, captured) = run_middleware(&middleware, request(messages)).await;
    assert!(captured.is_none(), "resolution failure must not call next");
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, loom_core::ErrorKind::NotFound);
            assert_eq!(error.phase, Some(ErrorPhase::Setup));
        }
        other => panic!("expected single error event, got {other:?}"),
    }
}

fn vision_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    }
}

fn image_message(data: &str) -> Message {
    Message::new(Role::User, vec![ContentBlock::image("image/png", data)])
}

fn seed(store: &dyn SessionStore, id: &str, messages: &[Message]) {
    for message in messages {
        store
            .append(
                id,
                EntryKind::Message {
                    message: message.clone(),
                },
            )
            .unwrap();
    }
}

#[tokio::test]
async fn run_turn_caps_context_images_without_mutating_session_log() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = vision_config();
    config.media = MediaSettings {
        max_context_images: Some(1),
        media_hysteresis_slack: Some(0),
        read_max_image_bytes: None,
        read_max_image_dimension: None,
        read_max_image_base64_bytes: None,
    };
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    seed(
        store.as_ref(),
        &id,
        &[
            image_message("AAAA"),
            Message::assistant_text("a1"),
            image_message("BBBB"),
            Message::assistant_text("a2"),
            image_message("CCCC"),
            Message::assistant_text("a3"),
        ],
    );

    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let sent = &provider.requests()[0].messages;
    let mut media_data = Vec::new();
    let mut placeholders = Vec::new();
    for message in sent {
        for block in &message.content {
            match block {
                ContentBlock::Media {
                    source: MediaSource::Base64 { data },
                    ..
                } => media_data.push(data.clone()),
                ContentBlock::Text { text } if text.contains("image omitted") => {
                    placeholders.push(text.clone())
                }
                _ => {}
            }
        }
    }
    assert_eq!(media_data, vec!["CCCC".to_string()]);
    assert_eq!(placeholders.len(), 2, "{placeholders:?}");

    let persisted = store.load(&id).unwrap();
    let persisted_images = persisted
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } => Some(
                message
                    .content
                    .iter()
                    .filter(|block| {
                        matches!(
                            block,
                            ContentBlock::Media {
                                kind: MediaKind::Image,
                                ..
                            }
                        )
                    })
                    .count(),
            ),
            _ => None,
        })
        .sum::<usize>();
    assert_eq!(
        persisted_images, 3,
        "session log keeps every original image"
    );
}

#[tokio::test]
async fn overflow_compaction_materializes_artifact_media_in_retried_request() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let blob_store =
        FileBlobStore::for_layout(&loom_coding_agent::config::workspace_layout(&workspace));
    let artifact = blob_store.put(b"kept-image".to_vec()).await.unwrap();
    let media_message = Message::new(Role::User, vec![artifact_media(artifact)]);

    let mut config = vision_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(2),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(loom_core::LoomError::context_overflow(
            "context window exceeded",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "overflow summary",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "recovered answer",
        ))],
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    seed(
        store.as_ref(),
        &id,
        &[
            Message::user("u1"),
            Message::assistant_text("a1"),
            media_message.clone(),
            Message::assistant_text("a2"),
        ],
    );

    let reason = session
        .run_turn("u3", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1]
            .system
            .as_deref()
            .is_some_and(|system| system.contains("summarize"))
    );
    let retried = &requests[2].messages;
    assert_eq!(
        retried[0],
        Message::user("[compaction summary]\noverflow summary")
    );
    assert_eq!(retried[1].role, Role::User);
    match &retried[1].content[0] {
        ContentBlock::Media {
            source: MediaSource::Base64 { data },
            ..
        } => assert_eq!(*data, STANDARD.encode(b"kept-image")),
        other => panic!("compacted request must contain resolved base64, got {other:?}"),
    }
    assert_eq!(retried[2], Message::assistant_text("a2"));
    assert_eq!(retried[3], Message::user("u3"));
}
