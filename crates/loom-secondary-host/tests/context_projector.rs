mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, estimate_messages_tokens};
use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, ContextItem, ContextTrust, Hook,
    IdentityRequestProjector, LoomError, MediaKind, MediaSource, Message, MessageProvenance,
    ModelEvent, ProjectionInput, RequestContext, RequestProjector, Role, SearchOutcome, StopReason,
    Tool, ToolContext, ToolResult, Toolkit,
};
use loom_runtime::{
    ContextHandleRef, FailureLoopConfig, HandleAccessPolicy, ProvenanceFormatter, RuntimeHooks,
    S3BudgetConfig, ToolSearchIndex,
};
use loom_session::{EntryKind, count_context_media};
use loom_testing::ScriptedProvider;
use support::{HostEnv, host_config};

struct TaggingProjector {
    calls: Arc<AtomicUsize>,
}

impl RequestProjector for TaggingProjector {
    fn project(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &ProjectionInput<'_>,
    ) -> Result<Vec<Message>, LoomError> {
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
    let session_store = session.store();
    for label in ["img-1", "img-2"] {
        session_store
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
        _ctx: &loom_core::ReadonlyContext,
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
        .with_s3_budget(S3BudgetConfig::new(150, 100))
        .without_provenance_formatter();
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
            .without_s3_budget()
            .without_provenance_formatter(),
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

    let seeded = session
        .store()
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

struct CustomPrefixProvenanceFormatter {
    prefix: &'static str,
}

impl ProvenanceFormatter for CustomPrefixProvenanceFormatter {
    fn format_s3_message(&self, message: &mut Message) {
        for block in &mut message.content {
            if let ContentBlock::Text { text } = block {
                *text = format!("{}{text}", self.prefix);
            }
        }
    }
}

struct SecondaryS3ItemHook {
    text: &'static str,
}

#[async_trait]
impl Hook for SecondaryS3ItemHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(vec![ContextItem::new(
            vec![ContentBlock::text(self.text)],
            MessageProvenance {
                source: "secondary:mem".to_string(),
                trust: ContextTrust::Untrusted,
                kind: "retrieval".to_string(),
            },
        )])
    }
}

struct FailingProbeTool;

#[async_trait]
impl Tool for FailingProbeTool {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "always returns an error"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> loom_core::ToolAnnotations {
        loom_core::ToolAnnotations {
            read_only_hint: true,
            ..Default::default()
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::error("probe failed")
    }
}

fn s3_text(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn secondary_host_can_replace_or_disable_provenance_formatter_and_loop_guard_without_coding_agent()
 {
    // 1. Replace ProvenanceFormatter with a custom host formatter.
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_hook(Arc::new(SecondaryS3ItemHook { text: "payload" }))
        .with_provenance_formatter(Arc::new(CustomPrefixProvenanceFormatter {
            prefix: "[custom-host] ",
        }));
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );
    session
        .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        s3_text(&provider.requests()[0].ephemeral_tail[0]),
        "[custom-host] payload"
    );

    // 2. Disable ProvenanceFormatter live -> raw S3 text passes through unwrapped.
    session.set_provenance_formatter(None);
    assert!(session.provenance_formatter().is_none());
    session
        .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        s3_text(&provider.requests()[1].ephemeral_tail[0]),
        "payload"
    );

    // 3. Disable FailureLoopGuard via RuntimeHooks::without_loop_guard() -> 2 identical
    //    errors produce zero loop-guard S3 nudges.
    let call_probe = |id: &str| {
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(id, "probe", serde_json::json!({}))],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })]
    };
    let provider_no_loop = Arc::new(ScriptedProvider::new(vec![
        call_probe("c1"),
        call_probe("c2"),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut no_loop_session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider_no_loop.clone()),
        env.options(),
        RuntimeHooks::new()
            .with_tool(Arc::new(FailingProbeTool))
            .without_loop_guard()
            .without_error_evidence()
            .without_provenance_formatter(),
    );
    assert!(!no_loop_session.loop_guard().enabled);
    no_loop_session
        .run_turn("run probe", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    for req in provider_no_loop.requests() {
        assert!(
            req.ephemeral_tail.is_empty(),
            "disabled loop guard must emit no S3 items: {:?}",
            req.ephemeral_tail
        );
    }

    // 4. Customize FailureLoopConfig (error_threshold = 3) -> silent at 2 errors,
    //    fires at 3 errors.
    let provider_custom_loop = Arc::new(ScriptedProvider::new(vec![
        call_probe("k1"),
        call_probe("k2"),
        call_probe("k3"),
        vec![ModelEvent::Message(Message::assistant_text("adjusted"))],
    ]));
    let mut custom_loop_session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider_custom_loop.clone()),
        env.options(),
        RuntimeHooks::new()
            .with_tool(Arc::new(FailingProbeTool))
            .without_error_evidence()
            .with_loop_guard(FailureLoopConfig::default().with_error_threshold(3)),
    );
    assert_eq!(custom_loop_session.loop_guard().error_threshold, 3);
    custom_loop_session
        .run_turn("run custom probe", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let reqs = provider_custom_loop.requests();
    assert_eq!(reqs.len(), 4);
    assert!(reqs[2].ephemeral_tail.is_empty(), "silent at 2 errors");
    assert_eq!(reqs[3].ephemeral_tail.len(), 1, "fires at 3 errors");
    let nudge = s3_text(&reqs[3].ephemeral_tail[0]);
    assert!(nudge.contains("3 consecutive times"), "{nudge}");
    assert!(
        nudge.starts_with(
            "[context-item source=\"runtime:loop_guard\" trust=\"trusted\" kind=\"loop_guard\"]\n"
        ),
        "{nudge}"
    );
}

#[tokio::test]
async fn secondary_host_observes_enriched_context_report_and_controls_hard_input_limit() {
    use loom_core::{PromptSection, Usage};
    use loom_runtime::PromptParts;

    let env = HostEnv::new();
    let mut reply_msg = Message::assistant_text("ok");
    reply_msg.usage = Some(Usage {
        input_tokens: 200,
        output_tokens: 10,
        cache_read_input_tokens: Some(600),
        cache_creation_input_tokens: Some(200),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        reasoning_tokens: None,
        budget_units: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        reply_msg,
    )]]));

    let mut cfg = host_config("host-tight", Some("bypass"));
    let model = &mut cfg.providers.get_mut("host-openai").unwrap().models[0];
    model.context_window = Some(1_000);
    model.max_output_tokens = Some(200);

    // 1. Default hard_input_limit=true fails closed on oversized S0 without calling provider.
    let oversized_s0 = "S".repeat(1_200 * CHARS_PER_TOKEN_ESTIMATE);
    let mut guarded_session = env.start(
        cfg.clone(),
        "host-tight",
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new().with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            oversized_s0.clone(),
        ))),
    );
    let reason = guarded_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider.requests().is_empty());

    // 2. Secondary host can disable hard_input_limit and inspect enriched ContextReport telemetry.
    let mut unguarded_session = env.start(
        cfg,
        "host-tight",
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new()
            .without_hard_input_limit()
            .with_hook(Arc::new(OversizedS3Hook { tokens: 50 }))
            .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
                "role",
                "Role",
                oversized_s0,
            ))),
    );
    let reason2 = unguarded_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason2, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);

    let report = unguarded_session
        .last_context_report()
        .expect("enriched report");
    assert_eq!(
        report.total_estimated_tokens,
        report.s0_estimated_tokens
            + report.s1_estimated_tokens
            + report.s2_estimated_tokens
            + report.s3_estimated_tokens
    );
    assert_eq!(report.input_limit, Some(288));
    assert_eq!(report.soft_limit, Some(244));
    assert_eq!(report.s3_sources, vec!["secondary:context".to_string()]);
    assert!(report.cold_start_or_ttl);
    assert_eq!(report.prefix_lcp_ratio, None);
    assert_eq!(report.input_tokens, Some(200));
    assert_eq!(report.cache_read_tokens, Some(600));
    assert_eq!(report.cache_write_tokens, Some(200));
    assert!((report.cache_hit_ratio.unwrap() - 0.6).abs() < 1e-9);
}

#[derive(Clone)]
struct BatchTool {
    name: &'static str,
    body: String,
}

#[async_trait]
impl Tool for BatchTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "returns deterministic payload"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> loom_core::ToolAnnotations {
        loom_core::ToolAnnotations {
            read_only_hint: true,
            ..Default::default()
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.body.clone())
    }
}

#[tokio::test]
async fn secondary_host_keeps_prefix_immutable_across_many_batches_and_evicts_media_in_batch() {
    let env = HostEnv::new();
    let mut responses = Vec::new();
    for i in 0..22 {
        responses.push(vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                format!("batch-{i}"),
                "read_chunk",
                serde_json::json!({}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })]);
    }
    responses.push(vec![ModelEvent::Message(Message::assistant_text(
        "batches done",
    ))]);
    for i in 1..=9 {
        responses.push(vec![ModelEvent::Message(Message::assistant_text(format!(
            "seen-{i}"
        )))]);
    }
    let provider = Arc::new(ScriptedProvider::new(responses));

    let mut cfg = host_config("host-model", Some("bypass"));
    let model = &mut cfg.providers.get_mut("host-openai").unwrap().models[0];
    // Set context window low enough that 22 batches exceed soft_limit (0.85 * input_limit)
    // while remaining under hard input_limit so default immutable-prefix behavior is proven.
    model.context_window = Some(10_000);
    model.max_output_tokens = Some(1_000);

    let mut session = env.start(
        cfg,
        "host-model",
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new()
            .with_tool(Arc::new(BatchTool {
                name: "read_chunk",
                body: "x".repeat(1_200),
            }))
            .without_hard_input_limit(),
    );

    let reason = session
        .run_turn("run batches", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        session.context_epoch(),
        1,
        "22 tool batches must produce zero automatic microcompact epoch switches by default"
    );

    // Send 9 images sequentially: images 1..8 stay in epoch 1 (high_water = 5 + 3 = 8);
    // image 9 batch-evicts the 4 oldest in exactly ONE epoch switch.
    for i in 1..=8 {
        session
            .run_turn(
                AgentInput::new(image_message(&format!("img-{i}")).content),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            session.context_epoch(),
            1,
            "image {i} within hysteresis slack must not bump context_epoch"
        );
        assert_eq!(
            session.last_context_report().unwrap().omitted_media_count,
            0
        );
    }

    session
        .run_turn(
            AgentInput::new(image_message("img-9").content),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let r9 = session.last_context_report().unwrap();
    assert_eq!(r9.context_epoch, 2);
    assert_eq!(
        r9.epoch_switch_reason,
        Some(loom_runtime::EpochSwitchReason::Microcompact)
    );
    assert_eq!(r9.omitted_media_count, 4);
    assert_eq!(
        count_context_media(&provider.requests().last().unwrap().messages),
        5
    );
}

#[tokio::test]
async fn secondary_host_can_opt_in_to_auto_pressure_and_idle_ttl_without_coding_agent() {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    let env = HostEnv::new();
    let clock = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock);
    let mut responses = Vec::new();
    for i in 0..7 {
        responses.push(vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                format!("c-{i}"),
                "big_read",
                serde_json::json!({}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })]);
    }
    responses.push(vec![ModelEvent::Message(Message::assistant_text("done"))]);
    responses.push(vec![ModelEvent::Message(Message::assistant_text(
        "after idle",
    ))]);
    let provider = Arc::new(ScriptedProvider::new(responses));

    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(BatchTool {
            name: "big_read",
            body: "B".repeat(4_000),
        }))
        .with_microcompact_config(
            loom_session::MicroCompactionConfig {
                keep_batches: 5,
                max_tool_result_chars: 200,
                min_savings_tokens: 500,
                ..loom_session::MicroCompactionConfig::default()
            }
            .with_auto_pressure_enabled(true),
        )
        .with_idle_cache_ttl(Some(Duration::from_secs(60)))
        .with_projector_clock(Arc::new(move || *clock_reader.lock().unwrap()));

    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider),
        env.options(),
        hooks,
    );
    session
        .run_turn("work", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.context_epoch(), 1);

    // Advance past opted-in idle TTL -> triggers microcompact epoch switch.
    *clock.lock().unwrap() += Duration::from_secs(120);
    session
        .run_turn("resume", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let report = session.last_context_report().unwrap();
    assert_eq!(report.context_epoch, 2);
    assert_eq!(
        report.epoch_switch_reason,
        Some(loom_runtime::EpochSwitchReason::Microcompact)
    );
    assert!(report.microcompacted_count >= 1);
}
