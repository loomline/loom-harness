use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ContextTransform, ErrorKind, Hook, HookRegistry, LoomError,
    Middleware, ModelCallNext, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest, Tool, ToolContext, ToolExposure, ToolOrigin, ToolResult, ToolScope, Toolkit,
    Verdict,
};
use loom_policy::PermissionRule;
use serde_json::{Value, json};

use loom_subagent::{
    ChildDerivationOptions, CoordinatorHandler, ParentContext, RESPOND_TO_COORDINATOR_TOOL_NAME,
    RespondToCoordinatorTool, SubagentDefinition, SubagentPermissionSnapshot, derive_child_context,
};

struct NamedTool {
    name: String,
    scope: ToolScope,
    exposure: ToolExposure,
}

impl NamedTool {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            scope: ToolScope::All,
            exposure: ToolExposure::Direct,
        }
    }

    fn deferred(name: &str) -> Self {
        Self {
            exposure: ToolExposure::Deferred,
            ..Self::new(name)
        }
    }

    fn main_only(name: &str) -> Self {
        Self {
            scope: ToolScope::Main,
            ..Self::new(name)
        }
    }
}

#[async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.name.clone())
    }
}

struct MarkerHook;

#[async_trait]
impl Hook for MarkerHook {
    async fn transform_input(&self, _input: &mut AgentInput) -> Result<(), LoomError> {
        Ok(())
    }

    async fn transform_context(
        &self,
        _context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn before_provider_request(
        &self,
        _request: &mut loom_core::ModelRequest,
    ) -> Result<Verdict, LoomError> {
        Ok(Verdict::Continue)
    }

    async fn on_event(&self, _event: &loom_core::HookEvent) -> Result<(), LoomError> {
        Ok(())
    }
}

struct MarkerMiddleware;

#[async_trait]
impl Middleware for MarkerMiddleware {
    async fn model_call(
        &self,
        request: loom_core::ModelRequest,
        next: ModelCallNext,
    ) -> loom_core::ModelStream {
        next(request).await
    }
}

fn write_request() -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        "write",
        json!({"path": "notes.txt"}),
        PermissionMode::new("default"),
        false,
    )
    .with_annotations(loom_core::ToolAnnotations::default().with_file_edit_hint(true))
}

fn read_request() -> PermissionRequest {
    PermissionRequest::new(
        "call-2",
        "read",
        json!({"path": "notes.txt"}),
        PermissionMode::new("default"),
        true,
    )
    .with_annotations(loom_core::ToolAnnotations::default().with_shell_command_arg("command"))
}

fn exit_plan_request() -> PermissionRequest {
    PermissionRequest::new(
        "call-3",
        "exit_plan_mode",
        json!({}),
        PermissionMode::new("default"),
        false,
    )
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[test]
fn permission_narrowing_keeps_ask_and_never_widens() {
    let parent = SubagentPermissionSnapshot::new(
        PermissionMode::new("default"),
        vec![PermissionRule::new(
            "write",
            PermissionDecision::ask("confirm write"),
        )],
        false,
    );
    let child = parent.narrowed_by_mode(Some(&PermissionMode::new("bypass")));
    assert_eq!(child.mode().as_str(), PermissionMode::DEFAULT);
    assert_eq!(
        child.evaluate(&write_request()),
        PermissionDecision::ask("confirm write")
    );

    let bypass_with_ask_rule = SubagentPermissionSnapshot::new(
        PermissionMode::new("bypass"),
        vec![PermissionRule::new(
            "write",
            PermissionDecision::ask("confirm write"),
        )],
        false,
    );
    assert_eq!(
        bypass_with_ask_rule.evaluate(&write_request()),
        PermissionDecision::ask("confirm write")
    );
    assert_eq!(
        bypass_with_ask_rule.evaluate(&read_request()),
        PermissionDecision::allow()
    );

    let dont_ask_child = parent.narrowed_by_mode(Some(&PermissionMode::new("dont-ask")));
    assert_eq!(dont_ask_child.mode().as_str(), PermissionMode::DONT_ASK);
    assert!(
        matches!(
            dont_ask_child.evaluate(&write_request()),
            PermissionDecision::Deny { .. }
        ),
        "narrowed mode must not widen a parent ask"
    );
    assert_eq!(
        dont_ask_child.evaluate(&read_request()),
        PermissionDecision::allow(),
        "read-only tools stay allowed under mode narrowing"
    );

    let restricted = parent.narrowed(Some(Arc::new(loom_policy::PolicyEngine::new(
        PermissionMode::new("dont-ask"),
    ))));
    assert!(
        matches!(
            restricted.evaluate(&write_request()),
            PermissionDecision::Deny { .. }
        ),
        "the narrowed policy intersects the parent snapshot"
    );
}

#[test]
fn plan_mode_propagates_to_children_and_restricts_tools() {
    let parent = SubagentPermissionSnapshot::new(PermissionMode::new("bypass"), Vec::new(), true)
        .with_plan_ask_predicate(
            |request| request.tool_name == "exit_plan_mode",
            "approve plan before leaving plan mode",
        );
    assert!(parent.is_plan_mode());
    let child = parent.narrowed_by_mode(Some(&PermissionMode::new("default")));
    assert!(child.is_plan_mode());
    assert_eq!(child.mode().as_str(), PermissionMode::DEFAULT);
    assert_eq!(child.metadata()["plan_mode"], json!(true));
    assert_eq!(child.metadata()["permission_mode"], json!("default"));

    assert_eq!(
        child.evaluate(&write_request()),
        PermissionDecision::deny(
            "plan mode is read-only; tool `write` is unavailable until the plan is approved"
        )
    );
    assert_eq!(child.evaluate(&read_request()), PermissionDecision::allow());
    assert_eq!(
        child.evaluate(&exit_plan_request()),
        PermissionDecision::ask("approve plan before leaving plan mode")
    );

    let grandchild = child.narrowed_by_mode(None);
    assert!(grandchild.is_plan_mode());
    assert_eq!(
        grandchild.evaluate(&write_request()),
        PermissionDecision::deny(
            "plan mode is read-only; tool `write` is unavailable until the plan is approved"
        )
    );

    let policy = child.policy();
    assert_eq!(
        policy.evaluate(&write_request()),
        child.evaluate(&write_request())
    );
}

#[test]
fn respond_to_coordinator_tool_reports_through_generic_handler() {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let recorded = reports.clone();
    let handler: CoordinatorHandler = Arc::new(move |text: String| {
        recorded.lock().unwrap().push(text);
        Ok(())
    });
    let tool = RespondToCoordinatorTool::new("child-1", handler);
    assert_eq!(tool.name(), RESPOND_TO_COORDINATOR_TOOL_NAME);
    assert_eq!(tool.execution_mode(), loom_core::ExecutionMode::Sequential);
    assert!(!tool.is_read_only());
    assert!(!tool.is_concurrency_safe());

    let ctx = tool_ctx(RESPOND_TO_COORDINATOR_TOOL_NAME);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let result = runtime.block_on(tool.execute(
        json!({"summary": "progress", "message": "halfway"}),
        ctx.clone(),
    ));
    assert!(!result.is_error);
    assert_eq!(reports.lock().unwrap().as_slice(), ["progress\nhalfway"]);

    let message_only = runtime.block_on(tool.execute(
        json!({"summary": "  ", "message": "message only"}),
        ctx.clone(),
    ));
    assert!(!message_only.is_error);
    assert_eq!(
        reports.lock().unwrap().as_slice(),
        ["progress\nhalfway", "message only"]
    );

    let failing = RespondToCoordinatorTool::new(
        "child-2",
        Arc::new(|_| Err(LoomError::tool("parent missing"))),
    );
    let failed = runtime.block_on(failing.execute(json!({"summary": "s", "message": "m"}), ctx));
    assert!(failed.is_error);
    assert_eq!(failed.error.unwrap().kind, ErrorKind::ToolError);
}

#[test]
fn child_derivation_inherits_context_and_injects_non_removable_responder() {
    let parent_permission = SubagentPermissionSnapshot::new(
        PermissionMode::new("default"),
        vec![PermissionRule::new(
            "write",
            PermissionDecision::ask("confirm write"),
        )],
        false,
    );
    let read: Arc<dyn Tool> = Arc::new(NamedTool::deferred("read"));
    let write: Arc<dyn Tool> = Arc::new(NamedTool::new("write"));
    let custom: Arc<dyn Tool> = Arc::new(NamedTool::new("custom_tool"));
    let ask_user: Arc<dyn Tool> = Arc::new(NamedTool::new("ask_user"));
    let enter_plan: Arc<dyn Tool> = Arc::new(NamedTool::new("enter_plan_mode"));
    let exit_plan: Arc<dyn Tool> = Arc::new(NamedTool::new("exit_plan_mode"));
    let delegate: Arc<dyn Tool> = Arc::new(NamedTool::new("delegate"));
    let main_only: Arc<dyn Tool> = Arc::new(NamedTool::main_only("root_only"));
    let old_responder: Arc<dyn Tool> = Arc::new(NamedTool::new(RESPOND_TO_COORDINATOR_TOOL_NAME));
    let toolkit = Toolkit::new_with_origins(
        vec![
            (read.clone(), ToolOrigin::Builtin),
            (write, ToolOrigin::Builtin),
            (custom.clone(), ToolOrigin::extension("ext-1")),
            (ask_user, ToolOrigin::Builtin),
            (enter_plan, ToolOrigin::Builtin),
            (exit_plan, ToolOrigin::Builtin),
            (delegate, ToolOrigin::Builtin),
            (main_only, ToolOrigin::Builtin),
            (old_responder, ToolOrigin::Builtin),
        ],
        Vec::new(),
    );
    toolkit.activate_tool("read").unwrap();
    let hook_one: Arc<dyn Hook> = Arc::new(MarkerHook);
    let hook_two: Arc<dyn Hook> = Arc::new(MarkerHook);
    let mut hooks = HookRegistry::new();
    hooks.add(hook_one.clone());
    hooks.add(hook_two.clone());
    let middleware: Arc<dyn Middleware> = Arc::new(MarkerMiddleware);
    let parent = ParentContext {
        session_id: "parent-1".to_string(),
        permission_snapshot: parent_permission.clone(),
        toolkit,
        hooks,
        middlewares: vec![middleware.clone()],
    };

    let reported = Arc::new(Mutex::new(Vec::new()));
    let recorded = reported.clone();
    let responder: Arc<dyn Tool> = Arc::new(RespondToCoordinatorTool::new(
        "child-1",
        Arc::new(move |text: String| {
            recorded.lock().unwrap().push(text);
            Ok(())
        }),
    ));
    // The injected responder must survive both the allowlist and deny list.
    let definition = SubagentDefinition::named("worker")
        .with_tools(vec![
            "read".to_string(),
            "write".to_string(),
            "custom_tool".to_string(),
            RESPOND_TO_COORDINATOR_TOOL_NAME.to_string(),
        ])
        .with_disallowed_tools(vec![RESPOND_TO_COORDINATOR_TOOL_NAME.to_string()])
        .with_permission_mode(PermissionMode::new("bypass"));
    let options = ChildDerivationOptions::default()
        .with_depth(1)
        .with_max_depth(1)
        .with_framework_excluded(&["ask_user", "enter_plan_mode", "exit_plan_mode"]);
    let child = derive_child_context(&parent, "child-1", &definition, &options, responder)
        .expect("derivation succeeds");

    assert_eq!(child.session_id, "child-1");
    assert_eq!(child.parent_session_id, "parent-1");
    assert!(!child.permission_snapshot.is_plan_mode());
    assert_eq!(
        child.permission_snapshot.mode().as_str(),
        PermissionMode::DEFAULT,
        "bypass definition must not widen the parent's explicit ask"
    );
    assert_eq!(
        child.permission_snapshot.evaluate(&write_request()),
        PermissionDecision::ask("confirm write")
    );

    let active_names: Vec<String> = child
        .toolkit
        .active_tools()
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(
        active_names,
        vec![
            "write",
            "custom_tool",
            RESPOND_TO_COORDINATOR_TOOL_NAME,
            "read",
        ]
    );
    assert!(child.toolkit.is_tool_active("read"));
    assert_eq!(
        child.toolkit.origin_of("custom_tool"),
        Some(ToolOrigin::extension("ext-1"))
    );
    assert_eq!(
        child.toolkit.origin_of(RESPOND_TO_COORDINATOR_TOOL_NAME),
        Some(ToolOrigin::Builtin)
    );

    assert_eq!(child.hooks.hooks().len(), 2);
    assert!(Arc::ptr_eq(&child.hooks.hooks()[0], &hook_one));
    assert!(Arc::ptr_eq(&child.hooks.hooks()[1], &hook_two));
    assert_eq!(child.middlewares.len(), 1);
    assert!(Arc::ptr_eq(&child.middlewares[0], &middleware));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let responder_tool = child
        .toolkit
        .active_tools()
        .into_iter()
        .find(|tool| tool.name() == RESPOND_TO_COORDINATOR_TOOL_NAME)
        .unwrap();
    let result = runtime.block_on(responder_tool.execute(
        json!({"summary": "s", "message": "child report"}),
        tool_ctx(RESPOND_TO_COORDINATOR_TOOL_NAME),
    ));
    assert!(!result.is_error);
    assert_eq!(reported.lock().unwrap().as_slice(), ["s\nchild report"]);
}

#[test]
fn child_derivation_rejects_empty_toolset_and_bad_responder_name() {
    let parent = ParentContext::new(
        "parent-1",
        SubagentPermissionSnapshot::new(PermissionMode::new("default"), Vec::new(), false),
    );
    let responder: Arc<dyn Tool> = Arc::new(NamedTool::new(RESPOND_TO_COORDINATOR_TOOL_NAME));
    let options = ChildDerivationOptions::default();
    let empty_definition =
        SubagentDefinition::named("narrow").with_tools(vec!["missing".to_string()]);
    let error = derive_child_context(
        &parent,
        "child-1",
        &empty_definition,
        &options,
        responder.clone(),
    )
    .err()
    .expect("empty toolset must fail");
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert_eq!(error.message, "definition `narrow` resolved no tools");

    let mut toolkit = Toolkit::new(Vec::new(), Vec::new());
    toolkit = toolkit.with_tool(Arc::new(NamedTool::new("read")));
    let parent = ParentContext { toolkit, ..parent };
    let bad_responder: Arc<dyn Tool> = Arc::new(NamedTool::new("not_a_responder"));
    let error = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::named("subagent"),
        &options,
        bad_responder,
    )
    .err()
    .expect("wrong responder name must fail");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains(RESPOND_TO_COORDINATOR_TOOL_NAME),
        "{}",
        error.message
    );
}

#[test]
fn host_supplied_delegation_tools_are_removed_at_max_depth() {
    let parent = ParentContext {
        session_id: "parent-1".to_string(),
        permission_snapshot: SubagentPermissionSnapshot::new(
            PermissionMode::new("default"),
            Vec::new(),
            false,
        ),
        toolkit: Toolkit::new(
            vec![
                Arc::new(NamedTool::new("read")),
                Arc::new(NamedTool::new("delegate")),
                Arc::new(NamedTool::new("send_message")),
                Arc::new(NamedTool::new("stop_subagent")),
            ],
            Vec::new(),
        ),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
    };
    let responder: Arc<dyn Tool> = Arc::new(RespondToCoordinatorTool::new(
        "child-1",
        Arc::new(|_: String| Ok(())),
    ));
    let host_delegation_tools = ["delegate", "send_message", "stop_subagent"];

    let below = ChildDerivationOptions::default()
        .with_depth(1)
        .with_max_depth(2)
        .with_delegation_tool_names(&host_delegation_tools);
    let child = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::named("subagent"),
        &below,
        responder.clone(),
    )
    .unwrap();
    assert_eq!(
        child
            .toolkit
            .active_tools()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec![
            "read",
            "delegate",
            "send_message",
            "stop_subagent",
            RESPOND_TO_COORDINATOR_TOOL_NAME
        ]
    );

    let at_limit = ChildDerivationOptions::default()
        .with_depth(1)
        .with_max_depth(1)
        .with_delegation_tool_names(&host_delegation_tools);
    let child = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::named("subagent"),
        &at_limit,
        responder,
    )
    .unwrap();
    assert_eq!(
        child
            .toolkit
            .active_tools()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec!["read", RESPOND_TO_COORDINATOR_TOOL_NAME]
    );

    assert_eq!(
        ChildDerivationOptions::default().framework_excluded,
        &[] as &[&str]
    );
}

#[test]
fn default_options_do_not_hardcode_host_tool_exclusions() {
    let mut toolkit = Toolkit::new(Vec::new(), Vec::new());
    for name in ["read", "host_interactive", "host_plan_enter"] {
        toolkit = toolkit.with_tool(Arc::new(NamedTool::new(name)));
    }
    let parent = ParentContext {
        toolkit,
        ..ParentContext::new(
            "parent-1",
            SubagentPermissionSnapshot::new(PermissionMode::new("default"), Vec::new(), false),
        )
    };
    let responder: Arc<dyn Tool> = Arc::new(RespondToCoordinatorTool::new(
        "child-1",
        Arc::new(|_: String| Ok(())),
    ));
    let child_default = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::named("subagent"),
        &ChildDerivationOptions::default(),
        responder.clone(),
    )
    .unwrap();
    assert_eq!(
        child_default
            .toolkit
            .active_tools()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec![
            "read",
            "host_interactive",
            "host_plan_enter",
            RESPOND_TO_COORDINATOR_TOOL_NAME
        ]
    );

    let host_excluded = ["host_interactive", "host_plan_enter"];
    let child_excluded = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::named("subagent"),
        &ChildDerivationOptions::default().with_framework_excluded(&host_excluded),
        responder,
    )
    .unwrap();
    assert_eq!(
        child_excluded
            .toolkit
            .active_tools()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec!["read", RESPOND_TO_COORDINATOR_TOOL_NAME]
    );
}

#[test]
fn parent_context_records_permission_metadata() {
    let parent = SubagentPermissionSnapshot::new(PermissionMode::new("default"), Vec::new(), false);
    let metadata = parent.metadata();
    assert_eq!(metadata["permission_mode"], json!("default"));
    assert_eq!(metadata["plan_mode"], json!(false));
}
