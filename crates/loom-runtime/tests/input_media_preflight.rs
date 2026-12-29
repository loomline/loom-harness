//! Regression tests proving `RuntimeSession` validates incoming prompt media
//! before committing `EntryKind::Message` to the session log.

mod session_support;

use std::sync::Arc;

use loom_artifacts::BlobStore;
use loom_core::{AgentInput, ArtifactRef, ContentBlock, ErrorKind, MediaKind, MediaSource, Role};
use loom_providers::{ANTHROPIC_MEDIA_LIMITS, OPENAI_MEDIA_LIMITS};
use loom_runtime::media::preflight_validate_input_media;
use loom_runtime::{RuntimeConfig, RuntimeHooks};
use loom_session::{EntryKind, SessionStore};
use loom_testing::{MemoryBlobStore, ScriptedProvider};
use session_support::TestEnv;

#[tokio::test]
async fn preflight_rejects_empty_missing_oversized_and_unsupported_media() {
    let store = MemoryBlobStore::new();

    // Missing artifact
    let missing = AgentInput::new(vec![ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Artifact(ArtifactRef {
            id: "missing".to_string(),
            location: "memory://missing".to_string(),
            bytes: 16,
            sha256: None,
        }),
        name: Some("missing.png".to_string()),
    }]);
    let err = preflight_validate_input_media(&missing, &store, ANTHROPIC_MEDIA_LIMITS)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);

    // Oversized image for Anthropic 5 MiB limit (spoofed artifact.bytes = 100)
    let big_bytes = vec![0x42u8; ANTHROPIC_MEDIA_LIMITS.max_image_bytes + 1];
    let mut big_ref = store.put(big_bytes).await.unwrap();
    big_ref.bytes = 100;
    let big_input = AgentInput::new(vec![ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Artifact(big_ref),
        name: Some("big.png".to_string()),
    }]);
    let err = preflight_validate_input_media(&big_input, &store, ANTHROPIC_MEDIA_LIMITS)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert!(err.message.contains("exceeds maximum size"));

    // PDF rejected on OpenAI limits, accepted on Anthropic limits
    let pdf_ref = store.put(b"%PDF-1.4\n%%EOF".to_vec()).await.unwrap();
    let pdf_input = AgentInput::new(vec![ContentBlock::Media {
        kind: MediaKind::File,
        media_type: "application/pdf".to_string(),
        source: MediaSource::Artifact(pdf_ref),
        name: Some("doc.pdf".to_string()),
    }]);
    assert!(
        preflight_validate_input_media(&pdf_input, &store, ANTHROPIC_MEDIA_LIMITS)
            .await
            .is_ok()
    );
    let err = preflight_validate_input_media(&pdf_input, &store, OPENAI_MEDIA_LIMITS)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);

    // Empty artifact rejected
    let empty_ref = store.put(Vec::new()).await.unwrap();
    let empty_input = AgentInput::new(vec![ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Artifact(empty_ref),
        name: Some("empty.png".to_string()),
    }]);
    let err = preflight_validate_input_media(&empty_input, &store, ANTHROPIC_MEDIA_LIMITS)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
}

#[tokio::test]
async fn run_turn_does_not_persist_poisoned_media_message_to_session_log() {
    let env = TestEnv::new();
    let config = RuntimeConfig {
        provider: Some("openai".to_string()),
        model: Some("gpt-4o".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = env.start(config, "gpt-4o", Some(provider), RuntimeHooks::default());
    let session_id = session.session_id().to_string();

    let pdf_ref = env.blob.put(b"%PDF-1.4\n%%EOF".to_vec()).await.unwrap();
    let bad_input = AgentInput::new(vec![
        ContentBlock::text("summarize this"),
        ContentBlock::Media {
            kind: MediaKind::File,
            media_type: "application/pdf".to_string(),
            source: MediaSource::Artifact(pdf_ref),
            name: Some("doc.pdf".to_string()),
        },
    ]);
    let err = session
        .run_turn(bad_input, loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);

    let loaded = env.store.load(&session_id).unwrap();
    let has_user_message = loaded.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::Message { message } if message.role == Role::User
        )
    });
    assert!(
        !has_user_message,
        "invalid media must never be written to the session log"
    );
}
