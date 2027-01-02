use loom_core::{PermissionMode, PermissionRequest, ToolAnnotations};
use loom_policy::{
    PolicyEngine, ReadOnlyShellPolicy, ScopedRuleRejectReason, suggest_prefix_rules_or_exact,
    suggest_scoped_rules_checked,
};
use serde_json::json;

fn shell_request(command: &str) -> PermissionRequest {
    PermissionRequest::new(
        "c1",
        "bash",
        json!({"command": command}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_shell_command_arg("command"))
}

#[test]
fn command_rule_suggestions_strip_safe_env_and_reject_unsafe_env_prefixes() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));

    let wrapped_launcher = shell_request("RUST_BACKTRACE=1 python3 script.py");
    assert_eq!(
        suggest_scoped_rules_checked(&wrapped_launcher, None, &[]),
        Err(ScopedRuleRejectReason::BannedLauncher("python3".into()))
    );
    assert_eq!(
        suggest_prefix_rules_or_exact(&wrapped_launcher, &engine, &[]),
        Err(ScopedRuleRejectReason::BannedLauncher("python3".into()))
    );

    let unsafe_env = shell_request("LD_PRELOAD=/evil.so bash -c id");
    assert_eq!(
        suggest_scoped_rules_checked(&unsafe_env, None, &[]),
        Err(ScopedRuleRejectReason::UnsafeEnvVar("LD_PRELOAD".into()))
    );
    assert_eq!(
        suggest_prefix_rules_or_exact(&unsafe_env, &engine, &[]),
        Err(ScopedRuleRejectReason::UnsafeEnvVar("LD_PRELOAD".into()))
    );
}

#[test]
fn readonly_shell_allows_single_leading_cd_and_rejects_chained_or_or_cd() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("a/b")).unwrap();
    std::fs::create_dir_all(ws.join("b")).unwrap();
    let policy = ReadOnlyShellPolicy::new();

    assert!(policy.is_read_only("cd a/b && cargo check", Some(&ws)));
    assert!(!policy.is_read_only("cd a && cd b && cargo check", Some(&ws)));
    assert!(!policy.is_read_only("false || cd a && cargo check", Some(&ws)));
}
