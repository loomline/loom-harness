use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_core::toolkit::{SearchOutcome, ToolGroup, Toolkit};
use loom_testing::ScriptedProvider;

struct TestTool {
    name: &'static str,
    description: &'static str,
    calls: Arc<AtomicUsize>,
}

impl TestTool {
    fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            calls: Arc::new(AtomicUsize::new(0)),
        }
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

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text(format!("{} ok {}", self.name, args))
    }
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.name().to_string()).collect()
}

fn definition_names(toolkit: &Toolkit) -> Vec<String> {
    toolkit
        .active_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect()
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

#[test]
fn grouping_defaults_and_ungrouped_visibility() {
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(TestTool::new("read", "read files")),
        Arc::new(TestTool::new("fetch", "fetch urls")),
        Arc::new(TestTool::new("web_search", "search the web")),
        Arc::new(TestTool::new("edit", "edit files")),
    ];
    let groups = vec![
        ToolGroup::new(
            "web",
            "browse the web",
            ["fetch", "web_search", "missing_tool"],
            true,
        ),
        ToolGroup::new("edit", "modify files", ["edit"], false),
    ];
    let toolkit = Toolkit::new(tools, groups);

    assert_eq!(
        names(&toolkit.all_tools()),
        vec!["read", "fetch", "web_search", "edit"]
    );
    assert_eq!(
        names(&toolkit.active_tools()),
        vec!["read", "fetch", "web_search"]
    );
    assert_eq!(
        definition_names(&toolkit),
        vec!["read", "fetch", "web_search"]
    );
    assert_eq!(toolkit.active_groups(), vec!["web"]);
    assert_eq!(toolkit.groups().len(), 2);
    assert_eq!(toolkit.groups()[0].name, "web");
    assert!(toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("fetch"));
    assert!(!toolkit.is_tool_active("edit"));
    assert!(!toolkit.is_tool_active("missing_tool"));
    assert!(!toolkit.is_tool_active("nope"));
}

#[test]
fn activate_and_deactivate_groups_with_errors() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("read", "read files")),
            Arc::new(TestTool::new("edit", "edit files")),
            Arc::new(TestTool::new("idle", "always on")),
        ],
        vec![ToolGroup::new(
            "files",
            "file access",
            ["read", "edit"],
            false,
        )],
    );
    assert!(!toolkit.is_tool_active("read"));
    assert_eq!(toolkit.activate_group("files"), Ok(true));
    assert_eq!(toolkit.activate_group("files"), Ok(false));
    assert!(toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("edit"));
    assert_eq!(toolkit.active_groups(), vec!["files"]);

    assert_eq!(toolkit.deactivate_group("files"), Ok(true));
    assert_eq!(toolkit.deactivate_group("files"), Ok(false));
    assert!(!toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("idle"));

    assert_eq!(
        toolkit.activate_group("missing"),
        Err(LoomError::config("unknown tool group: missing"))
    );
    assert_eq!(
        toolkit.deactivate_group("missing"),
        Err(LoomError::config("unknown tool group: missing"))
    );
}

#[test]
fn tool_in_multiple_groups_stays_active_while_any_group_is_active() {
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("shared", "shared tool"))],
        vec![
            ToolGroup::new("a", "group a", ["shared"], false),
            ToolGroup::new("b", "group b", ["shared"], false),
        ],
    );
    toolkit.activate_group("a").unwrap();
    assert!(toolkit.is_tool_active("shared"));
    toolkit.activate_group("b").unwrap();
    toolkit.deactivate_group("a").unwrap();
    assert!(toolkit.is_tool_active("shared"));
    toolkit.deactivate_group("b").unwrap();
    assert!(!toolkit.is_tool_active("shared"));
}

#[test]
fn search_and_activate_matches_and_reports_new_tools() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("fetch", "fetch a url")),
            Arc::new(TestTool::new("web_search", "search the web")),
            Arc::new(TestTool::new("read_file", "read a file")),
            Arc::new(TestTool::new("always", "ungrouped helper")),
        ],
        vec![
            ToolGroup::new("web", "browse web pages", ["fetch", "web_search"], false),
            ToolGroup::new("files", "local file access", ["read_file"], false),
        ],
    );

    let blank = toolkit.search_and_activate("   ");
    assert_eq!(
        blank,
        SearchOutcome {
            matched_groups: vec![],
            newly_active_tools: vec![],
            matched_namespaces: vec![],
            matched_tools: vec![],
            total_matches: 0,
        }
    );

    // Case-insensitive group/name match: BM25 ranks `web_search` (name match) ahead of `fetch`.
    let by_name = toolkit.search_and_activate("WEB");
    assert_eq!(by_name.matched_groups, vec!["web"]);
    assert_eq!(by_name.newly_active_tools, vec!["web_search", "fetch"]);
    assert!(toolkit.is_tool_active("fetch"));
    assert!(!toolkit.is_tool_active("read_file"));

    let again = toolkit.search_and_activate("web");
    assert_eq!(again.matched_groups, vec!["web"]);
    assert!(again.newly_active_tools.is_empty());

    // Group description match.
    let by_description = toolkit.search_and_activate("local");
    assert_eq!(by_description.matched_groups, vec!["files"]);
    assert_eq!(by_description.newly_active_tools, vec!["read_file"]);

    // Tool name match (already active group, nothing newly activated).
    let by_tool_name = toolkit.search_and_activate("read_file");
    assert_eq!(by_tool_name.matched_groups, vec!["files"]);
    assert!(by_tool_name.newly_active_tools.is_empty());

    // Tool description match.
    let by_tool_description = toolkit.search_and_activate("url");
    assert_eq!(by_tool_description.matched_groups, vec!["web"]);
    assert!(by_tool_description.newly_active_tools.is_empty());

    let none = toolkit.search_and_activate("zzz");
    assert!(none.matched_groups.is_empty());
    assert!(none.newly_active_tools.is_empty());
}

#[test]
fn groups_metadata_is_deterministic() {
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![
            ToolGroup::new("web", "browse the web", ["fetch", "missing"], false),
            ToolGroup::new("empty", "no tools", Vec::<String>::new(), false),
        ],
    );
    assert_eq!(
        toolkit.groups_metadata(),
        "- web: browse the web (tools: fetch, missing)\n- empty: no tools (tools: )"
    );
}

#[test]
fn toolkit_without_groups_contains_only_declared_tools() {
    let toolkit = Toolkit::new(vec![Arc::new(TestTool::new("echo", "echoes"))], vec![]);
    assert_eq!(names(&toolkit.all_tools()), vec!["echo"]);
    assert_eq!(names(&toolkit.active_tools()), vec!["echo"]);
    assert_eq!(definition_names(&toolkit), vec!["echo"]);
    assert!(!toolkit.is_tool_active("tool_search"));
    assert!(toolkit.groups_metadata().is_empty());
}

#[test]
fn agent_inactive_tool_call_yields_unknown_tool_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "fetch", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let fetch = Arc::new(TestTool::new("fetch", "fetch a url"));
    let toolkit = Toolkit::new(
        vec![fetch.clone()],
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
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error: true,
            result,
            ..
        } if tool_name == "fetch" && text_of(&result.content) == "unknown tool: fetch"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        }
    )));
    assert_eq!(fetch.calls(), 0);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                is_error,
                ..
            } if name == "fetch" => Some((text_of(content), *is_error)),
            _ => None,
        })
        .expect("unknown tool result present in second request");
    assert_eq!(result.0, "unknown tool: fetch");
    assert!(result.1);
}

#[test]
fn toolkit_takes_precedence_over_plain_tools() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![],
    );
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(TestTool::new("plain", "plain tool")))
        .toolkit(toolkit)
        .build();

    let _ = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    let tools_for: Vec<String> = provider.requests()[0]
        .tools
        .iter()
        .map(|definition| definition.name.clone())
        .collect();
    assert_eq!(tools_for, vec!["fetch"]);
}

#[test]
fn with_tool_adds_ungrouped_tool_and_preserves_active_groups() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("always", "always on")),
            Arc::new(TestTool::new("gated", "gated tool")),
        ],
        vec![
            ToolGroup::new("files", "file access", ["gated", "late"], false),
            ToolGroup::new("idle", "never on", ["late"], false),
        ],
    );
    assert_eq!(toolkit.activate_group("files"), Ok(true));
    let late = Arc::new(TestTool::new("late", "late arriving tool"));
    let derived = toolkit.with_tool(late);

    assert_eq!(names(&derived.all_tools()), vec!["always", "gated", "late"]);
    assert_eq!(
        names(&derived.active_tools()),
        vec!["always", "gated", "late"]
    );
    assert_eq!(derived.active_groups(), vec!["files"]);
    assert_eq!(derived.groups(), toolkit.groups());
    assert!(derived.is_tool_active("late"));
    assert!(derived.is_tool_active("gated"));
}

struct DeferredTestTool {
    name: &'static str,
    description: &'static str,
}

impl DeferredTestTool {
    fn new(name: &'static str, description: &'static str) -> Self {
        Self { name, description }
    }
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

    fn exposure(&self) -> loom_core::ToolExposure {
        loom_core::ToolExposure::Deferred
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("{} ok", self.name))
    }
}

#[test]
fn sticky_tail_append_activation_order_and_immediate_loadout_removal() {
    use loom_core::{Hook, ToolLoadout};

    // Register [deferred_a, direct_b, direct_c]: deferred_a is registered FIRST.
    let toolkit = Toolkit::new(
        vec![
            Arc::new(DeferredTestTool::new("deferred_a", "special alpha helper")),
            Arc::new(TestTool::new("direct_b", "direct beta tool")),
            Arc::new(TestTool::new("direct_c", "direct gamma tool")),
        ],
        vec![],
    );

    // Initially only direct tools are active in deterministic registration order.
    assert_eq!(definition_names(&toolkit), vec!["direct_b", "direct_c"]);
    assert_eq!(names(&toolkit.active_tools()), vec!["direct_b", "direct_c"]);

    // Activating deferred_a via activate_tool appends it at the tail rather
    // than reinserting it at registration index 0.
    assert_eq!(toolkit.activate_tool("deferred_a"), Ok(true));
    assert_eq!(
        definition_names(&toolkit),
        vec!["direct_b", "direct_c", "deferred_a"]
    );
    assert_eq!(
        names(&toolkit.active_tools()),
        vec!["direct_b", "direct_c", "deferred_a"]
    );

    // Same sticky tail-append behavior when activating via search_and_activate
    // and with an extra tool attached via with_tool (such as tool_search).
    let search_toolkit = Toolkit::new(
        vec![
            Arc::new(DeferredTestTool::new("deferred_a", "special alpha helper")),
            Arc::new(TestTool::new("direct_b", "direct beta tool")),
            Arc::new(TestTool::new("direct_c", "direct gamma tool")),
        ],
        vec![],
    )
    .with_tool(Arc::new(TestTool::new("tool_search", "search tools")));
    assert_eq!(
        definition_names(&search_toolkit),
        vec!["direct_b", "direct_c", "tool_search"]
    );
    let outcome = search_toolkit.search_and_activate("alpha");
    assert_eq!(outcome.newly_active_tools, vec!["deferred_a"]);
    assert_eq!(
        definition_names(&search_toolkit),
        vec!["direct_b", "direct_c", "tool_search", "deferred_a"]
    );

    // Hook::tool_loadout removing direct_b immediately omits direct_b while
    // keeping [direct_c, deferred_a] in sticky order.
    struct RemoveDirectBHook;

    #[async_trait]
    impl Hook for RemoveDirectBHook {
        async fn tool_loadout(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            loadout: &mut ToolLoadout,
        ) -> Result<(), LoomError> {
            loadout.disable("direct_b");
            Ok(())
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit)
        .hook(Arc::new(RemoveDirectBHook))
        .build();

    let _ = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    let exposed: Vec<String> = provider.requests()[0]
        .tools
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(exposed, vec!["direct_c", "deferred_a"]);
}

#[test]
fn hidden_declarations_omit_from_model_and_reject_direct_calls_but_allow_nested_execute() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("visible", "visible tool")),
            Arc::new(TestTool::new("internal_helper", "helper tool")),
        ],
        vec![],
    );
    let mut loadout = toolkit.loadout();
    assert!(loadout.hide_declaration("internal_helper"));
    assert!(loadout.is_declaration_hidden("internal_helper"));
    assert!(!loadout.enable("internal_helper"));
    assert!(!loadout.hide_declaration("missing_tool"));
    let overlaid = toolkit.apply_loadout(loadout);

    assert_eq!(definition_names(&overlaid), vec!["visible"]);
    assert!(!overlaid.is_tool_active("internal_helper"));
    assert_eq!(overlaid.activate_tool("internal_helper"), Ok(false));
    assert!(
        overlaid
            .nested_tools_with_origins()
            .iter()
            .any(|(tool, _)| tool.name() == "internal_helper")
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::ToolCall {
                id: "call-1".to_string(),
                name: "internal_helper".to_string(),
                arguments: serde_json::json!({}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(overlaid)
        .build();

    let events = block_on(
        agent
            .start(vec![], "try hidden", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    let exposed: Vec<String> = provider.requests()[0]
        .tools
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(exposed, vec!["visible"]);

    let tool_end = events.iter().find_map(|event| match event {
        loom_core::AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
        _ => None,
    });
    assert!(tool_end.expect("tool call end").is_error);

    let nested = block_on(agent.execute_nested_tool(
        "internal_helper",
        serde_json::json!({}),
        None,
        1,
        CancellationToken::new(),
    ))
    .expect("nested execute should succeed for hidden declaration");
    assert!(!nested.is_error);
}

#[test]
fn nested_loadout_overlay_prevents_unhiding_outer_hidden_declaration() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("visible", "visible tool")),
            Arc::new(TestTool::new("guarded", "guarded tool")),
        ],
        vec![],
    );
    let mut outer = toolkit.loadout();
    assert!(outer.hide_declaration("guarded"));
    let outer_toolkit = toolkit.apply_loadout(outer);

    let mut inner = outer_toolkit.loadout();
    assert!(inner.unhide_declaration("guarded"));
    let inner_toolkit = outer_toolkit.apply_loadout(inner);

    assert!(!inner_toolkit.is_tool_active("guarded"));
    assert!(inner_toolkit.hidden_declarations().contains("guarded"));
}

#[test]
fn description_overrides_update_model_definitions_without_mutating_tool_spec() {
    let tool = Arc::new(TestTool::new("alpha", "original description"));
    let toolkit = Toolkit::new(vec![tool.clone()], vec![]);

    let mut loadout = toolkit.loadout();
    assert!(loadout.override_description("alpha", "tailored description"));
    assert!(!loadout.override_description("alpha", "tailored description"));
    assert_eq!(
        loadout.description_override("alpha"),
        Some("tailored description")
    );
    assert!(!loadout.override_description("missing", "ignored"));
    let overlaid = toolkit.apply_loadout(loadout);

    let defs = overlaid.active_definitions();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].description, "tailored description");
    assert_eq!(
        overlaid.user_visible_definitions()[0].description,
        "tailored description"
    );
    assert_eq!(tool.description(), "original description");
    assert_eq!(
        toolkit.active_definitions()[0].description,
        "original description"
    );
}

#[test]
fn tool_search_excludes_overlay_denied_and_hidden_declaration_tools() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(DeferredTestTool::new("alpha_allowed", "alpha query match")),
            Arc::new(DeferredTestTool::new("alpha_denied", "alpha query match")),
            Arc::new(DeferredTestTool::new(
                "alpha_hidden_decl",
                "alpha query match",
            )),
            Arc::new(DeferredTestTool::new(
                "alpha_outside_ceiling",
                "alpha query match",
            )),
        ],
        vec![],
    );
    let mut loadout = toolkit.loadout();
    loadout.disable("alpha_denied");
    loadout.hide_declaration("alpha_hidden_decl");
    loadout.allow_only(["alpha_allowed", "alpha_denied", "alpha_hidden_decl"]);
    let overlaid = toolkit.apply_loadout(loadout);

    let outcome = overlaid.search_and_activate_with_limit("alpha", 10);
    assert_eq!(outcome.matched_tools, vec!["alpha_allowed"]);
    assert_eq!(outcome.newly_active_tools, vec!["alpha_allowed"]);
    assert_eq!(outcome.total_matches, 1);
}

#[test]
fn migrate_state_preserves_activation_order_dynamic_groups_and_monotonic_generation() {
    let base = || -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(TestTool::new("base_tool", "base tool")),
            Arc::new(DeferredTestTool::new("alpha_deferred", "alpha deferred")),
            Arc::new(DeferredTestTool::new("zeta_deferred", "zeta deferred")),
            Arc::new(DeferredTestTool::new("mid_deferred", "mid deferred")),
        ]
    };
    let mut previous = Toolkit::new(base(), vec![]);
    assert_eq!(previous.activate_tool("zeta_deferred"), Ok(true));
    assert_eq!(previous.activate_tool("alpha_deferred"), Ok(true));
    let dyn_group = ToolGroup::new("dyn_ops", "dynamic ops", ["dyn_tool"], true);
    previous.register_dynamic_group(
        dyn_group,
        vec![(
            Arc::new(TestTool::new("dyn_tool", "dynamic tool")),
            loom_core::ToolOrigin::Builtin,
        )],
    );
    let gen_before = previous.bump_catalog_generation();
    assert_eq!(gen_before, 2);
    assert_eq!(
        definition_names(&previous),
        vec!["base_tool", "zeta_deferred", "alpha_deferred", "dyn_tool"]
    );

    let rebuilt = Toolkit::new(base(), vec![]);
    rebuilt.migrate_state_from(&previous);

    assert_eq!(
        definition_names(&rebuilt),
        vec!["base_tool", "zeta_deferred", "alpha_deferred", "dyn_tool"],
        "sticky activation order and dynamic tools must survive rebuild unchanged"
    );
    assert!(
        rebuilt.groups().iter().any(|g| g.name == "dyn_ops"),
        "dynamic tool groups must survive rebuild"
    );
    assert_eq!(
        rebuilt.catalog_generation(),
        gen_before,
        "identical active tool prefix must not bump catalog_generation"
    );
}

#[test]
fn migrate_state_prunes_removed_and_revoked_tools_and_bumps_generation() {
    let mut previous = Toolkit::new(
        vec![
            Arc::new(TestTool::new("base_tool", "base tool")),
            Arc::new(DeferredTestTool::new("zeta_deferred", "zeta deferred")),
            Arc::new(DeferredTestTool::new("alpha_deferred", "alpha deferred")),
        ],
        vec![ToolGroup::new("opt_group", "optional", ["opt_tool"], true)],
    );
    assert_eq!(previous.activate_tool("zeta_deferred"), Ok(true));
    assert_eq!(previous.activate_tool("alpha_deferred"), Ok(true));
    assert_eq!(previous.deactivate_group("opt_group"), Ok(true));
    previous.register_dynamic_group(
        ToolGroup::new("dyn_ops", "dynamic ops", ["dyn_keep", "dyn_revoke"], true),
        vec![
            (
                Arc::new(TestTool::new("dyn_keep", "kept dynamic tool")),
                loom_core::ToolOrigin::Extension("ext-keep".to_string()),
            ),
            (
                Arc::new(TestTool::new("dyn_revoke", "revoked dynamic tool")),
                loom_core::ToolOrigin::Extension("ext-revoked".to_string()),
            ),
        ],
    );
    let gen_before = previous.bump_catalog_generation();

    // Rebuild without `zeta_deferred` and with policy denying `dyn_revoke`.
    let rebuilt = Toolkit::new(
        vec![
            Arc::new(TestTool::new("base_tool", "base tool")),
            Arc::new(DeferredTestTool::new("alpha_deferred", "alpha deferred")),
        ],
        vec![ToolGroup::new("opt_group", "optional", ["opt_tool"], true)],
    );
    rebuilt.migrate_state_from_filtered(&previous, |name, _origin| name != "dyn_revoke");

    assert_eq!(
        definition_names(&rebuilt),
        vec!["base_tool", "alpha_deferred", "dyn_keep"],
        "removed base tools and revoked dynamic tools must be pruned while preserving order of survivors"
    );
    assert!(
        rebuilt.origin_of("dyn_revoke").is_none(),
        "revoked dynamic tool must not exist in rebuilt catalog"
    );
    assert!(
        !rebuilt.active_groups().iter().any(|g| g == "opt_group"),
        "explicitly deactivated default-active group must stay deactivated across rebuild"
    );
    assert_eq!(
        rebuilt.catalog_generation(),
        gen_before + 1,
        "pruning active tools must monotonically bump catalog_generation"
    );
}

#[test]
fn migrate_state_prunes_superseded_dynamic_group_entries_when_promoted_to_base_group() {
    let mut previous = Toolkit::new(
        vec![Arc::new(TestTool::new("base_tool", "base tool"))],
        vec![],
    );
    // Register an inactive dynamic group containing tool_a and tool_b.
    previous.register_dynamic_group(
        ToolGroup::new("ops", "ops group", ["tool_a", "tool_b"], false),
        vec![
            (
                Arc::new(TestTool::new("tool_a", "a")),
                loom_core::ToolOrigin::Mcp("srv".to_string()),
            ),
            (
                Arc::new(TestTool::new("tool_b", "b")),
                loom_core::ToolOrigin::Mcp("srv".to_string()),
            ),
        ],
    );
    assert!(!previous.is_tool_active("tool_b"));

    // Promote "ops" to a base group that now only defines tool_a.
    let rebuilt_inactive = Toolkit::new(
        vec![
            Arc::new(TestTool::new("base_tool", "base tool")),
            Arc::new(TestTool::new("tool_a", "a")),
        ],
        vec![ToolGroup::new("ops", "ops group", ["tool_a"], false)],
    );
    rebuilt_inactive.migrate_state_from(&previous);
    assert!(
        rebuilt_inactive.origin_of("tool_b").is_none(),
        "dropped member of superseded dynamic group must not leak into rebuilt catalog"
    );
    assert!(
        !rebuilt_inactive.is_tool_active("tool_b"),
        "dropped member of superseded dynamic group must not escalate into an active Direct tool"
    );

    // Also verify generation bumps when the superseded group was active.
    assert_eq!(previous.activate_group("ops"), Ok(true));
    assert!(previous.is_tool_active("tool_b"));
    let gen_before = previous.bump_catalog_generation();
    let rebuilt_active = Toolkit::new(
        vec![
            Arc::new(TestTool::new("base_tool", "base tool")),
            Arc::new(TestTool::new("tool_a", "a")),
        ],
        vec![ToolGroup::new("ops", "ops group", ["tool_a"], false)],
    );
    rebuilt_active.migrate_state_from(&previous);
    assert!(rebuilt_active.origin_of("tool_b").is_none());
    assert_eq!(
        rebuilt_active.catalog_generation(),
        gen_before + 1,
        "dropping a previously active tool from a promoted base group must bump catalog_generation"
    );
}

#[test]
fn migrate_state_preserves_deactivated_default_group_when_previous_has_no_active_tools() {
    // Also cover the prev_gen == 1 case (inactive group in previous rebuilt
    // with default_active = true), which previously hit the early-return guard.
    let previous_gen1 = Toolkit::new(
        vec![Arc::new(TestTool::new("only_tool", "only tool"))],
        vec![ToolGroup::new("solo", "solo group", ["only_tool"], false)],
    );
    assert_eq!(previous_gen1.catalog_generation(), 1);
    assert!(previous_gen1.active_tools().is_empty());

    let rebuilt_gen1 = Toolkit::new(
        vec![Arc::new(TestTool::new("only_tool", "only tool"))],
        vec![ToolGroup::new("solo", "solo group", ["only_tool"], true)],
    );
    rebuilt_gen1.migrate_state_from(&previous_gen1);
    assert!(
        !rebuilt_gen1.active_groups().iter().any(|g| g == "solo"),
        "inactive known group must stay inactive even when previous had no active tools and gen == 1"
    );
    assert!(rebuilt_gen1.active_tools().is_empty());

    let previous = Toolkit::new(
        vec![Arc::new(TestTool::new("only_tool", "only tool"))],
        vec![ToolGroup::new("solo", "solo group", ["only_tool"], true)],
    );
    assert!(previous.is_tool_active("only_tool"));
    assert_eq!(previous.deactivate_group("solo"), Ok(true));
    assert!(previous.active_tools().is_empty());

    let rebuilt = Toolkit::new(
        vec![Arc::new(TestTool::new("only_tool", "only tool"))],
        vec![ToolGroup::new("solo", "solo group", ["only_tool"], true)],
    );
    rebuilt.migrate_state_from(&previous);
    assert!(
        !rebuilt.active_groups().iter().any(|g| g == "solo"),
        "deactivated default_active group must not resurrect when previous has no active tools"
    );
    assert!(rebuilt.active_tools().is_empty());
}

#[test]
fn migrate_state_never_decreases_catalog_generation_with_local_bumps() {
    let previous = Toolkit::new(vec![Arc::new(TestTool::new("alpha", "alpha v1"))], vec![]);
    assert_eq!(previous.catalog_generation(), 1);

    let base = Toolkit::new(vec![Arc::new(TestTool::new("alpha", "alpha v1"))], vec![]);
    // Create a derived view with local_generation_bumps = 2 while shared
    // dynamic.catalog_generation starts at 1 (total = 3).
    let derived1 = base.with_replaced_tool(Arc::new(TestTool::new("alpha", "alpha v2")));
    let derived2 = derived1.with_replaced_tool(Arc::new(TestTool::new("alpha", "alpha v3")));
    let sibling_before = base.catalog_generation();
    let derived_before = derived2.catalog_generation();
    assert_eq!(sibling_before, 1);
    assert_eq!(derived_before, 3);

    derived2.migrate_state_from(&previous);
    assert!(
        base.catalog_generation() >= sibling_before,
        "migrating onto a derived view must never decrease shared catalog_generation below 1"
    );
    assert!(
        derived2.catalog_generation() >= derived_before,
        "migrating onto a derived view with local bumps must never decrease its catalog_generation"
    );
}

#[test]
fn with_replaced_tool_origin_bumps_generation_when_active_visibility_changes() {
    use loom_core::ToolExposure;

    struct ExposedTool {
        exposure: ToolExposure,
    }

    #[async_trait]
    impl Tool for ExposedTool {
        fn name(&self) -> &str {
            "alpha"
        }

        fn description(&self) -> &str {
            "same description"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        fn exposure(&self) -> ToolExposure {
            self.exposure
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    let base = Toolkit::new(
        vec![Arc::new(ExposedTool {
            exposure: ToolExposure::Direct,
        })],
        vec![],
    );
    let gen_before = base.catalog_generation();

    let hidden = base.with_replaced_tool(Arc::new(ExposedTool {
        exposure: ToolExposure::Hidden,
    }));
    assert!(
        hidden.catalog_generation() > gen_before,
        "replacing an active Direct tool with a Hidden tool of identical metadata must bump catalog_generation"
    );
    assert!(hidden.active_tools().is_empty());

    let restored = hidden.with_replaced_tool(Arc::new(ExposedTool {
        exposure: ToolExposure::Direct,
    }));
    assert!(
        restored.catalog_generation() > hidden.catalog_generation(),
        "replacing a Hidden tool with an active Direct tool must bump catalog_generation"
    );
    assert_eq!(restored.active_tools().len(), 1);
}
