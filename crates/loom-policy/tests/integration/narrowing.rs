use std::sync::Arc;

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
fn deny_rule_is_preserved_in_narrowed_child() {
    let parent = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS)).with_rule(
        PermissionRule::new("bash", PermissionDecision::deny("no shell")).with_command("rm *"),
    );
    let child = parent.narrowed_child(None);
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "bash",
            json!({"command": "rm -rf build"}),
            false
        )),
        PermissionDecision::deny("no shell")
    );
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "bash",
            json!({"command": "echo safe"}),
            false
        )),
        PermissionDecision::allow()
    );

    // A child restriction cannot override a parent deny.
    let permissive = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS));
    let child = parent.narrowed_child(Some(Arc::new(permissive)));
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "bash",
            json!({"command": "rm -rf build"}),
            false
        )),
        PermissionDecision::deny("no shell")
    );
}

#[test]
fn ask_rule_stays_ask_under_bypass_parent() {
    let parent = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS)).with_rule(
        PermissionRule::new("bash", PermissionDecision::ask("confirm shell")),
    );
    let child = parent.narrowed_child(None);
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "bash",
            json!({"command": "echo hi"}),
            false
        )),
        PermissionDecision::ask("confirm shell")
    );

    // A bypass restriction cannot widen the inherited ask back to allow.
    let permissive = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS));
    let child = parent.narrowed_child(Some(Arc::new(permissive)));
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "bash",
            json!({"command": "echo hi"}),
            false
        )),
        PermissionDecision::ask("confirm shell")
    );
}

#[test]
fn ask_fallback_stays_ask_when_child_restriction_is_permissive() {
    let parent = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
    let child = parent.narrowed_child(Some(Arc::new(PolicyEngine::new(PermissionMode::new(
        PermissionMode::BYPASS,
    )))));
    assert_eq!(
        child.evaluate(&request(
            "default",
            "write",
            json!({"path": "notes.txt"}),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        child.evaluate(&request("default", "read", json!({"path": "x"}), true)),
        PermissionDecision::allow()
    );
}

#[test]
fn child_restriction_wins_over_allowing_parent() {
    let parent = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS));
    let restriction = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("write", PermissionDecision::deny("no writes"))
                .with_path("secrets/**"),
            PermissionRule::new("bash", PermissionDecision::ask("confirm bash"))
                .with_command("curl *"),
        ],
    );
    let child = parent.narrowed_child(Some(Arc::new(restriction)));
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "write",
            json!({"path": "secrets/key"}),
            false
        )),
        PermissionDecision::deny("no writes")
    );
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "bash",
            json!({"command": "curl https://example.com"}),
            false
        )),
        PermissionDecision::ask("confirm bash")
    );
    // Restriction mode fallback also narrows: parent allows writes, the
    // default-mode restriction asks for them.
    assert_eq!(
        child.evaluate(&request(
            "bypass",
            "write",
            json!({"path": "src/a.rs"}),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        child.evaluate(&request("bypass", "read", json!({"path": "x"}), true)),
        PermissionDecision::allow()
    );
}

#[test]
fn narrowed_policy_preserves_parent_rule_combos_and_modes() {
    let parent = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("git *"),
            PermissionRule::new("bash", PermissionDecision::deny("no rm")).with_command("rm *"),
            PermissionRule::new("write", PermissionDecision::ask("approve write"))
                .with_path("docs/**"),
        ],
    );
    let child = parent.narrowed_child(Some(Arc::new(PolicyEngine::new(PermissionMode::new(
        PermissionMode::BYPASS,
    )))));
    assert_eq!(
        child.evaluate(&request(
            "default",
            "bash",
            json!({"command": "git status"}),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        child.evaluate(&request(
            "default",
            "bash",
            json!({"command": "rm -rf target"}),
            false
        )),
        PermissionDecision::deny("no rm")
    );
    assert_eq!(
        child.evaluate(&request(
            "default",
            "write",
            json!({"path": "docs/a.md"}),
            false
        )),
        PermissionDecision::ask("approve write")
    );
    // Deny matches individual subcommands of a compound command and beats
    // both Allow and the dangerous-command Ask heuristic.
    assert_eq!(
        child.evaluate(&request(
            "default",
            "bash",
            json!({"command": "git status && rm -rf /"}),
            false
        )),
        PermissionDecision::deny("no rm")
    );

    // accept-edits parent keeps allowing edits while bash stays ask.
    let accept_edits = PolicyEngine::new(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .narrowed_child(Some(Arc::new(PolicyEngine::new(PermissionMode::new(
            PermissionMode::BYPASS,
        )))));
    assert_eq!(
        accept_edits.evaluate(
            &request("accept-edits", "write", json!({"path": "a.txt"}), false).with_annotations(
                ToolAnnotations {
                    file_edit_hint: true,
                    ..ToolAnnotations::default()
                }
            )
        ),
        PermissionDecision::allow()
    );
    assert_eq!(
        accept_edits.evaluate(&request(
            "accept-edits",
            "bash",
            json!({"command": "ls"}),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );

    // dont-ask parent narrows ask fallback to deny; child cannot widen it.
    let dont_ask = PolicyEngine::new(PermissionMode::new(PermissionMode::DONT_ASK)).narrowed_child(
        Some(Arc::new(PolicyEngine::new(PermissionMode::new(
            PermissionMode::BYPASS,
        )))),
    );
    assert_eq!(
        dont_ask.evaluate(&request(
            "dont-ask",
            "bash",
            json!({"command": "ls"}),
            false
        )),
        PermissionDecision::deny("tool `bash` requires approval (dont-ask mode)")
    );
}
