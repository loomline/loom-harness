use std::sync::{Arc, Mutex};

use loom_core::{
    Middleware, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, Tool,
    ToolAnnotations, ToolContext, ToolOrigin, ToolResult,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_runtime::{
    AllowAllToolPolicy, MiddlewareLayer, MiddlewareSlot, MiddlewareStack, OverlayPermissionPolicy,
    PermissionOverlay, PermissionOverlayFn, PermissionPolicySnapshot, ToolOverlayPolicy,
    always_allow_rule, order_middlewares, overlay_tools,
};

struct NamedTool {
    name: &'static str,
    label: &'static str,
}
#[async_trait::async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        self.label
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

fn tool(name: &'static str) -> Arc<dyn Tool> {
    named(name, "base")
}

fn named(name: &'static str, label: &'static str) -> Arc<dyn Tool> {
    Arc::new(NamedTool { name, label })
}

fn tool_names(overlay: &loom_runtime::ToolOverlay) -> Vec<String> {
    overlay
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

fn tool_labels(overlay: &loom_runtime::ToolOverlay) -> Vec<&'static str> {
    overlay
        .tools()
        .iter()
        .map(|tool| match tool.description() {
            "base" => "base",
            "ext-a" => "ext-a",
            "builtin-a" => "builtin-a",
            "builtin-e" => "builtin-e",
            "replacement" => "replacement",
            "one" => "one",
            "two" => "two",
            "new-first" => "new-first",
            "new-second" => "new-second",
            _ => "other",
        })
        .collect()
}

struct Policy {
    allow_external: bool,
    allow_replace_base: bool,
    disabled: Vec<&'static str>,
}

impl ToolOverlayPolicy for Policy {
    fn allow_external(&self, _name: &str, _origin: &ToolOrigin) -> bool {
        self.allow_external
    }
    fn allow_replace_base(&self, _name: &str, _origin: &ToolOrigin) -> bool {
        self.allow_replace_base
    }
    fn is_disabled(&self, name: &str) -> bool {
        self.disabled.contains(&name)
    }
}

#[test]
fn overlay_preserves_order_and_applies_policy_callbacks() {
    let external = vec![
        (named("a", "ext-a"), ToolOrigin::Extension("ext".into())),
        (tool("c"), ToolOrigin::Package("pkg".into())),
        (tool("d"), ToolOrigin::Mcp("mcp".into())),
    ];
    let rejected = Policy {
        allow_external: false,
        allow_replace_base: false,
        disabled: Vec::new(),
    };
    let overlay = overlay_tools(vec![tool("a"), tool("b")], external.clone(), &rejected);
    assert_eq!(tool_names(&overlay), vec!["a", "b"]);
    assert_eq!(tool_labels(&overlay), vec!["base", "base"]);
    assert_eq!(overlay.origin("a"), Some(&ToolOrigin::Builtin));
    assert_eq!(overlay.origin("b"), Some(&ToolOrigin::Builtin));
    assert!(overlay.origin("c").is_none());
    assert_eq!(overlay.into_tools().len(), 2);

    let allowed = Policy {
        allow_external: true,
        allow_replace_base: true,
        disabled: Vec::new(),
    };
    let overlay = overlay_tools(vec![tool("a"), tool("b")], external, &allowed);
    assert_eq!(tool_names(&overlay), vec!["a", "b", "c", "d"]);
    assert_eq!(tool_labels(&overlay), vec!["ext-a", "base", "base", "base"]);
    assert_eq!(
        overlay.origin("a"),
        Some(&ToolOrigin::Extension("ext".into()))
    );
    assert_eq!(
        overlay.origin("c"),
        Some(&ToolOrigin::Package("pkg".into()))
    );
    assert_eq!(overlay.origin("d"), Some(&ToolOrigin::Mcp("mcp".into())));
    assert_eq!(overlay.origins().len(), 4);
}

#[test]
fn builtin_origin_external_entries_bypass_external_policy() {
    let external = vec![
        (named("a", "builtin-a"), ToolOrigin::Builtin),
        (named("e", "builtin-e"), ToolOrigin::Builtin),
    ];
    let policy = Policy {
        allow_external: false,
        allow_replace_base: false,
        disabled: Vec::new(),
    };
    let overlay = overlay_tools(vec![tool("a"), tool("b")], external, &policy);
    assert_eq!(tool_names(&overlay), vec!["a", "b", "e"]);
    assert_eq!(
        tool_labels(&overlay),
        vec!["builtin-a", "base", "builtin-e"]
    );
    assert_eq!(overlay.origin("a"), Some(&ToolOrigin::Builtin));
    assert_eq!(overlay.origin("e"), Some(&ToolOrigin::Builtin));
}

#[test]
fn disabled_builtins_are_removed_but_non_builtin_replacements_survive() {
    let policy = Policy {
        allow_external: true,
        allow_replace_base: false,
        disabled: vec!["a", "b"],
    };
    let overlay = overlay_tools(
        vec![tool("a"), tool("b"), tool("keep")],
        vec![(
            named("b", "replacement"),
            ToolOrigin::Extension("ext".into()),
        )],
        &policy,
    );
    assert_eq!(tool_names(&overlay), vec!["keep", "b"]);
    assert_eq!(tool_labels(&overlay), vec!["base", "replacement"]);
    assert_eq!(
        overlay.origin("b"),
        Some(&ToolOrigin::Extension("ext".into()))
    );

    let replacement_for_disabled = overlay_tools(
        vec![tool("b")],
        vec![(
            named("b", "replacement"),
            ToolOrigin::Extension("ext".into()),
        )],
        &policy,
    );
    assert_eq!(tool_names(&replacement_for_disabled), vec!["b"]);
    assert_eq!(
        replacement_for_disabled.origin("b"),
        Some(&ToolOrigin::Extension("ext".into()))
    );

    let all_disabled = overlay_tools(vec![tool("a")], Vec::new(), &policy);
    assert!(all_disabled.tools().is_empty());
}

#[test]
fn repeated_external_registrations_replace_in_place() {
    let policy = AllowAllToolPolicy;
    let external = vec![
        (named("a", "one"), ToolOrigin::Extension("one".into())),
        (named("a", "two"), ToolOrigin::Extension("two".into())),
        (named("n", "new-first"), ToolOrigin::Package("p".into())),
        (named("n", "new-second"), ToolOrigin::Package("q".into())),
    ];
    let overlay = overlay_tools(vec![tool("a")], external, &policy);
    assert_eq!(tool_names(&overlay), vec!["a", "n"]);
    assert_eq!(tool_labels(&overlay), vec!["two", "new-second"]);
    assert_eq!(
        overlay.origin("a"),
        Some(&ToolOrigin::Extension("two".into()))
    );
    assert_eq!(overlay.origin("n"), Some(&ToolOrigin::Package("q".into())));
}

struct NoopMiddleware;
impl Middleware for NoopMiddleware {}

#[test]
fn middleware_order_filters_disabled_and_is_stable_within_slots() {
    let media: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let retry: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let compaction: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let budget: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let output: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let ext1: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let ext2: Arc<dyn Middleware> = Arc::new(NoopMiddleware);
    let disabled: Arc<dyn Middleware> = Arc::new(NoopMiddleware);

    let layers = vec![
        MiddlewareLayer::new(MiddlewareSlot::Extension, "ext1", ext1.clone()),
        MiddlewareLayer::new(MiddlewareSlot::OutputBudget, "output", output.clone()),
        MiddlewareLayer::new(MiddlewareSlot::Compaction, "compaction", compaction.clone()),
        MiddlewareLayer::new(MiddlewareSlot::Extension, "disabled-ext", disabled),
        MiddlewareLayer::new(MiddlewareSlot::Retry, "retry", retry.clone()),
        MiddlewareLayer::new(MiddlewareSlot::Extension, "ext2", ext2.clone()),
        MiddlewareLayer::new(MiddlewareSlot::Budget, "budget", budget.clone()),
        MiddlewareLayer::new(MiddlewareSlot::Media, "media", media.clone()),
    ];
    let ordered = order_middlewares(layers, &|name| name == "disabled-ext");
    assert_eq!(ordered.len(), 7);
    assert!(Arc::ptr_eq(&ordered[0], &media));
    assert!(Arc::ptr_eq(&ordered[1], &retry));
    assert!(Arc::ptr_eq(&ordered[2], &compaction));
    assert!(Arc::ptr_eq(&ordered[3], &budget));
    assert!(Arc::ptr_eq(&ordered[4], &output));
    assert!(Arc::ptr_eq(&ordered[5], &ext1));
    assert!(Arc::ptr_eq(&ordered[6], &ext2));

    let stack = MiddlewareStack::new()
        .with(MiddlewareSlot::Extension, "ext", ext1.clone())
        .with(MiddlewareSlot::Media, "media", media.clone());
    assert_eq!(stack.layers().len(), 2);
    let ordered = stack.order(&|_| false);
    assert!(Arc::ptr_eq(&ordered[0], &media));
    assert!(Arc::ptr_eq(&ordered[1], &ext1));
    let into = stack.into_middlewares(&|_| true);
    assert!(into.is_empty());
}

fn request(
    tool: &str,
    arguments: serde_json::Value,
    annotations: ToolAnnotations,
) -> PermissionRequest {
    PermissionRequest::new(
        "call",
        tool,
        arguments,
        PermissionMode::new("default"),
        false,
    )
    .with_annotations(annotations)
}

#[test]
fn always_allow_rule_scopes_shell_file_and_plain_tools() {
    let shell = ToolAnnotations::default()
        .with_shell_command_arg("command")
        .with_file_edit_hint(true);
    let rule = always_allow_rule(
        "bash",
        &serde_json::json!({"command": "cargo test*"}),
        &shell,
    );
    assert_eq!(rule.tool, "bash");
    assert_eq!(rule.command.as_deref(), Some("cargo test\\*"));
    assert_eq!(rule.path, None);
    let engine = PolicyEngine::with_rules(PermissionMode::new("default"), vec![rule]);
    let matching = request(
        "bash",
        serde_json::json!({"command": "cargo test*"}),
        shell.clone(),
    );
    assert_eq!(engine.evaluate(&matching), PermissionDecision::allow());
    let other = request(
        "bash",
        serde_json::json!({"command": "rm -rf /"}),
        shell.clone(),
    );
    assert!(matches!(
        engine.evaluate(&other),
        PermissionDecision::Ask { .. }
    ));

    let edit = ToolAnnotations::default().with_file_edit_hint(true);
    let rule = always_allow_rule(
        "edit",
        &serde_json::json!({"path": "src/lib.rs", "content": "x"}),
        &edit,
    );
    assert_eq!(rule.command, None);
    assert_eq!(rule.path.as_deref(), Some("src/lib.rs"));
    let engine = PolicyEngine::with_rules(PermissionMode::new("default"), vec![rule]);
    assert_eq!(
        engine.evaluate(&request(
            "edit",
            serde_json::json!({"path": "src/lib.rs"}),
            edit.clone(),
        )),
        PermissionDecision::allow()
    );
    assert!(matches!(
        engine.evaluate(&request(
            "edit",
            serde_json::json!({"path": "src/other.rs"}),
            edit,
        )),
        PermissionDecision::Ask { .. }
    ));

    let rule = always_allow_rule(
        "custom",
        &serde_json::json!({"anything": 1}),
        &ToolAnnotations::default(),
    );
    assert_eq!(rule.command, None);
    assert_eq!(rule.path, None);
    assert!(rule.matches(&request(
        "custom",
        serde_json::json!({"other": true}),
        ToolAnnotations::default(),
    )));

    let fallback = always_allow_rule("bash", &serde_json::json!({"command": 123}), &shell);
    assert_eq!(fallback.command, None);
    assert_eq!(fallback.path, None);
}

#[test]
fn overlay_policy_sees_base_decision_and_matching_rule_flag() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    let overlay = Arc::new(PermissionOverlayFn::new(
        move |request: &PermissionRequest, base: PermissionDecision, has_rule: bool| {
            seen_clone
                .lock()
                .unwrap()
                .push((request.tool_name.clone(), has_rule));
            if request.tool_name == "blocked" {
                PermissionDecision::deny("overlay denied")
            } else {
                base
            }
        },
    ));
    let base = PolicyEngine::with_rules(
        PermissionMode::new("default"),
        vec![PermissionRule::new("allowed", PermissionDecision::allow())],
    );
    let policy = OverlayPermissionPolicy::new(base.clone(), Some(overlay.clone()));
    assert_eq!(policy.base().rules().len(), 1);
    assert!(policy.overlay().is_some());

    let allowed = request("allowed", serde_json::json!({}), ToolAnnotations::default());
    assert_eq!(policy.evaluate(&allowed), PermissionDecision::allow());
    let unmatched = request("other", serde_json::json!({}), ToolAnnotations::default());
    assert!(matches!(
        policy.evaluate(&unmatched),
        PermissionDecision::Ask { .. }
    ));
    let blocked = request("blocked", serde_json::json!({}), ToolAnnotations::default());
    assert_eq!(
        policy.evaluate(&blocked),
        PermissionDecision::deny("overlay denied")
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            ("allowed".to_string(), true),
            ("other".to_string(), false),
            ("blocked".to_string(), false),
        ]
    );

    let plain = OverlayPermissionPolicy::new(base, None);
    assert_eq!(plain.evaluate(&allowed), PermissionDecision::allow());
}

#[test]
fn snapshot_never_widens_and_narrows_by_mode_preserving_rules() {
    let explicit_ask = PermissionRule::new("bash", PermissionDecision::ask("explicit ask"));
    let bypass = PermissionPolicySnapshot::new(
        PermissionMode::new(PermissionMode::BYPASS),
        vec![
            explicit_ask.clone(),
            PermissionRule::new("read", PermissionDecision::allow()),
        ],
    );
    assert_eq!(bypass.mode().as_str(), PermissionMode::BYPASS);
    let bash = request(
        "bash",
        serde_json::json!({"command": "echo hi"}),
        ToolAnnotations::default().with_shell_command_arg("command"),
    );
    assert!(matches!(
        bypass.evaluate(&bash),
        PermissionDecision::Ask { .. }
    ));
    let write = request("write", serde_json::json!({}), ToolAnnotations::default());
    assert_eq!(bypass.evaluate(&write), PermissionDecision::allow());

    let narrowed = bypass.narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::DEFAULT)));
    assert_eq!(narrowed.mode().as_str(), PermissionMode::DEFAULT);
    assert_eq!(bypass.mode().as_str(), PermissionMode::BYPASS);
    assert!(matches!(
        narrowed.evaluate(&write),
        PermissionDecision::Ask { .. }
    ));
    let read = request("read", serde_json::json!({}), ToolAnnotations::default());
    assert_eq!(narrowed.evaluate(&read), PermissionDecision::allow());

    // A child mode can never widen a restrictive parent.
    let strict =
        PermissionPolicySnapshot::new(PermissionMode::new(PermissionMode::DONT_ASK), Vec::new());
    let widened = strict.narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::BYPASS)));
    assert_eq!(widened.mode().as_str(), PermissionMode::DONT_ASK);
    assert!(matches!(
        widened.evaluate(&write),
        PermissionDecision::Deny { .. }
    ));

    // The child mode restriction keeps explicit parent rules.
    let with_rule = PermissionPolicySnapshot::new(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![PermissionRule::new("read", PermissionDecision::allow())],
    );
    let child = with_rule.narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::DONT_ASK)));
    assert_eq!(child.evaluate(&read), PermissionDecision::allow());
    assert!(matches!(
        child.evaluate(&write),
        PermissionDecision::Deny { .. }
    ));

    let unchanged = with_rule.narrowed_by_mode(None);
    assert_eq!(unchanged.mode().as_str(), PermissionMode::DEFAULT);
}

struct DenyPolicy;
impl PermissionPolicy for DenyPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::deny("restricted")
    }
}

struct DenyBashOverlay;
impl PermissionOverlay for DenyBashOverlay {
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        _base_has_matching_rule: bool,
    ) -> PermissionDecision {
        if request.tool_name == "bash" {
            PermissionDecision::deny("overlay")
        } else {
            base
        }
    }
}

#[test]
fn snapshot_combines_overlay_and_restrictions() {
    let overlay = Arc::new(DenyBashOverlay);
    let snapshot = PermissionPolicySnapshot::new_with_overlay(
        PermissionMode::new(PermissionMode::BYPASS),
        Vec::new(),
        Some(overlay),
    );
    let bash = request("bash", serde_json::json!({}), ToolAnnotations::default());
    let read = request("read", serde_json::json!({}), ToolAnnotations::default());
    assert_eq!(
        snapshot.evaluate(&bash),
        PermissionDecision::deny("overlay")
    );
    assert_eq!(snapshot.evaluate(&read), PermissionDecision::allow());

    fn identity_overlay(
        _request: &PermissionRequest,
        base: PermissionDecision,
        _has_rule: bool,
    ) -> PermissionDecision {
        base
    }
    let restricted = snapshot.with_overlay(Arc::new(PermissionOverlayFn::new(identity_overlay)));
    let narrowed = restricted.narrowed(Some(Arc::new(DenyPolicy)));
    assert_eq!(
        narrowed.evaluate(&read),
        PermissionDecision::deny("restricted")
    );

    let unrestricted =
        PermissionPolicySnapshot::new(PermissionMode::new(PermissionMode::BYPASS), Vec::new())
            .narrowed(None);
    assert_eq!(unrestricted.evaluate(&read), PermissionDecision::allow());

    let custom =
        PermissionPolicySnapshot::new(PermissionMode::new(PermissionMode::BYPASS), Vec::new())
            .narrowed_by_mode(Some(&PermissionMode::new("host-custom")));
    assert_eq!(custom.mode().as_str(), "host-custom");
    let write = request("write", serde_json::json!({}), ToolAnnotations::default());
    assert!(matches!(
        custom.evaluate(&write),
        PermissionDecision::Ask { .. }
    ));
}
