use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::ModelEvent;
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{Tool, ToolContext, ToolExposure, ToolOrigin};
use loom_core::toolkit::{ToolGroup, Toolkit};
use loom_core::toolkit_search::{
    DEFAULT_TOOL_SEARCH_LIMIT, MAX_TOOL_SEARCH_LIMIT, tokenize_search_terms,
};
use loom_testing::ScriptedProvider;

struct DummyTool {
    name: String,
    description: String,
    exposure: ToolExposure,
    namespace: Option<String>,
    calls: Arc<AtomicUsize>,
}

impl DummyTool {
    fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            exposure: ToolExposure::Direct,
            namespace: None,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn deferred(mut self, namespace: Option<&str>) -> Self {
        self.exposure = ToolExposure::Deferred;
        self.namespace = namespace.map(str::to_string);
        self
    }

    fn hidden(mut self) -> Self {
        self.exposure = ToolExposure::Hidden;
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for DummyTool {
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
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text(format!("{} ok", self.name))
    }
}

#[test]
fn tokenizer_splits_identifiers_camel_case_and_cjk() {
    assert_eq!(
        tokenize_search_terms("createPullRequest"),
        vec!["create", "pull", "request"]
    );
    assert_eq!(
        tokenize_search_terms("parseHTTPResponse"),
        vec!["parse", "http", "response"]
    );
    assert_eq!(
        tokenize_search_terms("mcp__github__create_issue"),
        vec!["mcp", "github", "create", "issue"]
    );
    assert_eq!(
        tokenize_search_terms("file-read:v2/path.rs"),
        vec!["file", "read", "v", "2", "path", "rs"]
    );
    assert_eq!(
        tokenize_search_terms("创建问题"),
        vec!["创", "建", "问", "题", "创建", "建问", "问题"]
    );
}

#[test]
fn bm25_ranks_name_and_multiword_queries_and_matches_cjk() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(DummyTool::new(
                "list_notes",
                "mention create pull request in docs",
            )),
            Arc::new(DummyTool::new(
                "createPullRequest",
                "open a new review request on repository",
            )),
            Arc::new(DummyTool::new("issue_manager", "用于创建问题和跟踪缺陷")),
            Arc::new(DummyTool::new("secret_issue", "创建问题").hidden()),
        ],
        vec![ToolGroup::new(
            "github",
            "source control",
            ["list_notes", "createPullRequest", "issue_manager"],
            false,
        )],
    );

    // Multi-word query across camelCase identifier ranks name match above description-only.
    let pr = toolkit.search_and_activate_with_limit("create pull request", 2);
    assert_eq!(pr.matched_tools[0], "createPullRequest");
    assert!(pr.matched_tools.contains(&"list_notes".to_string()));
    assert_eq!(pr.total_matches, 2);

    // Exact tool name match always ranks first.
    let exact = toolkit.search_and_activate_with_limit("list_notes", 5);
    assert_eq!(exact.matched_tools[0], "list_notes");

    // CJK bigram query finds matching tool and skips Hidden tool.
    let cjk = toolkit.search_and_activate_with_limit("创建问题", 5);
    assert_eq!(cjk.matched_tools, vec!["issue_manager"]);
    assert!(!toolkit.is_tool_active("secret_issue"));
}

#[test]
fn search_limit_activates_only_top_k_into_extra_active() {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for i in 0..20 {
        let name = format!("mcp__github__tool_{i:02}");
        names.push(name.clone());
        tools.push(Arc::new(DummyTool::new(name, "github repository helper")));
    }
    let toolkit = Toolkit::new(
        tools,
        vec![ToolGroup::new(
            "mcp:github",
            "github server",
            names.clone(),
            false,
        )],
    );

    let limited = toolkit.search_and_activate_with_limit("github", 3);
    assert_eq!(limited.total_matches, 20);
    assert_eq!(limited.matched_tools.len(), 3);
    assert_eq!(limited.newly_active_tools.len(), 3);
    assert_eq!(limited.matched_groups, vec!["mcp:github"]);
    assert!(toolkit.active_groups().is_empty());
    assert_eq!(toolkit.extra_active_tools().len(), 3);
    assert_eq!(toolkit.active_tools().len(), 3);

    // Clamping to 0 activates at least 1 tool.
    let min_clamped = toolkit.search_and_activate_with_limit("github", 0);
    assert_eq!(min_clamped.matched_tools.len(), 1);

    // Clamping above MAX_TOOL_SEARCH_LIMIT caps at MAX_TOOL_SEARCH_LIMIT.
    let mut many_tools: Vec<Arc<dyn Tool>> = Vec::new();
    for i in 0..(MAX_TOOL_SEARCH_LIMIT + 10) {
        many_tools.push(Arc::new(
            DummyTool::new(format!("big_tool_{i:02}"), "big searchable helper")
                .deferred(Some("big")),
        ));
    }
    let big_toolkit = Toolkit::new(many_tools, vec![]);
    let max_clamped = big_toolkit.search_and_activate_with_limit("big", 999);
    assert_eq!(max_clamped.matched_tools.len(), MAX_TOOL_SEARCH_LIMIT);
    assert_eq!(max_clamped.total_matches, MAX_TOOL_SEARCH_LIMIT + 10);

    // Default limit is DEFAULT_TOOL_SEARCH_LIMIT.
    let default_toolkit = Toolkit::new(
        (0..15)
            .map(|i| {
                Arc::new(
                    DummyTool::new(format!("def_tool_{i:02}"), "default helper")
                        .deferred(Some("def")),
                ) as Arc<dyn Tool>
            })
            .collect(),
        vec![],
    );
    let default_outcome = default_toolkit.search_and_activate("def");
    assert_eq!(
        default_outcome.matched_tools.len(),
        DEFAULT_TOOL_SEARCH_LIMIT
    );
    assert_eq!(default_outcome.total_matches, 15);
}

#[test]
fn restore_activation_ignores_unknown_and_hidden_tools() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(DummyTool::new("alpha", "alpha tool").deferred(Some("ns"))),
            Arc::new(DummyTool::new("beta", "beta tool")),
            Arc::new(DummyTool::new("secret", "hidden tool").hidden()),
        ],
        vec![ToolGroup::new("g1", "group one", ["beta"], false)],
    );

    toolkit.restore_activation(
        &["g1".to_string(), "missing_group".to_string()],
        &[
            "alpha".to_string(),
            "secret".to_string(),
            "uninstalled".to_string(),
        ],
    );

    assert_eq!(toolkit.active_groups(), vec!["g1"]);
    assert_eq!(toolkit.extra_active_tools(), vec!["alpha"]);
    assert!(toolkit.is_tool_active("alpha"));
    assert!(toolkit.is_tool_active("beta"));
    assert!(!toolkit.is_tool_active("secret"));
}

#[test]
fn dynamic_group_registration_becomes_callable_next_turn_in_agent() {
    let dyn_tool = Arc::new(DummyTool::new("dyn_echo", "dynamic echo tool"));
    let dyn_tool_handle = dyn_tool.clone();

    struct LoaderTool {
        toolkit: Toolkit,
        dyn_tool: Arc<DummyTool>,
    }

    #[async_trait]
    impl Tool for LoaderTool {
        fn name(&self) -> &str {
            "load_dyn"
        }

        fn description(&self) -> &str {
            "load dynamic group"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            let group = ToolGroup::new("dyn:svc", "dynamic service", ["dyn_echo"], false);
            let added = self.toolkit.register_dynamic_group(
                group,
                vec![(self.dyn_tool.clone(), ToolOrigin::mcp("svc"))],
            );
            assert_eq!(added, vec!["dyn_echo"]);
            // Still inactive until explicitly activated.
            assert!(!self.toolkit.is_tool_active("dyn_echo"));
            let outcome = self.toolkit.search_and_activate("dyn_echo");
            assert_eq!(outcome.newly_active_tools, vec!["dyn_echo"]);
            ToolResult::text("loaded")
        }
    }

    let base_toolkit = Toolkit::new(
        vec![],
        vec![ToolGroup::new(
            "dyn:svc",
            "placeholder",
            Vec::<String>::new(),
            false,
        )],
    );
    assert!(base_toolkit.groups_metadata().contains("dyn:svc"));
    let loader = Arc::new(LoaderTool {
        toolkit: base_toolkit.clone(),
        dyn_tool,
    });
    let toolkit = base_toolkit.with_tool(loader);

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "load_dyn", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c2", "dyn_echo", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit.clone())
        .build();

    let _ = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(dyn_tool_handle.calls(), 1);
    assert_eq!(toolkit.origin_of("dyn_echo"), Some(ToolOrigin::mcp("svc")));
    let req1_tools: Vec<String> = provider.requests()[1]
        .tools
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(
        req1_tools.contains(&"dyn_echo".to_string()),
        "{req1_tools:?}"
    );
}

#[test]
fn re_registering_dynamic_group_prunes_stale_tools() {
    let toolkit = Toolkit::new(vec![], vec![]);
    let t1 = Arc::new(DummyTool::new("svc_a", "tool a"));
    let t2 = Arc::new(DummyTool::new("svc_b", "tool b"));
    toolkit.register_dynamic_group(
        ToolGroup::new("mcp:svc", "service", ["svc_a", "svc_b"], false),
        vec![
            (t1.clone(), ToolOrigin::mcp("svc")),
            (t2, ToolOrigin::mcp("svc")),
        ],
    );
    assert!(toolkit.all_tools().iter().any(|t| t.name() == "svc_b"));

    toolkit.register_dynamic_group(
        ToolGroup::new("mcp:svc", "service", ["svc_a"], false),
        vec![(t1, ToolOrigin::mcp("svc"))],
    );
    assert!(toolkit.all_tools().iter().any(|t| t.name() == "svc_a"));
    assert!(!toolkit.all_tools().iter().any(|t| t.name() == "svc_b"));
}
