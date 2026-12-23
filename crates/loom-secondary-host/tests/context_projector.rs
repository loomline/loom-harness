mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, estimate_messages_tokens};
use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, ContextItem, ContextTrust, Hook,
    IdentityRequestProjector, LoomError, MediaKind, MediaSource, Message, MessageProvenance,
    ModelEvent, ProjectionInput, RequestContext, RequestProjector, Role,
};
use loom_runtime::{RuntimeHooks, S3BudgetConfig};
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

struct OversizedS3Hook {
    tokens: usize,
}

#[async_trait]
impl Hook for OversizedS3Hook {
    async fn request_context(
        &self,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text(
                    "x".repeat(self.tokens * CHARS_PER_TOKEN_ESTIMATE),
                )],
                MessageProvenance {
                    source: "secondary:context".to_string(),
                    trust: ContextTrust::Untrusted,
                    kind: "retrieval".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_RETRIEVAL),
        ])
    }
}

#[tokio::test]
async fn secondary_host_can_customize_and_disable_s3_budget_gate_without_coding_agent() {
    // 1. Custom tight budget (150 max tokens, 100 retrieval tokens).
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_hook(Arc::new(OversizedS3Hook { tokens: 500 }))
        .with_s3_budget(S3BudgetConfig::new(150, 100));
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );
    assert_eq!(session.s3_budget(), S3BudgetConfig::new(150, 100));

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        estimate_messages_tokens(&provider.requests()[0].ephemeral_tail),
        100,
        "custom retrieval sub-budget should cap S3 retrieval item at 100 tokens"
    );
    let report = session.last_context_report().unwrap();
    assert_eq!(report.s3_estimated_tokens, 100);
    assert_eq!(report.s3_trimmed_count, 1);
    assert_eq!(report.s3_dropped_count, 0);

    // 2. Disable S3 budgeting live on the session -> full 500-token item passes through.
    session.set_s3_budget(S3BudgetConfig::disabled());
    assert!(!session.s3_budget().enabled);
    let reason = session
        .run_turn("hello again", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        estimate_messages_tokens(&provider.requests()[1].ephemeral_tail),
        500,
        "disabled S3BudgetGate must pass ephemeral_tail through untouched"
    );
    let report2 = session.last_context_report().unwrap();
    assert_eq!(report2.s3_estimated_tokens, 500);
    assert_eq!(report2.s3_trimmed_count, 0);
    assert_eq!(report2.s3_dropped_count, 0);

    // 3. Construct with `RuntimeHooks::without_s3_budget()` directly.
    let provider3 = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut disabled_session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider3.clone()),
        env.options(),
        RuntimeHooks::new()
            .with_hook(Arc::new(OversizedS3Hook { tokens: 3_000 }))
            .without_s3_budget(),
    );
    disabled_session
        .run_turn("bypass s3", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        estimate_messages_tokens(&provider3.requests()[0].ephemeral_tail),
        3_000
    );
}
