use loom_core::{
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::{PermissionRule, PolicyEngine};
use serde_json::json;

fn request(
    mode: &str,
    tool: &str,
    arguments: serde_json::Value,
    is_read_only: bool,
) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool,
        arguments,
        PermissionMode::new(mode),
        is_read_only,
    )
}

#[test]
fn default_mode_allows_read_only_and_asks_mutating() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
    assert_eq!(
        engine.evaluate(&request("default", "read", json!({ "path": "a" }), true)),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request("default", "write", json!({ "path": "a" }), false)),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn accept_edits_allows_edit_annotated_tools_and_asks_others() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::ACCEPT_EDITS));
    let file_edit = ToolAnnotations {
        file_edit_hint: true,
        ..ToolAnnotations::default()
    };
    for tool in ["write", "edit", "apply_patch", "save_file"] {
        assert_eq!(
            engine.evaluate(
                &request("accept-edits", tool, json!({}), false)
                    .with_annotations(file_edit.clone())
            ),
            PermissionDecision::allow(),
            "tool: {tool}"
        );
    }
    assert_eq!(
        engine.evaluate(&request("accept-edits", "write", json!({}), false)),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request("accept-edits", "bash", json!({}), false)),
        PermissionDecision::ask("tool `bash` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request("accept-edits", "read", json!({}), true)),
        PermissionDecision::allow()
    );
}

#[test]
fn bypass_allows_everything_except_explicit_deny_rule() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS)).with_rule(
        PermissionRule::new("bash", PermissionDecision::deny("no shell"))
            .with_argument_contains("rm -rf /"),
    );
    assert_eq!(
        engine.evaluate(&request(
            "bypass",
            "bash",
            json!({ "command": "rm -rf /" }),
            false
        )),
        PermissionDecision::deny("no shell")
    );
    assert_eq!(
        engine.evaluate(&request(
            "bypass",
            "bash",
            json!({ "command": "echo safe" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request("bypass", "write", json!({}), false)),
        PermissionDecision::allow()
    );
}

#[test]
fn dont_ask_converts_ask_to_deny() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DONT_ASK));
    assert_eq!(
        engine.evaluate(&request("dont-ask", "write", json!({}), false)),
        PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
    );
    assert_eq!(
        engine.evaluate(&request(
            "dont-ask",
            "bash",
            json!({ "command": "rm -rf /" }),
            false
        )),
        PermissionDecision::deny("dangerous command: recursive removal of root or home")
    );
    let with_rule = engine.clone().with_rule(PermissionRule::new(
        "bash",
        PermissionDecision::ask("confirm shell"),
    ));
    assert_eq!(
        with_rule.evaluate(&request(
            "dont-ask",
            "bash",
            json!({ "command": "ls" }),
            false
        )),
        PermissionDecision::deny("confirm shell")
    );
    assert_eq!(
        with_rule.evaluate(&request("dont-ask", "read", json!({}), true)),
        PermissionDecision::allow()
    );
}

#[test]
fn dangerous_commands_ask_even_when_root_is_allowed_or_tool_is_mutating() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "rm -rf /" }),
            false
        )),
        PermissionDecision::ask_user_once("dangerous command: recursive removal of root or home")
    );
    let accept = PolicyEngine::new(PermissionMode::new(PermissionMode::ACCEPT_EDITS));
    assert_eq!(
        accept.evaluate(&request(
            "accept-edits",
            "write",
            json!({ "command": "sudo ls" }),
            false
        )),
        PermissionDecision::ask_user_once("dangerous command: privilege escalation via sudo")
    );
}

#[test]
fn explicit_rules_override_fallback_and_first_match_wins() {
    let rules = vec![
        PermissionRule::new("*", PermissionDecision::deny("keep read"))
            .with_argument_contains("\"path\":\"a\""),
        PermissionRule::new("bash", PermissionDecision::allow()).with_argument_contains("ls -la"),
        PermissionRule::new("bash", PermissionDecision::deny("second rule")),
    ];
    let engine = PolicyEngine::with_rules(PermissionMode::new(PermissionMode::DEFAULT), rules);
    assert_eq!(engine.rules().len(), 3);
    assert_eq!(
        engine.evaluate(&request("default", "write", json!({ "path": "a" }), false)),
        PermissionDecision::deny("keep read")
    );
    // With deny > ask > allow precedence, the later deny on `bash` overrides
    // the earlier allow for `ls -la`.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls -la" }),
            false
        )),
        PermissionDecision::deny("second rule")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "echo hi" }),
            false
        )),
        PermissionDecision::deny("second rule")
    );
    // An allow rule without a conflicting deny still must not bypass the
    // dangerous-command heuristic.
    let allow_only = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_argument_contains("ls -la"),
        ],
    );
    assert_eq!(
        allow_only.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls -la && rm -rf /" }),
            false
        )),
        PermissionDecision::ask_user_once("dangerous command: recursive removal of root or home")
    );
    // In dont-ask mode the escalated dangerous command becomes a deny.
    let dont_ask = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DONT_ASK),
        vec![
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_argument_contains("ls -la"),
        ],
    );
    assert_eq!(
        dont_ask.evaluate(&request(
            "dont-ask",
            "bash",
            json!({ "command": "ls -la && rm -rf /" }),
            false
        )),
        PermissionDecision::deny("dangerous command: recursive removal of root or home")
    );
    // An explicit deny rule still wins over the heuristic.
    let deny_rule = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("bash", PermissionDecision::deny("blocked")),
    );
    assert_eq!(
        deny_rule.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "rm -rf /" }),
            false
        )),
        PermissionDecision::deny("blocked")
    );
}

#[test]
fn rule_argument_match_is_case_sensitive_and_scoped_to_tool() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("bash", PermissionDecision::allow()).with_argument_contains("SAFE"),
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "SAFE" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "safe" }),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "other",
            json!({ "command": "SAFE" }),
            false
        )),
        PermissionDecision::ask("tool `other` requires approval")
    );
}

#[test]
fn mode_transform_applies_to_explicit_ask_rules() {
    let ask_rule = PermissionRule::new("bash", PermissionDecision::ask("confirm shell"));

    let bypass =
        PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS)).with_rule(ask_rule.clone());
    assert_eq!(
        bypass.evaluate(&request(
            "bypass",
            "bash",
            json!({ "command": "ls" }),
            false
        )),
        PermissionDecision::allow()
    );

    let dont_ask = PolicyEngine::new(PermissionMode::new(PermissionMode::DONT_ASK))
        .with_rule(ask_rule.clone());
    assert_eq!(
        dont_ask.evaluate(&request(
            "dont-ask",
            "bash",
            json!({ "command": "ls" }),
            false
        )),
        PermissionDecision::deny("confirm shell")
    );

    let default =
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(ask_rule);
    assert_eq!(
        default.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls" }),
            false
        )),
        PermissionDecision::ask("confirm shell")
    );
}

#[test]
fn mode_accessors_and_mutation() {
    let mut engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
    assert_eq!(engine.mode().as_str(), "default");
    assert!(engine.rules().is_empty());
    engine.set_mode(PermissionMode::new(PermissionMode::BYPASS));
    assert_eq!(engine.mode().as_str(), "bypass");
}
