mod session_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::agent::Agent;
use loom_core::event::ModelEvent;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, Message, Tool, ToolContext,
    ToolExposure, ToolGroup, ToolOrigin, ToolResult, Toolkit,
};
use loom_runtime::tools::{
    LazyGroupLoadOutcome, LazyGroupLoader, ToolSearchTool, toolkit_with_tool_search_and_loader,
};
use loom_runtime::{
    RuntimeHooks, RuntimeSession, TOOLKIT_ACTIVATION_KEY, TOOLKIT_METADATA_NAMESPACE,
};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

struct StubTool {
    name: String,
    description: String,
    exposure: ToolExposure,
    namespace: Option<String>,
}

impl StubTool {
    fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            exposure: ToolExposure::Direct,
            namespace: None,
        }
    }

    fn deferred(mut self, namespace: Option<&str>) -> Self {
        self.exposure = ToolExposure::Deferred;
        self.namespace = namespace.map(str::to_string);
        self
    }
}

#[async_trait]
impl Tool for StubTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("{} executed", self.name))
    }
}

struct MockLazyLoader {
    pending: Mutex<Vec<(String, String)>>,
    calls: Mutex<Vec<Vec<String>>>,
    fail_group: Option<String>,
    delay: Option<Duration>,
}

impl MockLazyLoader {
    fn new(pending: Vec<(&str, &str)>) -> Self {
        Self {
            pending: Mutex::new(
                pending
                    .into_iter()
                    .map(|(n, d)| (n.to_string(), d.to_string()))
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
            fail_group: None,
            delay: None,
        }
    }

    fn with_error(mut self, group: &str) -> Self {
        self.fail_group = Some(group.to_string());
        self
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl LazyGroupLoader for MockLazyLoader {
    fn pending_groups(&self) -> Vec<(String, String)> {
        self.pending.lock().unwrap().clone()
    }

    async fn load_groups(
        &self,
        group_names: &[String],
        toolkit: &Toolkit,
        cancel: CancellationToken,
    ) -> LazyGroupLoadOutcome {
        self.calls.lock().unwrap().push(group_names.to_vec());
        if let Some(delay) = self.delay {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return LazyGroupLoadOutcome {
                        loaded_groups: Vec::new(),
                        errors: vec![("cancelled".to_string(), "cancelled".to_string())],
                    };
                }
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let mut outcome = LazyGroupLoadOutcome::default();
        for name in group_names {
            if self.fail_group.as_deref() == Some(name.as_str()) {
                outcome
                    .errors
                    .push((name.clone(), "connection refused".to_string()));
                continue;
            }
            if name == "mcp:github" {
                let tool = Arc::new(StubTool::new(
                    "mcp__github__create_pull_request",
                    "open a review request",
                )) as Arc<dyn Tool>;
                toolkit.register_dynamic_group(
                    ToolGroup::new(
                        "mcp:github",
                        "GitHub repository integration",
                        ["mcp__github__create_pull_request"],
                        false,
                    ),
                    vec![(tool, ToolOrigin::mcp("github"))],
                );
                outcome.loaded_groups.push(name.clone());
            } else if name == "mcp:slack" {
                let tool = Arc::new(StubTool::new(
                    "mcp__slack__post_message",
                    "send chat message to channel",
                )) as Arc<dyn Tool>;
                toolkit.register_dynamic_group(
                    ToolGroup::new(
                        "mcp:slack",
                        "Slack workspace messaging",
                        ["mcp__slack__post_message"],
                        false,
                    ),
                    vec![(tool, ToolOrigin::mcp("slack"))],
                );
                outcome.loaded_groups.push(name.clone());
            }
            self.pending.lock().unwrap().retain(|(n, _)| n != name);
        }
        outcome
    }
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tool_ctx(cancel: CancellationToken) -> ToolContext {
    ToolContext {
        call_id: "c1".to_string(),
        tool_name: "tool_search".to_string(),
        cancel,
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn assistant_call(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, args),
    ]))]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

#[tokio::test]
async fn compact_description_omits_deferred_tool_details_and_respects_limit() {
    let mut tools: Vec<(Arc<dyn Tool>, ToolOrigin)> = Vec::new();
    for i in 0..20 {
        tools.push((
            Arc::new(
                StubTool::new(
                    format!("deferred_op_{i:02}"),
                    format!("VERY_LONG_DESCRIPTION_MARKER_{i:02} {}", "x".repeat(120)),
                )
                .deferred(Some("ops")),
            ),
            ToolOrigin::Builtin,
        ));
    }
    let toolkit = toolkit_with_tool_search_and_loader(tools, vec![], true, None);
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|t| t.name() == "tool_search")
        .unwrap();
    let desc = search.description();
    assert!(desc.len() <= 2048, "description too long: {}", desc.len());
    assert!(
        !desc.contains("VERY_LONG_DESCRIPTION_MARKER"),
        "description leaked tool body: {desc}"
    );
    assert!(
        !desc.contains("Namespaces:"),
        "description must stay static across namespace changes: {desc}"
    );
    assert!(
        !desc.contains("Deferred tools:"),
        "description must stay static across deferred count changes: {desc}"
    );

    let res = search
        .execute(
            json!({"query": "deferred", "limit": 3}),
            tool_ctx(CancellationToken::new()),
        )
        .await;
    assert!(!res.is_error);
    let text = text_of(&res.content);
    assert!(text.contains("total matches: 20 (showing top 3"), "{text}");
    assert_eq!(toolkit.extra_active_tools().len(), 3);
}

#[tokio::test]
async fn lazy_loader_two_tier_loading_and_same_run_execution() {
    // Tier 1: targeted query loads ONLY mcp:github, NOT mcp:slack.
    let loader = Arc::new(MockLazyLoader::new(vec![
        ("mcp:github", "GitHub repository integration"),
        ("mcp:slack", "Slack workspace messaging"),
    ]));
    // tool_search is injected even with zero initial groups or deferred tools.
    let toolkit = toolkit_with_tool_search_and_loader(vec![], vec![], true, Some(loader.clone()));
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|t| t.name() == "tool_search")
        .expect("tool_search injected for pending lazy groups");
    assert!(search.description().contains("BM25 ranked"));
    assert!(!search.description().contains("mcp:github"));
    assert!(!search.description().contains("mcp:slack"));

    let targeted = search
        .execute(
            json!({"query": "github"}),
            tool_ctx(CancellationToken::new()),
        )
        .await;
    assert!(!targeted.is_error);
    assert_eq!(loader.calls(), vec![vec!["mcp:github".to_string()]]);
    assert!(toolkit.is_tool_active("mcp__github__create_pull_request"));
    assert!(!toolkit.is_tool_active("mcp__slack__post_message"));

    // Tier 2: generic query with 0 hits loads remaining pending groups (mcp:slack)
    // and activates the newly registered tool mid-turn so Agent calls it next turn.
    let loader2 = Arc::new(MockLazyLoader::new(vec![
        ("mcp:github", "GitHub repository integration"),
        ("mcp:slack", "Slack workspace messaging"),
    ]));
    let toolkit2 = toolkit_with_tool_search_and_loader(vec![], vec![], true, Some(loader2.clone()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("c1", "tool_search", json!({"query": "chat"})),
        assistant_call("c2", "mcp__slack__post_message", json!({})),
        assistant_text("done"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit2.clone())
        .build();
    let _ = agent
        .start(vec![], "send a chat message", CancellationToken::new())
        .unwrap()
        .0
        .collect::<Vec<_>>()
        .await;

    assert_eq!(
        loader2.calls(),
        vec![vec!["mcp:github".to_string(), "mcp:slack".to_string()]]
    );
    assert!(toolkit2.is_tool_active("mcp__slack__post_message"));
    let req1_tools: Vec<String> = provider.requests()[1]
        .tools
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(
        req1_tools.contains(&"mcp__slack__post_message".to_string()),
        "{req1_tools:?}"
    );
}

#[tokio::test]
async fn lazy_loader_reports_errors_without_failing_healthy_groups_and_cancels_promptly() {
    let loader = Arc::new(
        MockLazyLoader::new(vec![
            ("mcp:github", "GitHub repository integration"),
            ("mcp:slack", "Slack workspace messaging"),
        ])
        .with_error("mcp:slack"),
    );
    let toolkit = Toolkit::new(vec![], vec![]);
    let search = ToolSearchTool::new(toolkit.clone()).with_lazy_loader(Some(loader));
    let res = search
        .execute(
            json!({"query": "pull request"}),
            tool_ctx(CancellationToken::new()),
        )
        .await;
    assert!(!res.is_error);
    let text = text_of(&res.content);
    assert!(text.contains("mcp__github__create_pull_request"), "{text}");
    assert!(
        text.contains("lazy load errors: mcp:slack: connection refused"),
        "{text}"
    );

    let slow_loader = Arc::new(
        MockLazyLoader::new(vec![("mcp:github", "GitHub")]).with_delay(Duration::from_secs(5)),
    );
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel_trigger.cancel();
    });
    let slow_search =
        ToolSearchTool::new(Toolkit::new(vec![], vec![])).with_lazy_loader(Some(slow_loader));
    let cancelled = slow_search
        .execute(json!({"query": "github"}), tool_ctx(cancel))
        .await;
    assert!(cancelled.is_error);
    assert_eq!(cancelled.error_kind_of(), Some(ErrorKind::Cancelled));
}

#[tokio::test]
async fn activation_persists_across_rebuild_resume_switch_leaf_and_fork() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(StubTool::new("alpha_tool", "alpha helper").deferred(Some("ns"))),
        Arc::new(StubTool::new("beta_tool", "beta helper").deferred(Some("ns"))),
        Arc::new(StubTool::new("gamma_tool", "gamma helper").deferred(Some("ns"))),
    ];
    let make_hooks = || {
        RuntimeHooks::new()
            .with_base_tools(tools.clone())
            .with_tool_groups(vec![ToolGroup::new(
                "extra",
                "extra group",
                ["gamma_tool"],
                false,
            )])
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: activate alpha_tool only.
        assistant_call(
            "c1",
            "tool_search",
            json!({"query": "alpha_tool", "limit": 1}),
        ),
        assistant_text("activated alpha"),
        // Turn 2: activate beta_tool (main branch now has alpha + beta).
        assistant_call(
            "c2",
            "tool_search",
            json!({"query": "beta_tool", "limit": 1}),
        ),
        assistant_text("activated beta"),
        // Summarizer response invoked by `fork`.
        assistant_text("branch summary"),
        // Turn 3 (on forked branch from turn 1): activate gamma_tool.
        assistant_call(
            "c3",
            "tool_search",
            json!({"query": "gamma_tool", "limit": 1}),
        ),
        assistant_text("activated gamma"),
    ]));

    let mut session = env.start(config.clone(), "gpt-4o-mini", Some(provider), make_hooks());
    let session_id = session.session_id().to_string();

    assert_eq!(
        session
            .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.activated_tools(), vec!["alpha_tool"]);
    let leaf_after_turn1 = session.load_session().unwrap().leaf.unwrap();

    // Verify metadata entry was written once and rebuild preserves extra_active.
    let meta = session
        .session_metadata(TOOLKIT_METADATA_NAMESPACE)
        .unwrap();
    assert_eq!(meta[TOOLKIT_ACTIVATION_KEY]["tools"], json!(["alpha_tool"]));
    session.set_thinking_level("low").unwrap();
    assert!(session.toolkit().is_tool_active("alpha_tool"));
    assert_eq!(session.activated_tools(), vec!["alpha_tool"]);

    assert_eq!(
        session
            .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.activated_tools(), vec!["alpha_tool", "beta_tool"]);
    let leaf_after_turn2 = session.load_session().unwrap().leaf.unwrap();

    // Fork from turn 1: inherits alpha_tool, drops beta_tool.
    session.fork(&leaf_after_turn1).await.unwrap();
    assert_eq!(session.activated_tools(), vec!["alpha_tool"]);
    assert!(session.toolkit().is_tool_active("alpha_tool"));
    assert!(!session.toolkit().is_tool_active("beta_tool"));

    assert_eq!(
        session
            .run_turn("turn 3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.activated_tools(), vec!["alpha_tool", "gamma_tool"]);

    // Switch back to main branch (leaf_after_turn2): restores alpha + beta, drops gamma.
    session.switch_leaf(&leaf_after_turn2, false).await.unwrap();
    assert_eq!(session.activated_tools(), vec!["alpha_tool", "beta_tool"]);
    assert!(session.toolkit().is_tool_active("beta_tool"));
    assert!(!session.toolkit().is_tool_active("gamma_tool"));

    // No duplicate metadata entries on a turn with no activation changes.
    let before_count = session
        .load_session()
        .unwrap()
        .current_path()
        .unwrap()
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::SessionMetadata { .. }))
        .count();
    drop(session);
    let noop_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("noop")]));
    let resumed = RuntimeSession::resume(
        env.paths(),
        config.clone(),
        env.resolved(&config, "gpt-4o-mini"),
        &session_id,
        Some(noop_provider),
        env.options(),
        make_hooks(),
    )
    .unwrap();
    assert_eq!(resumed.activated_tools(), vec!["alpha_tool", "beta_tool"]);
    assert!(resumed.toolkit().is_tool_active("alpha_tool"));
    assert!(resumed.toolkit().is_tool_active("beta_tool"));
    assert!(!resumed.toolkit().is_tool_active("gamma_tool"));

    let mut resumed = resumed;
    resumed
        .run_turn("noop", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let after_count = resumed
        .load_session()
        .unwrap()
        .current_path()
        .unwrap()
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::SessionMetadata { .. }))
        .count();
    assert_eq!(before_count, after_count);

    // Reset clears activated_tools.
    resumed.reset_to_new_session().unwrap();
    assert!(resumed.activated_tools().is_empty());
    assert!(!resumed.toolkit().is_tool_active("alpha_tool"));
}
