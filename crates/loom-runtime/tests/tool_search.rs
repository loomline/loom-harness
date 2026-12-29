use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{ExecutionMode, Tool, ToolContext, ToolExposure, ToolOrigin};
use loom_core::toolkit::{ToolGroup, Toolkit};
use loom_runtime::tools::{
    ToolSearchTool, toolkit_with_tool_search, toolkit_with_tool_search_with_origins,
    toolkit_with_tool_search_with_origins_policy,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

struct TestTool {
    name: &'static str,
    description: &'static str,
    calls: Arc<AtomicUsize>,
    exposure: ToolExposure,
    namespace: Option<&'static str>,
    default_active: bool,
}

impl TestTool {
    fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            calls: Arc::new(AtomicUsize::new(0)),
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
        }
    }

    fn exposure(mut self, exposure: ToolExposure, namespace: Option<&'static str>) -> Self {
        self.exposure = exposure;
        self.namespace = namespace;
        self.default_active = !matches!(exposure, ToolExposure::Deferred | ToolExposure::Hidden);
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for TestTool {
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
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.namespace
    }

    fn default_active(&self) -> bool {
        self.default_active
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text(format!("{} ok {}", self.name, args))
    }
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.name().to_string()).collect()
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

fn tool_context(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[test]
fn toolkit_with_tool_search_injects_description_and_parameters() {
    let toolkit = toolkit_with_tool_search(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![
            ToolGroup::new("web", "browse the web", ["fetch", "missing"], false),
            ToolGroup::new("empty", "no tools", Vec::<String>::new(), false),
        ],
    );
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    let description = search.description();
    assert!(description.contains("BM25 ranked"));
    assert!(!description.contains("Available groups:"));
    assert!(!description.contains("fetch a url"));
    assert_eq!(
        search.parameters(),
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords naming a tool, group, or capability to activate"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum tools to activate (default 8, max 32)",
                    "minimum": 1,
                    "maximum": 32
                }
            },
            "required": ["query"]
        })
    );
}

#[test]
fn toolkit_without_groups_has_no_tool_search() {
    let toolkit = toolkit_with_tool_search(vec![Arc::new(TestTool::new("echo", "echoes"))], vec![]);
    assert_eq!(names(&toolkit.all_tools()), vec!["echo"]);
    assert_eq!(names(&toolkit.active_tools()), vec!["echo"]);
    assert!(!toolkit.is_tool_active("tool_search"));
}

#[test]
fn existing_tool_search_tool_is_not_replaced() {
    let toolkit = toolkit_with_tool_search(
        vec![
            Arc::new(TestTool::new("tool_search", "custom search")),
            Arc::new(TestTool::new("fetch", "fetch a url")),
        ],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    assert_eq!(names(&toolkit.all_tools()), vec!["tool_search", "fetch"]);
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    assert_eq!(search.description(), "custom search");
}

#[test]
fn tool_search_reports_no_match_and_invalid_arguments() {
    let toolkit = toolkit_with_tool_search(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();

    let no_match = block_on(search.execute(json!({"query": "zzz"}), tool_context("tool_search")));
    assert!(!no_match.is_error);
    assert_eq!(
        text_of(&no_match.content),
        "no tools matched; available groups: web"
    );

    let invalid = block_on(search.execute(json!({}), tool_context("tool_search")));
    assert!(invalid.is_error);
    assert!(text_of(&invalid.content).starts_with("invalid arguments:"));
}

#[test]
fn tool_search_activation_is_visible_through_derived_toolkit() {
    let toolkit = toolkit_with_tool_search(
        vec![
            Arc::new(TestTool::new("fetch", "fetch a url")),
            Arc::new(TestTool::new("read_file", "read a file")),
        ],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let derived = toolkit.with_tool(Arc::new(TestTool::new("late", "late tool")));
    let search = derived
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    let result = block_on(search.execute(json!({"query": "web"}), tool_context("tool_search")));
    assert!(!result.is_error);
    assert!(derived.is_tool_active("fetch"));
    assert!(derived.is_tool_active("late"));
    assert!(names(&derived.active_tools()).contains(&"fetch".to_string()));
}

#[test]
fn agent_tool_search_activates_group_for_next_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "tool_search", json!({"query": "web"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c2", "fetch", json!({"url": "x"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let fetch = Arc::new(TestTool::new("fetch", "fetch a url"));
    let toolkit = toolkit_with_tool_search(
        vec![
            fetch.clone(),
            Arc::new(TestTool::new("read_file", "read a file")),
        ],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit)
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        }
    )));
    assert_eq!(fetch.calls(), 1);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let tools_for = |index: usize| -> Vec<String> {
        requests[index]
            .tools
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    };
    assert_eq!(tools_for(0), vec!["read_file", "tool_search"]);
    assert_eq!(tools_for(1), vec!["read_file", "tool_search", "fetch"]);
    assert_eq!(tools_for(2), vec!["read_file", "tool_search", "fetch"]);

    let search_result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                ..
            } if name == "tool_search" => Some(text_of(content)),
            _ => None,
        })
        .expect("tool_search result present in second request");
    assert!(search_result.contains("matched groups: web"));
    assert!(search_result.contains("newly activated tools: fetch"));
}

#[test]
fn tool_search_tool_constructed_directly() {
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let search = ToolSearchTool::new(toolkit);
    let result = block_on(search.execute(json!({"query": "web"}), tool_context("tool_search")));
    assert!(!result.is_error);
    assert!(text_of(&result.content).contains("matched groups: web"));
}

#[test]
fn tool_search_discovers_deferred_tools_and_namespaces_and_excludes_hidden() {
    let toolkit = toolkit_with_tool_search_with_origins(
        vec![
            (
                Arc::new(TestTool::new("read_file", "read a file")) as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(
                    TestTool::new("fetch", "fetch a url")
                        .exposure(ToolExposure::Deferred, Some("web")),
                ),
                ToolOrigin::extension("ext"),
            ),
            (
                Arc::new(
                    TestTool::new("secret_tool", "hidden secret")
                        .exposure(ToolExposure::Hidden, Some("secret")),
                ),
                ToolOrigin::extension("ext"),
            ),
        ],
        vec![],
    );
    assert_eq!(
        names(&toolkit.all_tools()),
        vec!["read_file", "fetch", "secret_tool", "tool_search"]
    );
    assert_eq!(toolkit.origin_of("tool_search"), Some(ToolOrigin::Builtin));
    assert_eq!(toolkit.origin_of("read_file"), Some(ToolOrigin::Builtin));
    assert_eq!(
        toolkit.origin_of("fetch"),
        Some(ToolOrigin::extension("ext"))
    );
    assert!(!toolkit.is_tool_active("fetch"));
    assert!(!toolkit.is_tool_active("secret_tool"));

    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    let description = search.description();
    assert!(!description.contains("Namespaces:"), "{description}");
    assert!(!description.contains("Deferred tools:"), "{description}");
    assert!(!description.contains("fetch a url"), "{description}");
    assert!(!description.contains("secret"), "{description}");
    assert!(!description.contains("secret_tool"), "{description}");

    let hidden = block_on(search.execute(json!({"query": "secret"}), tool_context("tool_search")));
    assert!(!hidden.is_error);
    assert_eq!(
        text_of(&hidden.content),
        "no tools matched; available groups: (none)\navailable namespaces: web\navailable deferred tools: 1"
    );

    let activated = block_on(search.execute(json!({"query": "web"}), tool_context("tool_search")));
    assert!(!activated.is_error);
    assert_eq!(
        text_of(&activated.content),
        "matched groups: none\nmatched namespaces: web\nmatched tools: fetch\nnewly activated tools: fetch"
    );
    assert!(toolkit.is_tool_active("fetch"));
    assert!(!toolkit.is_tool_active("secret_tool"));
}

#[test]
fn tool_search_respects_loadout_overlay_denials() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("read_file", "read a file")),
            Arc::new(
                TestTool::new("fetch", "fetch a url").exposure(ToolExposure::Deferred, Some("web")),
            ),
        ],
        vec![],
    );
    let mut loadout = toolkit.loadout();
    assert!(loadout.disable("fetch"));
    let derived = toolkit.apply_loadout(loadout);
    let search = ToolSearchTool::new(derived.clone());
    let result = block_on(search.execute(json!({"query": "fetch"}), tool_context("tool_search")));
    assert!(!result.is_error);
    assert_eq!(
        text_of(&result.content),
        "no tools matched; available groups: (none)\navailable namespaces: web\navailable deferred tools: 1"
    );
    assert!(!derived.is_tool_active("fetch"));
    assert!(!toolkit.is_tool_active("fetch"));
}

#[test]
fn tool_search_declares_sequential_read_only_metadata() {
    let toolkit = toolkit_with_tool_search(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    assert_eq!(search.execution_mode(), ExecutionMode::Sequential);
    assert!(search.annotations().read_only_hint);
    assert!(search.is_read_only());
    assert!(!search.is_concurrency_safe());
}

#[test]
fn injection_policy_switch_keeps_groups_without_search_tool() {
    let tools = vec![(
        Arc::new(TestTool::new("fetch", "fetch a url")) as Arc<dyn Tool>,
        ToolOrigin::Builtin,
    )];
    let groups = vec![ToolGroup::new("web", "browse the web", ["fetch"], false)];
    let toolkit = toolkit_with_tool_search_with_origins_policy(tools, groups, false);
    assert_eq!(names(&toolkit.all_tools()), vec!["fetch"]);
    assert_eq!(toolkit.groups().len(), 1);
}

struct StubLazyLoader {
    pending: Vec<(String, String)>,
}

#[async_trait]
impl loom_runtime::LazyGroupLoader for StubLazyLoader {
    fn pending_groups(&self) -> Vec<(String, String)> {
        self.pending.clone()
    }

    async fn load_groups(
        &self,
        _group_names: &[String],
        _toolkit: &Toolkit,
        _cancel: CancellationToken,
    ) -> loom_runtime::LazyGroupLoadOutcome {
        loom_runtime::LazyGroupLoadOutcome::default()
    }
}

#[test]
fn tool_search_description_is_deterministic_across_group_insertion_orders() {
    let groups_a = vec![
        ToolGroup::new("zeta", "z", Vec::<String>::new(), false),
        ToolGroup::new("alpha", "a", Vec::<String>::new(), false),
        ToolGroup::new("middle", "m", Vec::<String>::new(), false),
    ];
    let groups_b = vec![
        ToolGroup::new("middle", "m", Vec::<String>::new(), false),
        ToolGroup::new("zeta", "z", Vec::<String>::new(), false),
        ToolGroup::new("alpha", "a", Vec::<String>::new(), false),
    ];
    let loader_a = Arc::new(StubLazyLoader {
        pending: vec![
            ("mcp:z".to_string(), "z".to_string()),
            ("mcp:a".to_string(), "a".to_string()),
            ("alpha".to_string(), "dup".to_string()),
        ],
    });
    let loader_b = Arc::new(StubLazyLoader {
        pending: vec![
            ("mcp:a".to_string(), "a".to_string()),
            ("alpha".to_string(), "dup".to_string()),
            ("mcp:z".to_string(), "z".to_string()),
        ],
    });

    let tk_a = loom_runtime::tools::toolkit_with_tool_search_and_loader(
        Vec::new(),
        groups_a,
        true,
        Some(loader_a),
    );
    let tk_b = loom_runtime::tools::toolkit_with_tool_search_and_loader(
        Vec::new(),
        groups_b,
        true,
        Some(loader_b),
    );

    let desc_a = tk_a
        .all_tools()
        .into_iter()
        .find(|t| t.name() == "tool_search")
        .unwrap()
        .description()
        .to_string();
    let desc_b = tk_b
        .all_tools()
        .into_iter()
        .find(|t| t.name() == "tool_search")
        .unwrap()
        .description()
        .to_string();

    assert_eq!(desc_a, desc_b);
    assert!(
        !desc_a.contains("Available groups:"),
        "tool_search description must stay static across group order/counts: {desc_a}"
    );
}
