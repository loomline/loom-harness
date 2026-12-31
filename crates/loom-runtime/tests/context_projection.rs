mod session_support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind, Hook,
    LoomError, MediaKind, MediaSource, Message, ModelEvent, PromptSection, Role, StopReason, Tool,
    ToolContext, ToolExposure, ToolGroup, ToolLoadout, ToolResult,
};
use loom_runtime::{
    CompactionSettings, ContextReport, ContextReportObserver, EpochSwitchReason, PromptParts,
    RuntimeConfig, RuntimeHooks,
};
use loom_session::{EntryKind, Summarizer, count_context_media};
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

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tool_result_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect()
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_call(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, args)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    })]
}

struct PrefixTransformHook {
    prefix: &'static str,
}

#[async_trait]
impl Hook for PrefixTransformHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        for block in &mut input.content {
            if let ContentBlock::Text { text } = block {
                *text = format!("{}{text}", self.prefix);
            }
        }
        Ok(())
    }
}

struct FailingTransformHook;

#[async_trait]
impl Hook for FailingTransformHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "blocked by transform_input",
        ))
    }
}

struct EmptyFirstInputHook {
    calls: AtomicUsize,
}

#[async_trait]
impl Hook for EmptyFirstInputHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            input.content.clear();
        }
        Ok(())
    }
}

#[tokio::test]
async fn transform_input_mutates_initial_prompt_and_persists_transformed_message() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ack")]));
    let hooks = RuntimeHooks::new().with_hook(Arc::new(PrefixTransformHook {
        prefix: "[rewritten] ",
    }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let reason = session
        .run_turn("raw prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].role, Role::User);
    assert_eq!(text_of(&projected[0]), "[rewritten] raw prompt");
    assert_eq!(
        provider.requests()[0].messages[0].content,
        projected[0].content,
        "live model request and persisted session entry must match byte-for-byte"
    );

    let entries = env.store.entries(session.session_id()).unwrap();
    let persisted_users: Vec<String> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(text_of(message)),
            _ => None,
        })
        .collect();
    assert_eq!(persisted_users, vec!["[rewritten] raw prompt"]);
}

#[tokio::test]
async fn failing_transform_input_persists_nothing_to_session_store() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("unreachable")]));
    let hooks = RuntimeHooks::new().with_hook(Arc::new(FailingTransformHook));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let reason = session
        .run_turn("should not persist", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider.requests().is_empty());

    let projected = session.project().unwrap();
    assert!(
        projected.is_empty(),
        "failed transform_input must not persist raw user input"
    );
}

#[tokio::test]
async fn emptying_initial_prompt_does_not_swallow_later_steered_user_message() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("first"),
        assistant_text("second"),
    ]));
    let hooks = RuntimeHooks::new().with_hook(Arc::new(EmptyFirstInputHook {
        calls: AtomicUsize::new(0),
    }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let handle = session.steering_handle();
    let mut steered = false;
    let reason = session
        .run_turn("will be emptied", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                assert!(handle.steer("steered follow-up"));
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);

    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|m| m.role).collect();
    assert_eq!(roles, vec![Role::Assistant, Role::User, Role::Assistant]);
    assert_eq!(text_of(&projected[1]), "steered follow-up");
}

#[tokio::test]
async fn transform_input_mutating_steered_user_input_persists_transformed_steer() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("first"),
        assistant_text("second"),
    ]));
    let hooks = RuntimeHooks::new().with_hook(Arc::new(PrefixTransformHook { prefix: "[xform] " }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let handle = session.steering_handle();
    let mut steered = false;
    let reason = session
        .run_turn("initial", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                assert!(handle.steer("mid-turn steer"));
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);

    let projected = session.project().unwrap();
    let user_texts: Vec<String> = projected
        .iter()
        .filter(|m| m.role == Role::User)
        .map(text_of)
        .collect();
    assert_eq!(
        user_texts,
        vec!["[xform] initial", "[xform] mid-turn steer"]
    );
}

#[tokio::test]
async fn multi_turn_session_preserves_intra_epoch_prefix_without_sliding_microcompact() {
    let env = TestEnv::new();
    let observer = Arc::new(RecordingObserver::new());
    let big_output = "X".repeat(4_500);
    // 6 tool batches in epoch 1 (batch 1 is 4,500 chars, batches 2..=6 are small)
    // so batch 1 is eligible for batch microcompaction (keep_batches = 5) once a
    // new Microcompact epoch starts, while staying verbatim within epoch 1.
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call-big", "big_tool", json!({})),
        assistant_call("call-2", "small_tool", json!({})),
        assistant_call("call-3", "small_tool", json!({})),
        assistant_call("call-4", "small_tool", json!({})),
        assistant_call("call-5", "small_tool", json!({})),
        assistant_call("call-6", "small_tool", json!({})),
        assistant_text("turn 1 done"),
        assistant_text("turn 2 done"),
        assistant_text("turn 3 after epoch reset"),
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(
            TestTool::new("big_tool")
                .read_only()
                .result(big_output.clone()),
        ))
        .with_tool(Arc::new(
            TestTool::new("small_tool")
                .read_only()
                .result("ok".to_string()),
        ))
        .with_microcompact_config(loom_session::MicroCompactionConfig {
            min_savings_tokens: 256,
            ..loom_session::MicroCompactionConfig::default()
        });
    let mut session = env.start_with_options(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        env.options().with_context_report_observer(observer.clone()),
        hooks,
    );

    for prompt in ["turn 1", "turn 2"] {
        let reason = session
            .run_turn(prompt, CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
    }

    let reports = observer.reports();
    // 8 requests: turn 1 (6 calls + final) + turn 2.
    assert_eq!(reports.len(), 8);
    assert_eq!(reports[0].context_epoch, 1);
    assert_eq!(
        reports[0].epoch_switch_reason,
        Some(EpochSwitchReason::Initial)
    );
    for report in &reports[1..] {
        assert_eq!(report.context_epoch, 1);
        assert_eq!(report.epoch_switch_reason, None);
        assert_eq!(
            report.first_unexpected_divergence, None,
            "intra-epoch turns must not mutate previously sent history"
        );
        assert!(report.lcp_bytes > 0);
    }
    assert_eq!(session.context_epoch(), 1);
    assert_eq!(session.last_context_report(), Some(reports[7].clone()));

    // Verify turn 2 request still carries the verbatim 4500-char tool result
    // (no mid-epoch sliding microcompaction before soft_limit or idle TTL).
    let turn2_results = tool_result_texts(&provider.requests()[7].messages);
    assert_eq!(turn2_results[0], big_output);

    // Explicitly starting a Microcompact epoch freezes the batch-compacted
    // override for the new epoch while leaving canonical session storage intact.
    session.reset_context_epoch(EpochSwitchReason::Microcompact);
    assert_eq!(session.context_epoch(), 2);
    let reason = session
        .run_turn("turn 3", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let report3 = session.last_context_report().unwrap();
    assert_eq!(report3.context_epoch, 2);
    assert_eq!(
        report3.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(report3.first_unexpected_divergence, None);
    assert_eq!(report3.microcompacted_count, 1);
    let turn3_results = tool_result_texts(&provider.requests()[8].messages);
    assert!(
        turn3_results[0].contains("[microcompacted:"),
        "{}",
        turn3_results[0]
    );
    assert!(turn3_results[0].contains("entry:"), "{}", turn3_results[0]);
    let stored_results = tool_result_texts(&session.project().unwrap());
    assert!(!stored_results[0].contains("[microcompacted:"));
    assert_eq!(stored_results[0].len(), 4_500);
}

struct DynamicS0Hook {
    prompt_variant: Arc<AtomicUsize>,
    disable_tool: Arc<AtomicBool>,
}

#[async_trait]
impl Hook for DynamicS0Hook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        let version = self.prompt_variant.load(Ordering::SeqCst);
        sections.push(PromptSection::new(
            "dynamic",
            "Dynamic",
            format!("prompt-v{version}"),
        ));
        Ok(())
    }

    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        if self.disable_tool.load(Ordering::SeqCst) {
            loadout.disable("removable");
        }
        Ok(())
    }
}

struct StubSummarizer;

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("compacted summary".to_string())
    }
}

#[tokio::test]
async fn epoch_increments_with_exact_reason_for_system_prompt_tool_removal_branch_switch_and_compaction()
 {
    let env = TestEnv::new();
    let observer = Arc::new(RecordingObserver::new());
    let prompt_variant = Arc::new(AtomicUsize::new(1));
    let disable_tool = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("r1"),
        assistant_text("r2"),
        assistant_text("r3"),
        assistant_text("r4"),
        assistant_text("r5"),
        assistant_text("r6"),
    ]));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_summarizer(Arc::new(StubSummarizer))
        .with_context_report_observer(observer.clone());
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(TestTool::new("keeper").read_only()))
        .with_tool(Arc::new(TestTool::new("removable").read_only()))
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "base role",
        )))
        .with_hook(Arc::new(DynamicS0Hook {
            prompt_variant: prompt_variant.clone(),
            disable_tool: disable_tool.clone(),
        }));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();

    // 1. Initial epoch
    session
        .run_turn("u1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let r1 = session.last_context_report().unwrap();
    assert_eq!(r1.context_epoch, 1);
    assert_eq!(r1.epoch_switch_reason, Some(EpochSwitchReason::Initial));
    let leaf_after_u1 = session.load_session().unwrap().leaf.unwrap();

    // 2. System prompt changed
    prompt_variant.store(2, Ordering::SeqCst);
    session
        .run_turn("u2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let r2 = session.last_context_report().unwrap();
    assert_eq!(r2.context_epoch, 2);
    assert_eq!(
        r2.epoch_switch_reason,
        Some(EpochSwitchReason::SystemPromptChanged)
    );
    assert_eq!(r2.first_unexpected_divergence, None);

    // 3. Tool removed via tool_loadout
    disable_tool.store(true, Ordering::SeqCst);
    session
        .run_turn("u3", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let r3 = session.last_context_report().unwrap();
    assert_eq!(r3.context_epoch, 3);
    assert_eq!(
        r3.epoch_switch_reason,
        Some(EpochSwitchReason::ToolSchemaChanged)
    );
    assert_eq!(r3.first_unexpected_divergence, None);

    // 4. Branch switch back to leaf_after_u1
    session.switch_leaf(&leaf_after_u1, false).await.unwrap();
    assert_eq!(session.context_epoch(), 4);
    session
        .run_turn("u4-branch", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let r4 = session.last_context_report().unwrap();
    assert_eq!(r4.context_epoch, 4);
    assert_eq!(
        r4.epoch_switch_reason,
        Some(EpochSwitchReason::BranchSwitch)
    );
    assert_eq!(r4.first_unexpected_divergence, None);

    // 5. Add one more turn so manual compaction has something to compact, then compact
    session
        .run_turn("u5", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.context_epoch(), 4);
    let compacted_entry = session.compact(true).await.unwrap();
    assert!(compacted_entry.is_some());

    session
        .run_turn("u6-after-compact", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let r6 = session.last_context_report().unwrap();
    assert_eq!(r6.context_epoch, 5);
    assert_eq!(
        r6.epoch_switch_reason,
        Some(EpochSwitchReason::DurableCompaction)
    );
    assert_eq!(r6.first_unexpected_divergence, None);
    assert!(
        r6.s1_estimated_tokens > 0,
        "durable compaction summary should account for S1 tokens"
    );
}

struct DeferredTestTool {
    name: &'static str,
    description: &'static str,
}

#[async_trait]
impl Tool for DeferredTestTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn default_active(&self) -> bool {
        false
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("{}:ok", self.name))
    }
}

#[tokio::test]
async fn tail_appending_activated_deferred_tool_sets_tool_activation_extended_without_divergence() {
    let env = TestEnv::new();
    let observer = Arc::new(RecordingObserver::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("c1", "tool_search", json!({"query": "weather"})),
        assistant_text("activated"),
    ]));
    // Register the direct tool BEFORE the deferred tool (and supply a group
    // without `tool_search` ahead of it) — wait: `toolkit_with_tool_search`
    // appends `tool_search` at the end of `entries`. To verify tail-append
    // cleanly, register `weather_lookup` dynamically via a custom tool or
    // via `Toolkit::register_dynamic_group` / `with_tool`.
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(TestTool::new("base_tool").read_only()))
        .with_tool_groups(vec![ToolGroup::new(
            "extra",
            "extra tools",
            Vec::<String>::new(),
            false,
        )]);
    let mut session = env.start_with_options(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        env.options().with_context_report_observer(observer.clone()),
        hooks,
    );
    // Register a deferred tool dynamically so its slot sits at the tail after
    // `base_tool` and `tool_search`.
    session.toolkit().register_dynamic_group(
        ToolGroup::new(
            "weather",
            "weather forecast tools",
            ["weather_lookup"],
            false,
        ),
        vec![(
            Arc::new(DeferredTestTool {
                name: "weather_lookup",
                description: "look up weather forecast",
            }) as Arc<dyn Tool>,
            loom_core::ToolOrigin::Builtin,
        )],
    );

    let reason = session
        .run_turn("check weather", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let reports = observer.reports();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].context_epoch, 1);
    assert!(!reports[0].tool_activation_extended);

    assert_eq!(
        reports[1].context_epoch, 1,
        "tail-only deferred tool activation must keep the active epoch"
    );
    assert_eq!(reports[1].epoch_switch_reason, None);
    assert!(reports[1].tool_activation_extended);
    assert_eq!(reports[1].first_unexpected_divergence, None);

    let requests = provider.requests();
    let req0_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    let req1_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(req0_tools, vec!["base_tool", "tool_search"]);
    assert_eq!(
        req1_tools,
        vec!["base_tool", "tool_search", "weather_lookup"]
    );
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
                name: Some(format!("{label}.png")),
            },
        ],
    )
}

#[tokio::test]
async fn post_compaction_reprojection_still_applies_limit_context_media() {
    let env = TestEnv::new();
    let observer = Arc::new(RecordingObserver::new());
    // First attempt returns ContextOverflow to trigger CompactionMiddleware ->
    // Agent re-projection loop; second attempt succeeds.
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("too long"))],
        assistant_text("recovered after compaction"),
    ]));
    let mut config: RuntimeConfig = bypass_config("gpt-4o-mini");
    config.media.max_context_images = Some(1);
    config.media.media_hysteresis_slack = Some(0);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.0),
        // Keep the last 2 turns after compaction so the post-compaction kept
        // suffix still contains 2 images (> max_context_images == 1).
        keep_turns: Some(2),
        keep_recent_tokens: Some(0),
    });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_summarizer(Arc::new(StubSummarizer))
        .with_context_report_observer(observer.clone());
    let hooks = RuntimeHooks::new().with_session_compaction(true);
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    // Seed 3 turns, each with an image. Compaction keeps the last 2 turns plus
    // the new user turn (each with an image), so canonical post-compaction
    // projection has >1 images while max_context_images == 1.
    let session_store = session.store();
    for (u, a) in [("img-1", "a1"), ("img-2", "a2"), ("img-3", "a3")] {
        session_store
            .append(
                session.session_id(),
                EntryKind::Message {
                    message: image_message(u),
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

    let reason = session
        .run_turn(
            AgentInput::new(image_message("img-4").content),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "expected initial attempt + post-compaction retry"
    );
    assert_eq!(
        count_context_media(&requests[0].messages),
        1,
        "pre-compaction request must obey max_context_images"
    );
    assert_eq!(
        count_context_media(&requests[1].messages),
        1,
        "post-compaction re-projection must still enforce limit_context_media"
    );

    // Attempt 0 was rejected with ContextOverflow before content, so it must
    // not commit the ledger or emit an intermediate observer report; only the
    // accepted post-compaction re-projection emits a report.
    let reports = observer.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].context_epoch, 1);
    assert_eq!(
        reports[0].epoch_switch_reason,
        Some(EpochSwitchReason::DurableCompaction)
    );
    assert!(reports[0].cold_start_or_ttl);
    assert_eq!(reports[0].prefix_lcp_ratio, None);
    assert!(
        reports[0].omitted_media_count >= 1,
        "post-compaction report must reflect omitted images, got {:?}",
        reports[0]
    );
}
