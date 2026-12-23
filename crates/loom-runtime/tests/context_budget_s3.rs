mod session_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::CHARS_PER_TOKEN_ESTIMATE;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, CompactionOutcome, CompactionTrigger,
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, Message, MessageProvenance,
    ModelEvent, RequestContext, Role, StopReason, Tool, ToolContext, ToolResult, Usage,
};
use loom_runtime::{
    CompactionSettings, ContextReport, ContextReportObserver, EpochSwitchReason, RuntimeHooks,
    S3BudgetConfig, deterministic_session_cache_key,
};
use loom_session::{EntryKind, Summarizer, record_usage};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, TestTool, bypass_config};

struct RecordingObserver {
    reports: Mutex<Vec<ContextReport>>,
}

impl RecordingObserver {
    fn new() -> Self {
        Self {
            reports: Mutex::new(Vec::new()),
        }
    }

    fn reports(&self) -> Vec<ContextReport> {
        self.reports.lock().unwrap().clone()
    }
}

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.reports.lock().unwrap().push(report.clone());
    }
}

struct StubSummarizer;

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("proactive summary".to_string())
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_text_with_usage(text: &str, input_tokens: u64) -> Vec<ModelEvent> {
    let mut msg = Message::assistant_text(text);
    msg.usage = Some(Usage {
        input_tokens,
        output_tokens: 10,
        ..Usage::default()
    });
    vec![ModelEvent::Message(msg)]
}

fn assistant_call_with_usage(
    id: &str,
    name: &str,
    args: Value,
    input_tokens: u64,
) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, args)],
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage {
            input_tokens,
            output_tokens: 10,
            ..Usage::default()
        }),
        provider: None,
        model: None,
        provenance: None,
    })]
}

fn tokens_text(tokens: usize, fill: char) -> String {
    fill.to_string()
        .repeat(tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE))
}

fn prov(source: &str, kind: &str) -> MessageProvenance {
    MessageProvenance {
        source: source.to_string(),
        trust: ContextTrust::Untrusted,
        kind: kind.to_string(),
    }
}

fn text_of(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test]
async fn oversized_tool_output_triggers_proactive_compaction_despite_small_prior_usage() {
    let env = TestEnv::new();
    // Turn 1: model calls `giant_tool` with tiny reported usage (50 tokens).
    // Tool returns ~2,500 tokens. On Turn 2, proactive compaction MUST fire
    // BEFORE hitting the provider (context_window=2_000, reserve=0.2 ->
    // input_limit=1_600) even though prior usage was only 50 tokens!
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call_with_usage("c-big", "giant_tool", json!({}), 50),
        assistant_text_with_usage("done after tool", 50),
        assistant_text("reply after proactive compaction"),
    ]));
    let mut config = bypass_config("small-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(2_000);
    model_cfg.max_output_tokens = Some(500);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "small-win");
    assert_eq!(resolved.info.effective.context_window, 2_000);
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_tool(Arc::new(
            TestTool::new("giant_tool")
                .read_only()
                .result(tokens_text(2_500, 't')),
        ));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    // Seed an earlier turn so compaction has history before keep_turns=1 to summarize.
    let session_store = session.store();
    session_store
        .append(
            session.session_id(),
            EntryKind::Message {
                message: Message::user("turn 0"),
            },
        )
        .unwrap();
    session_store
        .append(
            session.session_id(),
            EntryKind::Message {
                message: Message::assistant_text("answer 0"),
            },
        )
        .unwrap();
    record_usage(
        session_store.as_ref(),
        session.session_id(),
        &Usage {
            input_tokens: 40,
            output_tokens: 10,
            ..Usage::default()
        },
        Some("small-win"),
    )
    .unwrap();

    let mut events = Vec::new();
    let reason = session
        .run_turn("run giant tool", CancellationToken::new(), &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    // After `giant_tool` produces 2,500 tokens, the very next model call in
    // this turn (before `done after tool`) saw `estimated_tokens >= 1_600`
    // while `usage.prompt_tokens()` was only 50, triggering proactive
    // Threshold compaction BEFORE calling the provider!
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::CompactionEnd {
                trigger: CompactionTrigger::Threshold { estimated_tokens },
                outcome: CompactionOutcome::Compacted,
                ..
            } if *estimated_tokens >= 1_600
        )),
        "expected proactive Threshold compaction on oversized tool output despite small prior usage; events: {events:?}"
    );
}

struct GiantSchemaTool;

#[async_trait]
impl Tool for GiantSchemaTool {
    fn name(&self) -> &str {
        "giant_schema"
    }

    fn description(&self) -> &str {
        "tool with oversized schema"
    }

    fn parameters(&self) -> Value {
        // ~2,000 tokens of schema text
        json!({
            "type": "object",
            "description": tokens_text(2_000, 's')
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[tokio::test]
async fn oversized_tool_schema_triggers_proactive_compaction_despite_small_usage_and_messages() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut config = bypass_config("small-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(2_000);
    model_cfg.max_output_tokens = Some(500);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "small-win");
    assert_eq!(resolved.info.effective.context_window, 2_000);
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_tool(Arc::new(GiantSchemaTool));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    // Seed two tiny turns and tiny prior usage (30 tokens).
    let session_store = session.store();
    for (u, a) in [("u1", "a1"), ("u2", "a2")] {
        session_store
            .append(
                session.session_id(),
                EntryKind::Message {
                    message: Message::user(u),
                },
            )
            .unwrap();
        session_store
            .append(
                session.session_id(),
                EntryKind::Message {
                    message: Message::assistant_text(a),
                },
            )
            .unwrap();
    }
    record_usage(
        session_store.as_ref(),
        session.session_id(),
        &Usage {
            input_tokens: 30,
            output_tokens: 5,
            ..Usage::default()
        },
        Some("small-win"),
    )
    .unwrap();

    let mut events = Vec::new();
    let reason = session
        .run_turn("u3", CancellationToken::new(), &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        provider.requests().len(),
        1,
        "proactive compaction should happen before hitting the provider"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold { .. },
            outcome: CompactionOutcome::Compacted,
            ..
        }
    )));
    // Provider received compacted transcript (summary + u3), NOT raw u1/u2.
    assert!(
        text_of(&provider.requests()[0].messages[0]).contains("[compaction summary]"),
        "expected compacted summary in provider request"
    );
}

#[tokio::test]
async fn unattempted_compaction_guard_prevents_double_compaction_loop() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut config = bypass_config("small-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(2_000);
    model_cfg.max_output_tokens = Some(500);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.2),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "small-win");
    assert_eq!(resolved.info.effective.context_window, 2_000);
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_tool(Arc::new(GiantSchemaTool));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    // Seed two turns and manually compact so `has_unattempted_compaction` is
    // true and `usage.is_none()`.
    let session_store = session.store();
    for (u, a) in [("u1", "a1"), ("u2", "a2")] {
        session_store
            .append(
                session.session_id(),
                EntryKind::Message {
                    message: Message::user(u),
                },
            )
            .unwrap();
        session_store
            .append(
                session.session_id(),
                EntryKind::Message {
                    message: Message::assistant_text(a),
                },
            )
            .unwrap();
    }
    assert!(session.compact(true).await.unwrap().is_some());

    let mut events = Vec::new();
    let reason = session
        .run_turn("u3", CancellationToken::new(), &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    // Must skip proactive compaction because compaction was already recorded
    // without an assistant reply yet.
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold { .. },
            outcome: CompactionOutcome::Skipped,
            ..
        }
    )));
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::CompactionEnd {
            outcome: CompactionOutcome::Compacted,
            ..
        }
    )));
}

struct RunawayS3Hook {
    items: Vec<ContextItem>,
}

#[async_trait]
impl Hook for RunawayS3Hook {
    async fn request_context(
        &self,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(self.items.clone())
    }
}

#[tokio::test]
async fn s3_budget_gate_enforces_five_step_hierarchy_and_records_context_report_stats() {
    let env = TestEnv::new();
    let observer = Arc::new(RecordingObserver::new());
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));

    // Build runaway S3 items across every tier:
    // - Duplicate reminder pair (same source + kind -> Step 1 drops older one)
    // - Low-priority reminder (900 tokens -> Step 2 drops)
    // - Retrieval item (1,100 tokens -> Step 3 caps to 600, then trims/drops if needed)
    // - Plan context (1,400 tokens -> Step 4 truncates to fit remaining budget)
    // - Goal objective (900 tokens -> Step 5 preserved intact)
    let runaway_items = vec![
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(500, 'a'))],
            prov("ext:dup", "reminder"),
        )
        .with_priority(ContextItem::PRIORITY_REMINDER),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(900, 'b'))],
            prov("ext:dup", "reminder"),
        )
        .with_priority(ContextItem::PRIORITY_REMINDER),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(1_100, 'r'))],
            prov("ext:memory", "retrieval"),
        )
        .with_priority(ContextItem::PRIORITY_RETRIEVAL),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(1_400, 'p'))],
            prov("host:plan", "plan_context"),
        )
        .with_priority(ContextItem::PRIORITY_PLAN),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(900, 'g'))],
            prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL),
    ];

    let hooks = RuntimeHooks::new()
        .with_hook(Arc::new(RunawayS3Hook {
            items: runaway_items,
        }))
        .with_context_report_observer(observer.clone());
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let req = &provider.requests()[0];
    // Plan (truncated to 1,100) + Goal (intact 900) survive; duplicate reminder,
    // latest reminder, and retrieval were dropped in exact hierarchy order.
    let surviving_kinds: Vec<&str> = req
        .ephemeral_tail
        .iter()
        .map(|msg| msg.provenance.as_ref().unwrap().kind.as_str())
        .collect();
    assert_eq!(surviving_kinds, vec!["plan_context", "goal_objective"]);
    assert_eq!(
        text_of(&req.ephemeral_tail[1]),
        format!(
            "[context-item source=\"ext:goal\" trust=\"untrusted\" kind=\"goal_objective\"]\n{}\n[/context-item]",
            tokens_text(900, 'g')
        ),
        "goal_objective body must be preserved verbatim inside its provenance envelope"
    );
    let plan_text = text_of(&req.ephemeral_tail[0]);
    assert!(
        plan_text.starts_with(
            "[context-item source=\"host:plan\" trust=\"untrusted\" kind=\"plan_context\"]\n"
        ),
        "plan_context must carry its provenance header: {plan_text}"
    );
    assert!(
        plan_text.contains("[s3 truncated]"),
        "plan_context should be truncated to fit remaining budget"
    );
    assert!(
        plan_text.ends_with("\n[/context-item]"),
        "truncation must happen before provenance wrapping so closing tag stays intact"
    );

    let reports = observer.reports();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(session.last_context_report().as_ref(), Some(report));
    assert!(
        report.s3_estimated_tokens <= 2_000,
        "S3 tail budget must be capped to default 2,000 tokens, got {}",
        report.s3_estimated_tokens
    );
    assert!(report.s3_estimated_tokens > 0);
    assert_eq!(report.s3_trimmed_count, 1);
    assert_eq!(report.s3_dropped_count, 3);
}

#[tokio::test]
async fn s3_budget_gate_caps_retrieval_to_600_token_sub_budget() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    // Total is 1,300 (< 2,000), but retrieval alone is 1,100 (> 600).
    let items = vec![
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(1_100, 'r'))],
            prov("ext:memory", "retrieval"),
        )
        .with_priority(ContextItem::PRIORITY_RETRIEVAL),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(200, 'g'))],
            prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL),
    ];
    let hooks = RuntimeHooks::new().with_hook(Arc::new(RunawayS3Hook { items }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    let req = &provider.requests()[0];
    assert_eq!(req.ephemeral_tail.len(), 2);
    let retrieval_text = text_of(&req.ephemeral_tail[0]);
    assert!(retrieval_text.contains("[s3 truncated]"));
    assert!(retrieval_text.ends_with("\n[/context-item]"));
    assert_eq!(
        text_of(&req.ephemeral_tail[1]),
        format!(
            "[context-item source=\"ext:goal\" trust=\"untrusted\" kind=\"goal_objective\"]\n{}\n[/context-item]",
            tokens_text(200, 'g')
        ),
        "goal stays intact inside provenance envelope"
    );
    let report = session.last_context_report().unwrap();
    assert_eq!(report.s3_estimated_tokens, 800);
    assert_eq!(report.s3_trimmed_count, 1);
    assert_eq!(report.s3_dropped_count, 0);
}

#[tokio::test]
async fn runtime_session_sets_deterministic_prompt_cache_key_stable_across_epochs() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("r1"),
        assistant_text("r2"),
        assistant_text("r3"),
        assistant_text("r4-new-session"),
    ]));
    let mut config = bypass_config("gpt-4o-mini");
    config.prompt_cache = Some(true);
    let mut session = env.start(
        config,
        "gpt-4o-mini",
        Some(provider.clone()),
        RuntimeHooks::new(),
    );
    let first_session_id = session.session_id().to_string();
    let expected_key = deterministic_session_cache_key(&first_session_id);

    // Epoch 1
    session
        .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.context_epoch(), 1);

    // Bump epoch via Microcompact -> prompt_cache_key MUST remain identical!
    session.reset_context_epoch(EpochSwitchReason::Microcompact);
    session
        .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.context_epoch(), 2);

    // Bump epoch via DurableCompaction -> prompt_cache_key MUST remain identical!
    session.reset_context_epoch(EpochSwitchReason::DurableCompaction);
    session
        .run_turn("turn 3", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.context_epoch(), 3);

    // Reset to a brand-new session -> prompt_cache_key MUST derive from the new session_id.
    let second_session_id = session.reset_to_new_session().unwrap();
    assert_ne!(first_session_id, second_session_id);
    session
        .run_turn("turn 4", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0].prompt_cache_key.as_deref(),
        Some(expected_key.as_str())
    );
    assert_eq!(
        requests[1].prompt_cache_key.as_deref(),
        Some(expected_key.as_str())
    );
    assert_eq!(
        requests[2].prompt_cache_key.as_deref(),
        Some(expected_key.as_str())
    );
    assert_eq!(
        requests[3].prompt_cache_key.as_deref(),
        Some(deterministic_session_cache_key(&second_session_id).as_str())
    );
    assert_ne!(requests[0].prompt_cache_key, requests[3].prompt_cache_key);
}

#[tokio::test]
async fn disabling_prompt_cache_leaves_prompt_cache_key_none() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut config = bypass_config("gpt-4o-mini");
    config.prompt_cache = Some(false);
    let mut session = env.start(
        config,
        "gpt-4o-mini",
        Some(provider.clone()),
        RuntimeHooks::new(),
    );

    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    assert_eq!(provider.requests()[0].prompt_cache_key, None);

    // Also verify provider-level `prompt_cache = Some(false)` overrides global `Some(true)`.
    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut config2 = bypass_config("gpt-4o-mini");
    config2.prompt_cache = Some(true);
    config2.providers.get_mut("openai").unwrap().prompt_cache = Some(false);
    let mut session2 = env.start(
        config2,
        "gpt-4o-mini",
        Some(provider2.clone()),
        RuntimeHooks::new().with_s3_budget(S3BudgetConfig::default()),
    );
    session2
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(provider2.requests()[0].prompt_cache_key, None);
}
