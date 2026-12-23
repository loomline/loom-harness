mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, estimate_messages_tokens};
use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, ContextItem, ContextTrust, Hook,
    IdentityRequestProjector, LoomError, MediaKind, MediaSource, Message, MessageProvenance,
    ModelEvent, ProjectionInput, RequestContext, RequestProjector, Role, SearchOutcome, StopReason,
    Toolkit,
};
use loom_runtime::{
    ContextHandleRef, HandleAccessPolicy, RuntimeHooks, S3BudgetConfig, ToolSearchIndex,
};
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

struct SecondaryCustomSearchIndex {
    calls: Arc<AtomicUsize>,
}

impl ToolSearchIndex for SecondaryCustomSearchIndex {
    fn search_and_activate(&self, toolkit: &Toolkit, query: &str, _limit: usize) -> SearchOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if query == "history-lookup" {
            let newly = if toolkit.activate_tool("context_search").unwrap_or(false) {
                vec!["context_search".to_string()]
            } else {
                Vec::new()
            };
            return SearchOutcome {
                matched_groups: Vec::new(),
                newly_active_tools: newly,
                matched_namespaces: Vec::new(),
                matched_tools: vec!["context_search".to_string()],
                total_matches: 1,
            };
        }
        SearchOutcome {
            matched_groups: Vec::new(),
            newly_active_tools: Vec::new(),
            matched_namespaces: Vec::new(),
            matched_tools: Vec::new(),
            total_matches: 0,
        }
    }
}

#[tokio::test]
async fn secondary_host_can_enable_replace_and_disable_context_tools_and_search_index() {
    // 1. Default in loom-runtime: context_read and context_search are disabled.
    let env = HostEnv::new();
    let default_session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    );
    assert!(
        !default_session
            .toolkit()
            .all_tools()
            .iter()
            .any(|t| t.name() == "context_read" || t.name() == "context_search"),
        "context tools must be opt-in in loom-runtime"
    );

    // 2. Enable context_read (with HandleAccessPolicy) + deferred context_search
    //    + custom ToolSearchIndex without loom-coding-agent.
    let search_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Step 1: call context_read on an unauthorized entry -> policy denies.
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "c1",
                "context_read",
                serde_json::json!({"handle": "entry:forbidden"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })],
        // Step 2: activate deferred context_search via custom ToolSearchIndex.
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "c2",
                "tool_search",
                serde_json::json!({"query": "history-lookup"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })],
        // Step 3: call newly activated context_search.
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "c3",
                "context_search",
                serde_json::json!({"query": "canary"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("all done"))],
    ]));

    let deny_entries: HandleAccessPolicy =
        Arc::new(|handle: &ContextHandleRef| matches!(handle, ContextHandleRef::Blob(_)));
    let hooks = RuntimeHooks::new()
        .with_context_read(true)
        .with_context_search(true)
        .with_handle_access_policy(deny_entries)
        .with_tool_search_index(Arc::new(SecondaryCustomSearchIndex {
            calls: Arc::clone(&search_calls),
        }));

    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );
    assert!(session.toolkit().is_tool_active("context_read"));
    assert!(!session.toolkit().is_tool_active("context_search"));
    assert!(session.toolkit().is_tool_active("tool_search"));

    let seeded = env
        .store
        .append(
            session.session_id(),
            EntryKind::Message {
                message: Message::user("secondary host canary fact"),
            },
        )
        .unwrap();

    let reason = session
        .run_turn("investigate", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(search_calls.load(Ordering::SeqCst), 1);
    assert!(session.toolkit().is_tool_active("context_search"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    // Verify c1 was denied by HandleAccessPolicy.
    let c1_denied = requests[1].messages.iter().flat_map(|m| &m.content).any(|b| {
        matches!(
            b,
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                content,
                ..
            } if tool_call_id == "c1"
                && content.iter().any(|c| matches!(c, ContentBlock::Text { text } if text.contains("access denied")))
        )
    });
    assert!(
        c1_denied,
        "HandleAccessPolicy must fail closed on unauthorized handle"
    );

    // Verify c3 returned the seeded entry handle via context_search.
    let c3_found = requests[3].messages.iter().flat_map(|m| &m.content).any(|b| {
        matches!(
            b,
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: false,
                content,
                ..
            } if tool_call_id == "c3"
                && content.iter().any(|c| matches!(c, ContentBlock::Text { text } if text.contains(&format!("entry:{}", seeded.id))))
        )
    });
    assert!(
        c3_found,
        "activated context_search must return seeded entry handle"
    );

    // 3. Disabling via config.disabled_tools suppresses enabled context tools.
    let mut disabled_cfg = host_config("host-model", Some("bypass"));
    disabled_cfg.disabled_tools = vec!["context_read".to_string(), "context_search".to_string()];
    let disabled_session = env.start(
        disabled_cfg,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new()
            .with_context_read(true)
            .with_context_search(true),
    );
    assert!(
        !disabled_session
            .toolkit()
            .all_tools()
            .iter()
            .any(|t| t.name() == "context_read" || t.name() == "context_search"),
        "disabled_tools must remove context_read and context_search"
    );
}
