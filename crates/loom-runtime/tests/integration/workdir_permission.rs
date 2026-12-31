use loom_core::{
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::PermissionRule;
use loom_runtime::{
    PermissionPolicySnapshot, PermissionRuleConfig, RuntimeConfig, always_allow_rule,
};
use serde_json::json;

#[test]
fn always_allow_rule_binds_workdir_and_annotated_path_arg() {
    let shell = ToolAnnotations::default()
        .with_shell_command_arg("command")
        .with_workdir_arg("workdir");
    let rule = always_allow_rule(
        "bash",
        &json!({"command": "cargo test", "workdir": "./sub"}),
        &shell,
    )
    .expect("scoped shell rule");
    assert_eq!(
        rule,
        PermissionRule::new("bash", PermissionDecision::allow())
            .with_command("cargo test")
            .with_workdir("sub")
            .with_source(loom_policy::RuleSource::Grant)
    );

    let engine = loom_policy::PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root("/ws")
        .with_rule(rule);
    let make = |dir: &str| {
        PermissionRequest::new(
            "c",
            "bash",
            json!({"command": "cargo test", "workdir": dir}),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(shell.clone())
    };
    assert_eq!(engine.evaluate(&make("sub")), PermissionDecision::allow());
    assert!(matches!(
        engine.evaluate(&make("/")),
        PermissionDecision::Ask { .. }
    ));

    let edit = ToolAnnotations::default()
        .with_file_edit_hint(true)
        .with_path_arg("target");
    let edit_rule = always_allow_rule("patch", &json!({"target": "src/main.rs"}), &edit)
        .expect("scoped edit rule");
    assert_eq!(
        edit_rule,
        PermissionRule::new("patch", PermissionDecision::allow())
            .with_path("src/main.rs")
            .with_source(loom_policy::RuleSource::Grant)
    );
}

#[test]
fn runtime_config_parses_workdir_rule_and_snapshot_enforces_workspace_root() {
    let mut config = RuntimeConfig::default();
    config.permissions.rules.push(PermissionRuleConfig {
        action: "allow".to_string(),
        tool: "bash".to_string(),
        command: Some("echo *".to_string()),
        workdir: Some("sub".to_string()),
        ..PermissionRuleConfig::default()
    });
    let rules = config.permission_rules().unwrap();
    assert_eq!(rules[0].workdir.as_deref(), Some("sub"));

    let snapshot = PermissionPolicySnapshot::new(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo *")],
    )
    .with_workspace_root("/ws");
    let narrowed = snapshot.narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::DEFAULT)));
    let req = PermissionRequest::new(
        "c1",
        "bash",
        json!({"command": "echo hi", "workdir": "/tmp"}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_annotations(
        ToolAnnotations::default()
            .with_shell_command_arg("command")
            .with_workdir_arg("workdir"),
    );
    assert!(matches!(
        narrowed.evaluate(&req),
        PermissionDecision::Ask { .. }
    ));
}
