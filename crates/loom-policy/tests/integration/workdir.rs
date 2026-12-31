use loom_core::{
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::{PermissionRule, PolicyEngine};
use serde_json::json;

fn bash_req(mode: &str, command: &str, workdir: Option<&str>) -> PermissionRequest {
    let mut args = json!({"command": command});
    if let Some(dir) = workdir {
        args["workdir"] = json!(dir);
    }
    PermissionRequest::new("c1", "bash", args, PermissionMode::new(mode), false).with_annotations(
        ToolAnnotations::default()
            .with_shell_command_arg("command")
            .with_workdir_arg("workdir"),
    )
}

#[test]
fn workdir_rule_matches_normalized_relative_and_absolute_paths() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root("/ws")
        .with_rule(
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command("cargo *")
                .with_workdir("crates/**"),
        )
        .with_rule(
            PermissionRule::new("bash", PermissionDecision::deny("no etc")).with_workdir("/etc/**"),
        );

    assert_eq!(
        engine.evaluate(&bash_req("default", "cargo test", Some("crates/core"))),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&bash_req("default", "cargo test", Some("./crates/core"))),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&bash_req("default", "cargo test", Some("/ws/crates/core"))),
        PermissionDecision::allow()
    );
    // Traversal out of `crates/**` must not match the allow rule.
    assert!(matches!(
        engine.evaluate(&bash_req(
            "default",
            "cargo test",
            Some("crates/../secrets")
        )),
        PermissionDecision::Ask { .. }
    ));
    // Omitted workdir must not match a rule scoped to `workdir`.
    assert!(matches!(
        engine.evaluate(&bash_req("default", "cargo test", None)),
        PermissionDecision::Ask { .. }
    ));
    // Traversal into `/etc` must hit the deny rule.
    assert_eq!(
        engine.evaluate(&bash_req("default", "ls", Some("/tmp/../etc/ssh"))),
        PermissionDecision::deny("no etc")
    );
}

#[test]
fn out_of_workspace_workdir_escalates_allow_to_ask_unless_explicitly_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let broad_allow = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo *"));

    assert_eq!(
        broad_allow.evaluate(&bash_req("default", "echo hi", Some("."))),
        PermissionDecision::allow()
    );
    let escalated = broad_allow.evaluate(&bash_req(
        "default",
        "echo hi",
        Some(outside.to_str().unwrap()),
    ));
    assert!(
        matches!(escalated, PermissionDecision::Ask { ref reason, .. } if reason.contains("outside workspace")),
        "expected escalation to ask, got {escalated:?}"
    );
    // `..` traversal must also escalate.
    assert!(matches!(
        broad_allow.evaluate(&bash_req("default", "echo hi", Some("../outside"))),
        PermissionDecision::Ask { .. }
    ));

    // Explicitly scoping `workdir` on the allow rule allows the outside path.
    let explicit = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command("echo *")
                .with_workdir(outside.to_str().unwrap()),
        );
    assert_eq!(
        explicit.evaluate(&bash_req(
            "default",
            "echo hi",
            Some(outside.to_str().unwrap())
        )),
        PermissionDecision::allow()
    );

    // Bypass mode allows any valid directory without escalation.
    let bypass = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS))
        .with_workspace_root(&ws)
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo *"));
    assert_eq!(
        bypass.evaluate(&bash_req(
            "bypass",
            "echo hi",
            Some(outside.to_str().unwrap())
        )),
        PermissionDecision::allow()
    );
}

#[test]
fn sensitive_workdir_escalates_destructive_relative_commands() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_workdir("/"))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_workdir("/etc"))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_workdir("~"));

    for (workdir, cmd) in [
        ("/", "rm -rf *"),
        ("/", "rm -rf ."),
        ("/etc", "rm -rf ./"),
        ("/etc", "chmod -R 755 ."),
        ("/etc", "chown -R nobody:nogroup ./"),
        ("~", "rm -rf *"),
    ] {
        let decision = engine.evaluate(&bash_req("default", cmd, Some(workdir)));
        assert!(
            matches!(decision, PermissionDecision::Ask { ref reason, .. } if reason.contains("sensitive working directory")),
            "{cmd} in {workdir} should escalate, got {decision:?}"
        );
    }

    // Non-destructive commands in `/` remain allowed by the explicit rule.
    assert_eq!(
        engine.evaluate(&bash_req("default", "ls -la", Some("/"))),
        PermissionDecision::allow()
    );
}

#[cfg(unix)]
#[test]
fn symlinked_workdir_escaping_workspace_escalates_to_ask() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, ws.join("escape")).unwrap();

    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo *"));
    let decision = engine.evaluate(&bash_req("default", "echo hi", Some("escape")));
    assert!(
        matches!(decision, PermissionDecision::Ask { .. }),
        "symlink escaping workspace must escalate, got {decision:?}"
    );
}

#[test]
fn unanchored_wildcard_workdir_rule_matches_outside_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command("echo *")
                .with_workdir("**"),
        );
    assert_eq!(
        engine.evaluate(&bash_req(
            "default",
            "echo hi",
            Some(outside.to_str().unwrap())
        )),
        PermissionDecision::allow()
    );
}
