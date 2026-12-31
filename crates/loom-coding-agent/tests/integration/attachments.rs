use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::stream;
use loom_artifacts::BlobStore;
use loom_coding_agent::artifacts::{FileBlobStore, sha256_hex};
use loom_coding_agent::attachments::build_input;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::repl::run_repl_with_lines;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, MediaKind, MediaSource, Message,
    ModelEvent, Role,
};
use loom_layout::WorkspaceLayout;
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

const PNG_BYTES: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn vision_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    }
}

fn text_only_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn text_of_build_input(input: &loom_core::AgentInput) -> String {
    input
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn build_input_turns_supported_at_path_into_artifact_media() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("pixel.png"), PNG_BYTES).unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));

    let input = build_input("describe @pixel.png please", dir.path(), &store).await;
    assert_eq!(input.content.len(), 2);
    assert_eq!(text_of_build_input(&input), "describe please");
    match &input.content[1] {
        ContentBlock::Media {
            kind,
            media_type,
            source,
            name,
        } => {
            assert_eq!(*kind, MediaKind::Image);
            assert_eq!(media_type, "image/png");
            assert_eq!(name.as_deref(), Some("pixel.png"));
            match source {
                MediaSource::Artifact(artifact) => {
                    assert_eq!(artifact.id, sha256_hex(PNG_BYTES));
                    let stored =
                        std::fs::read(dir.path().join(".loom/blobs").join(&artifact.id)).unwrap();
                    assert_eq!(stored, PNG_BYTES);
                    assert_eq!(
                        store.read(artifact, 0, usize::MAX).await.unwrap(),
                        PNG_BYTES
                    );
                }
                other => panic!("expected artifact source, got {other:?}"),
            }
        }
        other => panic!("expected media block, got {other:?}"),
    }
}

#[tokio::test]
async fn build_input_preserves_prompt_whitespace_around_attachment() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("pixel.png"), PNG_BYTES).unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));

    let prompt = "line one\n  indented  text @pixel.png\tand   more\nlast";
    let input = build_input(prompt, dir.path(), &store).await;
    assert_eq!(input.content.len(), 2);
    assert_eq!(
        text_of_build_input(&input),
        "line one\n  indented  text and   more\nlast"
    );
}

#[tokio::test]
async fn build_input_rejects_oversized_attachment_without_storing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("huge.png");
    let file = std::fs::File::create(&path).unwrap();
    // Sparse file with an oversized length so the test does not write 20 MiB.
    file.set_len(20 * 1024 * 1024 + 1).unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));

    let input = build_input("describe @huge.png", dir.path(), &store).await;
    assert_eq!(input.content.len(), 1, "got: {input:?}");
    let text = text_of_build_input(&input);
    assert!(text.contains("exceeds maximum size"), "got: {text}");
    assert!(
        !dir.path().join(".loom/blobs").exists(),
        "oversized attachment must not be stored"
    );
}

#[tokio::test]
async fn build_input_without_attachments_is_plain_text() {
    let dir = tempdir().unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));
    let input = build_input("  hello world  ", dir.path(), &store).await;
    assert_eq!(input.content, vec![ContentBlock::text("hello world")]);
    assert!(text_of_build_input(&input) == "hello world");
}

#[tokio::test]
async fn build_input_leaves_missing_or_unsupported_at_tokens_literal() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "plain").unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));
    let input = build_input(
        "check @missing.png and @notes.txt and @",
        dir.path(),
        &store,
    )
    .await;
    assert_eq!(
        input.content,
        vec![ContentBlock::text(
            "check @missing.png and @notes.txt and @"
        )]
    );
    assert!(
        !dir.path().join(".loom/blobs").exists(),
        "no blob should be written for literal tokens"
    );
}

#[tokio::test]
async fn repl_attachment_is_persisted_as_artifact_and_sent_as_base64() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("pixel.png"), PNG_BYTES).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("seen"),
    )]]));
    let session = CodingSession::builder(&workspace)
        .config(vision_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    let lines = stream::iter(vec!["look @pixel.png".to_string()]);
    run_repl_with_lines(session, lines, Vec::new())
        .await
        .unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one provider request expected");
    let user_message = requests[0]
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .expect("user message sent to provider");
    assert_eq!(user_message.content.len(), 2);
    assert_eq!(user_message.content[0], ContentBlock::text("look"));
    match &user_message.content[1] {
        ContentBlock::Media {
            media_type, source, ..
        } => {
            assert_eq!(media_type, "image/png");
            match source {
                MediaSource::Base64 { data } => {
                    assert_eq!(*data, STANDARD.encode(PNG_BYTES));
                }
                other => panic!("provider must see resolved base64, got {other:?}"),
            }
        }
        other => panic!("expected media block, got {other:?}"),
    }

    let store = FileBlobStore::for_layout(&loom_coding_agent::config::workspace_layout(&workspace));
    let session =
        loom_session::FileSessionStore::new(loom_coding_agent::session::sessions_dir(&workspace))
            .load(&session_id)
            .unwrap();
    let persisted_user = session
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            loom_session::EntryKind::Message { message }
                if message.role == Role::User
                    && message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::Media { .. })) =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("persisted user message with media");
    match &persisted_user.content[1] {
        ContentBlock::Media {
            source: MediaSource::Artifact(artifact),
            ..
        } => {
            assert_eq!(artifact.id, sha256_hex(PNG_BYTES));
            assert_eq!(
                store.read(artifact, 0, usize::MAX).await.unwrap(),
                PNG_BYTES
            );
        }
        other => panic!("session log must keep artifact reference, got {other:?}"),
    }
}

#[tokio::test]
async fn attachment_to_text_only_model_fails_before_provider_without_retry() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("pixel.png"), PNG_BYTES).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unreachable"),
    )]]));
    let mut session = CodingSession::builder(&workspace)
        .config(text_only_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = FileBlobStore::for_layout(&loom_coding_agent::config::workspace_layout(&workspace));
    let input = build_input("look @pixel.png", &workspace, &store).await;

    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(
        provider.requests().is_empty(),
        "media middleware must short-circuit before provider and retry"
    );
    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("error event");
    assert_eq!(error.kind, loom_core::ErrorKind::UnsupportedMedia);
    assert_eq!(error.phase, Some(loom_core::ErrorPhase::Setup));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. })),
        "media failure must not reach the retry middleware"
    );
}

struct Capture(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn repl_reports_attachment_error_without_sending_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let path = workspace.join("huge.png");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(20 * 1024 * 1024 + 1).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unreachable"),
    )]]));
    let session = CodingSession::builder(&workspace)
        .config(vision_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let buffer = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let lines = stream::iter(vec!["look @huge.png".to_string()]);
    run_repl_with_lines(session, lines, Capture(buffer.clone()))
        .await
        .unwrap();
    let output = String::from_utf8_lossy(&buffer.borrow()).into_owned();
    assert!(output.contains("error: attachment"), "{output}");
    assert!(output.contains("exceeds maximum size"), "{output}");
    assert!(
        provider.requests().is_empty(),
        "attachment errors must not be sent to the model as a prompt"
    );
}

#[tokio::test]
async fn build_input_rejects_corrupt_image_attachment() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("bad.png"), b"\x89PNG\r\n\x1a\nbroken").unwrap();
    let store = FileBlobStore::for_layout(&WorkspaceLayout::new(dir.path(), ".loom"));
    let input = build_input("inspect @bad.png", dir.path(), &store).await;
    let text = text_of_build_input(&input);
    assert!(text.contains("error: attachment"), "{text}");
    assert!(
        !dir.path().join(".loom/blobs").exists(),
        "corrupt image attachment must not be stored"
    );
}
