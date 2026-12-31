use loom_core::{PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest};
use loom_policy::{PermissionRule, PolicyEngine};
use serde_json::json;

fn request(tool: &str, path: &str) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool,
        json!({"path": path}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
}

#[test]
fn allow_path_rule_does_not_match_dotdot_escape() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("src/**"));
    assert_eq!(
        engine.evaluate(&request("write", "src/a.rs")),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request("write", "src/./a.rs")),
        PermissionDecision::allow()
    );
    for path in ["src/../secrets/key", "./src/../secrets/key"] {
        assert_eq!(
            engine.evaluate(&request("write", path)),
            PermissionDecision::ask("tool `write` requires approval"),
            "path {path} must not match the src/** allow rule"
        );
    }
}

#[test]
fn deny_path_rule_matches_redundant_dot_segments_and_dotdot() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(
            PermissionRule::new("write", PermissionDecision::deny("secrets are protected"))
                .with_path("secrets/**"),
        )
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()));
    for path in [
        "././secrets/key",
        "src/../secrets/key",
        "secrets/sub/../key",
    ] {
        assert_eq!(
            engine.evaluate(&request("write", path)),
            PermissionDecision::deny("secrets are protected"),
            "path {path} must match the deny rule"
        );
    }
}
