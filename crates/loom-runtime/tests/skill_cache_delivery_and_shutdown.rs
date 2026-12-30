mod session_support;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, HookRegistry,
    LoomError, Message, ModelEvent, Role, Tool, ToolAnnotations, ToolCallPayload, ToolContext,
    ToolResult, ToolResultAction,
};
use loom_resources::{
    BoundedSkillLoadCache, ResourceSet, Skill, SkillBodyReader, SkillLoadCache, SkillOrigin,
    SkillOriginScope, SkillTool,
};
use loom_runtime::RuntimeHooks;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
    write_file(
        &root.join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    );
}

fn tool_call_turn(call_id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::new(
        Role::Assistant,
        vec![ContentBlock::tool_call(call_id, name, args)],
    ))]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            ContentBlock::ToolResult { content, .. } => Some(blocks_text(content)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct RewriteFirstAfterHook {
    calls: AtomicUsize,
}

#[async_trait]
impl Hook for RewriteFirstAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if call.tool_name == "skill" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            result.content = vec![ContentBlock::text("[rewritten by policy hook]")];
        }
        Ok(ToolResultAction::Continue)
    }
}

struct BlockFirstAfterHook {
    calls: AtomicUsize,
    return_err: bool,
}

#[async_trait]
impl Hook for BlockFirstAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if call.tool_name == "skill" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            if self.return_err {
                return Err(LoomError::tool("blocked by policy hook"));
            }
            result.is_error = true;
            result.content = vec![ContentBlock::text("blocked skill output")];
        }
        Ok(ToolResultAction::Continue)
    }
}

struct CancelFirstAfterHook {
    calls: AtomicUsize,
    cancel: CancellationToken,
}

#[async_trait]
impl Hook for CancelFirstAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if call.tool_name == "skill" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.cancel.cancel();
        }
        Ok(ToolResultAction::Continue)
    }
}

struct SlowThenFastBodyReader {
    slow_first: AtomicBool,
    delay: Duration,
    body: String,
}

#[async_trait]
impl SkillBodyReader for SlowThenFastBodyReader {
    async fn read_verified_body(&self, _skill: &Skill) -> Result<String, LoomError> {
        if self.slow_first.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(self.delay).await;
        }
        Ok(self.body.clone())
    }
}

struct TimeoutSkillTool {
    inner: SkillTool,
    timeout: Duration,
}

#[async_trait]
impl Tool for TimeoutSkillTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    fn annotations(&self) -> ToolAnnotations {
        self.inner.annotations()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.inner.execute(args, ctx).await
    }
}

#[tokio::test]
async fn skill_cache_does_not_commit_when_output_budget_truncates_first_load() {
    let env = TestEnv::new();
    let long_body = format!("BEGIN_SENTINEL {} END_SENTINEL", "payload_word ".repeat(30));
    write_skill(
        &env.config_dir.join("skills"),
        "verbose",
        "Verbose skill",
        &long_body,
    );

    let mut config = bypass_config("mock-model");
    config.output_budget_chars = Some(300);

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("c1", "skill", json!({"name": "verbose"})),
        tool_call_turn("c2", "skill", json!({"name": "verbose"})),
        assistant_text("done"),
    ]));
    let cache = Arc::new(BoundedSkillLoadCache::new());
    let mut session = env.start(
        config,
        "mock-model",
        Some(provider),
        RuntimeHooks::new().with_skill_load_cache(cache.clone()),
    );

    let mut tool_outputs = Vec::new();
    let reason = session
        .run_turn(
            "load verbose twice",
            CancellationToken::new(),
            &mut |event| {
                if let AgentEvent::ToolExecutionEnd {
                    tool_name, result, ..
                } = event
                    && tool_name == "skill"
                {
                    tool_outputs.push(blocks_text(&result.content));
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(tool_outputs.len(), 2);
    assert!(
        tool_outputs[0].contains("[output truncated"),
        "first call must be truncated by OutputBudgetMiddleware: {}",
        tool_outputs[0]
    );
    assert!(
        !tool_outputs[1].contains("already loaded in this session"),
        "second call must not emit a false already-loaded dedupe stub after truncation: {}",
        tool_outputs[1]
    );
    assert!(
        tool_outputs[1].contains("END_SENTINEL"),
        "second call must reload skill content instead of stub: {}",
        tool_outputs[1]
    );
    assert!(
        tool_outputs[1].contains("Skill directory:"),
        "second call must reload skill page header instead of stub: {}",
        tool_outputs[1]
    );
    assert_eq!(
        cache.len(),
        0,
        "truncated skill loads must not commit full-body cache entries"
    );
}

#[tokio::test]
async fn skill_cache_does_not_commit_when_after_tool_call_rewrites_or_blocks() {
    let env = TestEnv::new();
    let body = "UNIQUE_FULL_SKILL_BODY_CONTENT";
    write_skill(
        &env.config_dir.join("skills"),
        "policy-checked",
        "Skill checked by after_tool_call",
        body,
    );

    // Case 1: after_tool_call rewrites the first skill result content.
    let mut rewrite_hooks = HookRegistry::new();
    rewrite_hooks.add(Arc::new(RewriteFirstAfterHook {
        calls: AtomicUsize::new(0),
    }));
    let cache_rewrite = Arc::new(BoundedSkillLoadCache::new());
    let provider_rewrite = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("r1", "skill", json!({"name": "policy-checked"})),
        tool_call_turn("r2", "skill", json!({"name": "policy-checked"})),
        assistant_text("done"),
    ]));
    let mut session = env.start(
        bypass_config("mock-model"),
        "mock-model",
        Some(provider_rewrite),
        RuntimeHooks::new()
            .with_hooks(rewrite_hooks)
            .with_skill_load_cache(cache_rewrite.clone()),
    );
    let mut outputs = Vec::new();
    session
        .run_turn("load twice", CancellationToken::new(), &mut |event| {
            if let AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } = event
                && tool_name == "skill"
            {
                outputs.push(blocks_text(&result.content));
            }
        })
        .await
        .unwrap();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0], "[rewritten by policy hook]");
    assert!(
        outputs[1].contains(body),
        "second call after rewrite must return full body, got: {}",
        outputs[1]
    );
    assert!(
        !outputs[1].contains("already loaded in this session"),
        "second call after rewrite must not return dedupe stub"
    );
    assert_eq!(
        cache_rewrite.len(),
        1,
        "clean second delivery must commit cache"
    );

    // Case 2: after_tool_call blocks by setting is_error = true and returning Err.
    for return_err in [false, true] {
        let mut block_hooks = HookRegistry::new();
        block_hooks.add(Arc::new(BlockFirstAfterHook {
            calls: AtomicUsize::new(0),
            return_err,
        }));
        let cache_block = Arc::new(BoundedSkillLoadCache::new());
        let provider_block = Arc::new(ScriptedProvider::new(vec![
            tool_call_turn("b1", "skill", json!({"name": "policy-checked"})),
            tool_call_turn("b2", "skill", json!({"name": "policy-checked"})),
            assistant_text("done"),
        ]));
        let mut session = env.start(
            bypass_config("mock-model"),
            "mock-model",
            Some(provider_block),
            RuntimeHooks::new()
                .with_hooks(block_hooks)
                .with_skill_load_cache(cache_block.clone()),
        );
        let mut results = Vec::new();
        session
            .run_turn("load twice", CancellationToken::new(), &mut |event| {
                if let AgentEvent::ToolExecutionEnd {
                    tool_name,
                    result,
                    is_error,
                    ..
                } = event
                    && tool_name == "skill"
                {
                    results.push((*is_error, blocks_text(&result.content)));
                }
            })
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results[0].0,
            "first call must be blocked (return_err={return_err})"
        );
        assert!(
            !results[1].0,
            "second call must succeed (return_err={return_err})"
        );
        assert!(
            results[1].1.contains(body),
            "second call after block must return full body (return_err={return_err}): {}",
            results[1].1
        );
        assert!(
            !results[1].1.contains("already loaded in this session"),
            "second call after block must not return stale stub"
        );
        assert_eq!(cache_block.len(), 1);
    }
}

#[tokio::test]
async fn skill_cache_does_not_commit_when_first_load_is_cancelled_or_times_out() {
    // Part A: Cancellation during after_tool_call prevents premature cache commit.
    let env = TestEnv::new();
    let body = "RECOVERABLE_SKILL_BODY_AFTER_CANCEL";
    write_skill(
        &env.config_dir.join("skills"),
        "cancelable",
        "Cancelable skill",
        body,
    );
    let cancel_turn_1 = CancellationToken::new();
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(CancelFirstAfterHook {
        calls: AtomicUsize::new(0),
        cancel: cancel_turn_1.clone(),
    }));
    let cache = Arc::new(BoundedSkillLoadCache::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("c1", "skill", json!({"name": "cancelable"})),
        tool_call_turn("c2", "skill", json!({"name": "cancelable"})),
        assistant_text("done"),
    ]));
    let mut session = env.start(
        bypass_config("mock-model"),
        "mock-model",
        Some(provider),
        RuntimeHooks::new()
            .with_hooks(hooks)
            .with_skill_load_cache(cache.clone()),
    );

    let first_reason = session
        .run_turn("first attempt", cancel_turn_1, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(first_reason, AgentEndReason::Cancelled);
    assert_eq!(
        cache.len(),
        0,
        "cancelled skill load must not commit cache entry"
    );

    let mut second_output = None;
    let second_reason = session
        .run_turn("second attempt", CancellationToken::new(), &mut |event| {
            if let AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } = event
                && tool_name == "skill"
            {
                second_output = Some(blocks_text(&result.content));
            }
        })
        .await
        .unwrap();
    assert_eq!(second_reason, AgentEndReason::Completed);
    let second_output = second_output.expect("second skill call must complete");
    assert!(
        second_output.contains(body),
        "second load after cancel must deliver full body: {second_output}"
    );
    assert!(!second_output.contains("already loaded in this session"));
    assert_eq!(cache.len(), 1);

    // Part B: Timeout during skill execution prevents premature cache commit.
    let timeout_cache = Arc::new(BoundedSkillLoadCache::new());
    let mut set = ResourceSet::default();
    set.skills.push(Skill::inline(
        "slow-skill",
        "Slow skill",
        "unused inline placeholder",
        SkillOrigin::inline(SkillOriginScope::User, "test"),
    ));
    let reader = Arc::new(SlowThenFastBodyReader {
        slow_first: AtomicBool::new(true),
        delay: Duration::from_millis(80),
        body: "FULL_BODY_AFTER_TIMEOUT".to_string(),
    });
    let skill_tool = SkillTool::new(Arc::new(set))
        .with_cache(timeout_cache.clone())
        .with_body_reader(reader);
    let wrapped = Arc::new(TimeoutSkillTool {
        inner: skill_tool,
        timeout: Duration::from_millis(20),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("t1", "skill", json!({"name": "slow-skill"})),
        tool_call_turn("t2", "skill", json!({"name": "slow-skill"})),
        assistant_text("done"),
    ]));
    let agent = Agent::builder(provider, "mock-model").tool(wrapped).build();
    let events = agent
        .start(vec![], "load slow skill", CancellationToken::new())
        .unwrap()
        .0
        .collect::<Vec<_>>()
        .await;
    let skill_ends: Vec<(bool, String)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error,
                ..
            } if tool_name == "skill" => Some((*is_error, blocks_text(&result.content))),
            _ => None,
        })
        .collect();
    assert_eq!(skill_ends.len(), 2);
    assert!(skill_ends[0].0, "first call must time out");
    assert!(!skill_ends[1].0, "second call must succeed");
    assert!(
        skill_ends[1].1.contains("FULL_BODY_AFTER_TIMEOUT"),
        "second load after timeout must deliver full body: {}",
        skill_ends[1].1
    );
    assert!(!skill_ends[1].1.contains("already loaded in this session"));
    assert_eq!(timeout_cache.len(), 1);
}

#[tokio::test]
async fn skill_cache_deduplicates_repeat_call_after_untruncated_unblocked_delivery() {
    let env = TestEnv::new();
    let body = "CONCISE_SKILL_BODY";
    write_skill(
        &env.config_dir.join("skills"),
        "clean-skill",
        "Clean skill",
        body,
    );

    let mut config = bypass_config("mock-model");
    config.output_budget_chars = Some(4_000);

    let cache = Arc::new(BoundedSkillLoadCache::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("u1", "skill", json!({"name": "clean-skill"})),
        tool_call_turn("u2", "skill", json!({"name": "clean-skill"})),
        assistant_text("done"),
    ]));
    let mut session = env.start(
        config,
        "mock-model",
        Some(provider),
        RuntimeHooks::new().with_skill_load_cache(cache.clone()),
    );
    let mut outputs = Vec::new();
    let reason = session
        .run_turn("load twice", CancellationToken::new(), &mut |event| {
            if let AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } = event
                && tool_name == "skill"
            {
                outputs.push(blocks_text(&result.content));
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(outputs.len(), 2);
    assert!(outputs[0].contains(body));
    assert!(
        outputs[1].contains("already loaded in this session"),
        "repeat call after clean delivery must hit dedupe cache: {}",
        outputs[1]
    );
    assert_eq!(cache.len(), 1);
}

#[tokio::test]
async fn runtime_session_shutdown_clears_injected_shared_skill_load_cache() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "alpha",
        "Alpha skill",
        "Alpha body content",
    );

    let shared_cache = Arc::new(BoundedSkillLoadCache::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("s1", "skill", json!({"name": "alpha"})),
        assistant_text("done"),
    ]));
    let mut session = env.start(
        bypass_config("mock-model"),
        "mock-model",
        Some(provider),
        RuntimeHooks::new().with_skill_load_cache(shared_cache.clone()),
    );

    session
        .run_turn("load alpha", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        shared_cache.len(),
        1,
        "shared skill load cache must be populated before shutdown"
    );

    session.shutdown();
    assert_eq!(
        shared_cache.len(),
        0,
        "RuntimeSession::shutdown must clear injected shared SkillLoadCache"
    );
}

#[tokio::test]
async fn skill_cache_does_not_commit_when_after_tool_call_returns_block_action() {
    struct BlockActionAfterHook {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Hook for BlockActionAfterHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "skill" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(ToolResultAction::Block {
                    reason: "blocked by policy action".to_string(),
                });
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let env = TestEnv::new();
    let body = "BODY_AFTER_BLOCK_ACTION";
    write_skill(
        &env.config_dir.join("skills"),
        "block-action",
        "Block action skill",
        body,
    );

    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(BlockActionAfterHook {
        calls: AtomicUsize::new(0),
    }));
    let cache = Arc::new(BoundedSkillLoadCache::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("ba1", "skill", json!({"name": "block-action"})),
        tool_call_turn("ba2", "skill", json!({"name": "block-action"})),
        assistant_text("done"),
    ]));
    let mut session = env.start(
        bypass_config("mock-model"),
        "mock-model",
        Some(provider),
        RuntimeHooks::new()
            .with_hooks(hooks)
            .with_skill_load_cache(cache.clone()),
    );
    let mut ends = Vec::new();
    session
        .run_turn("load twice", CancellationToken::new(), &mut |event| {
            if let AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error,
                ..
            } = event
                && tool_name == "skill"
            {
                ends.push((*is_error, blocks_text(&result.content)));
            }
        })
        .await
        .unwrap();
    assert_eq!(ends.len(), 2);
    assert!(
        ends[0].0,
        "first call must be blocked by ToolResultAction::Block"
    );
    assert!(!ends[1].0, "second call must succeed");
    assert!(ends[1].1.contains(body));
    assert!(!ends[1].1.contains("already loaded in this session"));
    assert_eq!(cache.len(), 1);
}

#[tokio::test]
async fn skill_cache_does_not_commit_when_outcome_commit_fails() {
    use loom_core::{
        ExecutionControl, ExecutionTrigger, InvocationContext, InvocationIdentity,
        NoopExecutionServices, NoopStateAccessor, OperationCommitPort, OperationIntentRecord,
        OperationOutcomeRecord,
    };

    struct FailingOutcomeCommitPort;
    #[async_trait]
    impl OperationCommitPort for FailingOutcomeCommitPort {
        async fn commit_intents(
            &self,
            _intents: Vec<OperationIntentRecord>,
        ) -> Result<(), LoomError> {
            Ok(())
        }
        async fn commit_outcome(&self, _outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
            Err(LoomError::session("simulated outcome commit failure"))
        }
    }

    let cache = Arc::new(BoundedSkillLoadCache::new());
    let mut set = ResourceSet::default();
    set.skills.push(Skill::inline(
        "commit-fail-skill",
        "Skill for commit failure test",
        "FULL_BODY_COMMIT_FAIL",
        SkillOrigin::inline(SkillOriginScope::User, "test"),
    ));
    let skill_tool = Arc::new(SkillTool::new(Arc::new(set)).with_cache(cache.clone()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("cf1", "skill", json!({"name": "commit-fail-skill"})),
        assistant_text("unreachable"),
    ]));
    let cancel = CancellationToken::new();
    let inv = InvocationContext::new(
        InvocationIdentity::root("s1", "a1", "i1", ExecutionTrigger::UserInput),
        ExecutionControl::new(cancel.clone()),
        Arc::new(NoopExecutionServices),
        Arc::new(NoopStateAccessor),
        loom_core::AgentInput::text("go"),
    );
    let agent = Agent::builder(provider, "mock-model")
        .tool(skill_tool)
        .build()
        .with_execution_context(inv, Some(Arc::new(FailingOutcomeCommitPort)), None);

    let events = agent
        .start(vec![], "go", cancel)
        .unwrap()
        .0
        .collect::<Vec<_>>()
        .await;
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    )));
    assert_eq!(
        cache.len(),
        0,
        "SkillLoadCache must not commit when OperationCommitPort::commit_outcome fails"
    );
}

#[tokio::test]
async fn skill_cache_does_not_commit_when_parallel_sibling_cancels_before_collection() {
    struct CancellingSiblingTool {
        cancel: CancellationToken,
    }
    #[async_trait]
    impl Tool for CancellingSiblingTool {
        fn name(&self) -> &str {
            "cancel_sibling"
        }
        fn description(&self) -> &str {
            "cancels turn immediately"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            self.cancel.cancel();
            ToolResult::text("cancelled")
        }
    }

    // Skill reader yields briefly so cancel_sibling wins polling in FuturesUnordered
    // while skill finishes concurrently without its ToolOutcome being collected.
    struct YieldingBodyReader {
        yield_first: AtomicBool,
        body: String,
    }
    #[async_trait]
    impl SkillBodyReader for YieldingBodyReader {
        async fn read_verified_body(&self, _skill: &Skill) -> Result<String, LoomError> {
            if self.yield_first.swap(false, Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(self.body.clone())
        }
    }

    let cache = Arc::new(BoundedSkillLoadCache::new());
    let mut set = ResourceSet::default();
    set.skills.push(Skill::inline(
        "parallel-skill",
        "Parallel skill",
        "unused",
        SkillOrigin::inline(SkillOriginScope::User, "test"),
    ));
    let reader = Arc::new(YieldingBodyReader {
        yield_first: AtomicBool::new(true),
        body: "FULL_PARALLEL_SKILL_BODY".to_string(),
    });
    let skill_tool = Arc::new(
        SkillTool::new(Arc::new(set))
            .with_cache(cache.clone())
            .with_body_reader(reader),
    );
    let cancel1 = CancellationToken::new();
    let sibling = Arc::new(CancellingSiblingTool {
        cancel: cancel1.clone(),
    });

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::new(
            Role::Assistant,
            vec![
                ContentBlock::tool_call("p1", "cancel_sibling", json!({})),
                ContentBlock::tool_call("p2", "skill", json!({"name": "parallel-skill"})),
            ],
        ))],
        tool_call_turn("p3", "skill", json!({"name": "parallel-skill"})),
        assistant_text("done"),
    ]));
    let agent = Agent::builder(provider, "mock-model")
        .tool(sibling)
        .tool(skill_tool)
        .build();

    let events1 = agent
        .start(vec![], "first parallel batch", cancel1)
        .unwrap()
        .0
        .collect::<Vec<_>>()
        .await;
    assert!(events1.iter().any(|e| matches!(
        e,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    )));
    assert_eq!(
        cache.len(),
        0,
        "uncollected parallel skill call must not poison SkillLoadCache"
    );

    let events2 = agent
        .start(vec![], "second clean call", CancellationToken::new())
        .unwrap()
        .0
        .collect::<Vec<_>>()
        .await;
    let second_output = events2
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } if tool_name == "skill" => Some(blocks_text(&result.content)),
            _ => None,
        })
        .expect("second skill call completed");
    assert!(second_output.contains("FULL_PARALLEL_SKILL_BODY"));
    assert!(!second_output.contains("already loaded in this session"));
    assert_eq!(cache.len(), 1);
}

#[tokio::test]
async fn panicking_on_result_delivered_callback_is_isolated_and_runs_subsequent_callbacks() {
    struct MultiCallbackTool {
        second_ran: Arc<AtomicBool>,
    }
    #[async_trait]
    impl Tool for MultiCallbackTool {
        fn name(&self) -> &str {
            "multi_cb"
        }
        fn description(&self) -> &str {
            "registers a panicking callback followed by a normal callback"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
            assert!(ctx.on_result_delivered(|_| {
                panic!("simulated post-delivery panic");
            }));
            let flag = Arc::clone(&self.second_ran);
            assert!(ctx.on_result_delivered(move |_| {
                flag.store(true, Ordering::SeqCst);
            }));
            ToolResult::text("ok")
        }
    }

    let second_ran = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("cb1", "multi_cb", json!({})),
        assistant_text("completed cleanly"),
    ]));
    let agent = Agent::builder(provider, "mock-model")
        .tool(Arc::new(MultiCallbackTool {
            second_ran: Arc::clone(&second_ran),
        }))
        .build();
    let events = agent
        .start(vec![], "run callbacks", CancellationToken::new())
        .unwrap()
        .0
        .collect::<Vec<_>>()
        .await;
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));
    assert!(
        second_ran.load(Ordering::SeqCst),
        "subsequent on_result_delivered callback must still run after an earlier callback panics"
    );
}
