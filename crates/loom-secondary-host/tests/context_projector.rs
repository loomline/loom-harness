mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, IdentityRequestProjector,
    LoomError, MediaKind, MediaSource, Message, ModelEvent, ProjectionInput, RequestProjector,
    Role,
};
use loom_runtime::RuntimeHooks;
use loom_session::{EntryKind, SessionStore, count_context_media};
use loom_testing::ScriptedProvider;
use support::{HostEnv, host_config};

struct TaggingProjector {
    calls: Arc<AtomicUsize>,
}

impl RequestProjector for TaggingProjector {
    fn project(&self, input: &ProjectionInput<'_>) -> Result<Vec<Message>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out = input.messages.to_vec();
        out.push(Message::user("[custom-projector-marker]"));
        Ok(out)
    }
}

fn image_message(label: &str) -> Message {
    Message::new(
        Role::User,
        vec![
            ContentBlock::text(label),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Base64 {
                    data: "AAAA".to_string(),
                },
                name: None,
            },
        ],
    )
}

#[tokio::test]
async fn secondary_host_can_replace_request_projector_without_coding_agent() {
    let env = HostEnv::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let hooks = RuntimeHooks::new().with_request_projector(Arc::new(TaggingProjector {
        calls: calls.clone(),
    }));
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let req = &provider.requests()[0];
    assert!(req.messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text } if text == "[custom-projector-marker]"))
    }));
    // Default runtime projector did not run when replaced by the host.
    assert!(session.last_context_report().is_none());
    assert_eq!(session.context_epoch(), 0);
}

#[tokio::test]
async fn secondary_host_can_disable_runtime_projection_with_identity_projector() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut config = host_config("host-model", Some("bypass"));
    config.media.max_context_images = Some(1);
    let hooks = RuntimeHooks::new().with_request_projector(Arc::new(IdentityRequestProjector));
    let mut session = env.start(
        config,
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );

    // Seed two image messages plus send a third; with IdentityRequestProjector
    // installed, runtime media capping is completely disabled so all 3 images
    // pass through unchanged.
    for label in ["img-1", "img-2"] {
        env.store
            .append(
                session.session_id(),
                EntryKind::Message {
                    message: image_message(label),
                },
            )
            .unwrap();
    }

    let reason = session
        .run_turn(
            AgentInput::new(image_message("img-3").content),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(count_context_media(&provider.requests()[0].messages), 3);
    assert!(session.last_context_report().is_none());
}
