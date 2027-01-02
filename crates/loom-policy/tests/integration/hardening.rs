use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, PermissionDecision, PermissionMode,
    PermissionPolicy, PermissionRequest, ResultCompactability, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use loom_policy::{
    GuardedTool, PermissionRule, PolicyEngine, RuleSource, is_banned_launcher, is_protected_path,
    split_compound_commands, suggest_scoped_rules, suggest_scoped_rules_with_protected,
};
use serde_json::{Value, json};

fn request(mode: &str, tool: &str, arguments: Value, is_read_only: bool) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool,
        arguments,
        PermissionMode::new(mode),
        is_read_only,
    )
}

fn shell_request(
    mode: &str,
    tool: &str,
    command: &str,
    workdir: Option<&str>,
) -> PermissionRequest {
    let mut args = json!({ "cmd": command });
    let mut ann = ToolAnnotations::default().with_shell_command_arg("cmd");
    if let Some(wd) = workdir {
        args["cwd"] = json!(wd);
        ann = ann.with_workdir_arg("cwd");
    }
    PermissionRequest::new("call-1", tool, args, PermissionMode::new(mode), false)
        .with_annotations(ann)
}

#[test]
fn deny_beats_ask_and_allow_across_all_sources() {
    assert!(RuleSource::Managed > RuleSource::Cli);
    assert!(RuleSource::Cli > RuleSource::User);
    assert!(RuleSource::User > RuleSource::Project);
    assert!(RuleSource::Project > RuleSource::Session);
    assert!(RuleSource::Session > RuleSource::Grant);

    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run", PermissionDecision::allow())
                .with_source(RuleSource::Managed)
                .with_command("git *"),
            PermissionRule::new("run", PermissionDecision::ask("project wants confirmation"))
                .with_source(RuleSource::Project)
                .with_command("git *"),
            PermissionRule::new("run", PermissionDecision::deny("session blocked git"))
                .with_source(RuleSource::Session)
                .with_command("git *"),
        ],
    );
    assert_eq!(
        engine.evaluate(&shell_request("default", "run", "git status", None)),
        PermissionDecision::deny("session blocked git")
    );

    // Without deny, ask beats allow even when allow has a higher RuleSource.
    let ask_engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run", PermissionDecision::allow())
                .with_source(RuleSource::Managed)
                .with_command("git *"),
            PermissionRule::new("run", PermissionDecision::ask("confirm git"))
                .with_source(RuleSource::Grant)
                .with_command("git *"),
        ],
    );
    assert_eq!(
        ask_engine.evaluate(&shell_request("default", "run", "git status", None)),
        PermissionDecision::ask("confirm git")
    );

    // Within the same decision, highest RuleSource wins over earlier order.
    let deny_tie = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run", PermissionDecision::deny("user deny"))
                .with_source(RuleSource::User),
            PermissionRule::new("run", PermissionDecision::deny("managed deny"))
                .with_source(RuleSource::Managed),
        ],
    );
    assert_eq!(
        deny_tie.evaluate(&shell_request("default", "run", "git status", None)),
        PermissionDecision::deny("managed deny")
    );
}

#[test]
fn permission_rule_rejects_unknown_fields() {
    let typo = json!({
        "tool": "run",
        "commandn": "git *",
        "decision": { "type": "allow" }
    });
    assert!(
        serde_json::from_value::<PermissionRule>(typo).is_err(),
        "typoed matcher key must fail deserialization instead of widening"
    );

    let with_meta: PermissionRule = serde_json::from_value(json!({
        "id": "rule-1",
        "source": "managed",
        "tool": "run",
        "command": "git *",
        "decision": { "type": "allow" }
    }))
    .unwrap();
    assert_eq!(with_meta.id.as_deref(), Some("rule-1"));
    assert_eq!(with_meta.source, RuleSource::Managed);
    let roundtrip: PermissionRule =
        serde_json::from_value(serde_json::to_value(&with_meta).unwrap()).unwrap();
    assert_eq!(roundtrip, with_meta);
}

#[cfg(unix)]
#[test]
fn symlink_escapes_and_direct_symlink_writes_are_blocked_or_escalated() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, ws.join("src/link")).unwrap();
    let real_file = ws.join("src/real.txt");
    std::fs::write(&real_file, "ok").unwrap();
    symlink(&real_file, ws.join("src/file_link")).unwrap();

    let outside_glob = format!("{}/**", outside.to_string_lossy());
    let outside_canon_glob = format!(
        "{}/**",
        std::fs::canonicalize(&outside).unwrap().to_string_lossy()
    );
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::allow()).with_path("src/**"),
        )
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::deny("outside blocked"))
                .with_path(outside_glob),
        )
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::deny("outside blocked"))
                .with_path(outside_canon_glob),
        );

    // Normal file inside src/** is allowed.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "src/real.txt" }),
            false
        )),
        PermissionDecision::allow()
    );

    // Writing a non-existent file through a symlinked directory hits the outside Deny rule.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "src/link/pwned.txt" }),
            false
        )),
        PermissionDecision::deny("outside blocked")
    );

    // Even without the outside Deny rule, Allow `src/**` must NOT allow escaping via symlink.
    let allow_only = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::allow()).with_path("src/**"),
        );
    assert!(matches!(
        allow_only.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "src/link/pwned.txt" }),
            false
        )),
        PermissionDecision::Ask { .. }
    ));

    // Mutating call directly targeting a symlink escalates to Ask even under Allow or accept-edits.
    assert!(matches!(
        allow_only.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "src/file_link" }),
            false
        )),
        PermissionDecision::Ask { ref reason, .. } if reason.contains("symlink")
    ));
    let accept_edits = PolicyEngine::new(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .with_workspace_root(&ws);
    let edit_req = request(
        "accept-edits",
        "write_file",
        json!({ "path": "src/file_link" }),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    assert!(matches!(
        accept_edits.evaluate(&edit_req),
        PermissionDecision::Ask { ref reason, .. } if reason.contains("symlink")
    ));
}

#[test]
fn protected_paths_escalate_ordinary_allows_and_accept_edits_but_deny_wins_in_bypass() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();

    assert!(is_protected_path(".git/config", Some(&ws), &[]));
    assert!(is_protected_path(
        "policy/rules.toml",
        Some(&ws),
        &["policy/**".to_string()]
    ));
    assert!(!is_protected_path(
        "src/lib.rs",
        Some(&ws),
        &["policy/**".to_string()]
    ));

    let ordinary_allow = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_protected_paths(["policy/**"])
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::allow())
                .with_source(RuleSource::User),
        );
    assert!(matches!(
        ordinary_allow.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": ".git/config" }),
            false
        )),
        PermissionDecision::Ask { ref reason, .. } if reason.contains("protected path")
    ));
    assert!(matches!(
        ordinary_allow.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "policy/rules.toml" }),
            false
        )),
        PermissionDecision::Ask { ref reason, .. } if reason.contains("protected path")
    ));

    let accept_edits = PolicyEngine::new(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .with_workspace_root(&ws)
        .with_protected_paths(["policy/**"]);
    let edit_git = request(
        "accept-edits",
        "write_file",
        json!({ "path": ".git/config" }),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    assert!(matches!(
        accept_edits.evaluate(&edit_git),
        PermissionDecision::Ask { ref reason, .. } if reason.contains("protected path")
    ));

    // Managed allow may approve protected paths.
    let managed = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_protected_paths(["policy/**"])
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::allow())
                .with_source(RuleSource::Managed)
                .with_path("policy/**"),
        );
    assert_eq!(
        managed.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "policy/rules.toml" }),
            false
        )),
        PermissionDecision::allow()
    );

    // Deny still wins over bypass mode even on protected paths.
    let bypass_with_deny = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS))
        .with_workspace_root(&ws)
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::deny("never touch .git"))
                .with_path(".git/**"),
        );
    assert_eq!(
        bypass_with_deny.evaluate(&request(
            "bypass",
            "write_file",
            json!({ "path": ".git/config" }),
            false
        )),
        PermissionDecision::deny("never touch .git")
    );
}

#[test]
fn compound_commands_require_every_subcommand_to_be_allowed() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("run", PermissionDecision::allow()).with_command("git *"))
        .with_rule(PermissionRule::new("run", PermissionDecision::allow()).with_command("cargo *"));

    assert_eq!(
        engine.evaluate(&shell_request("default", "run", "git status", None)),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&shell_request(
            "default",
            "run",
            "timeout 10 git status && nice cargo test",
            None
        )),
        PermissionDecision::allow()
    );
    // Mixed allowed + disallowed subcommand must ask.
    assert!(matches!(
        engine.evaluate(&shell_request(
            "default",
            "run",
            "git status && rm -rf /",
            None
        )),
        PermissionDecision::Ask { .. }
    ));
    // Subshell / command substitution / unclosed quote must ask.
    for tricky in [
        "git status $(whoami)",
        "(git status)",
        "git status `id`",
        "git status \"unclosed",
    ] {
        assert!(
            matches!(
                engine.evaluate(&shell_request("default", "run", tricky, None)),
                PermissionDecision::Ask { .. }
            ),
            "must escalate tricky command: {tricky}"
        );
    }
    assert!(split_compound_commands("a && b | c\nd").is_ok());
    assert!(split_compound_commands("(a && b)").is_err());
}

#[test]
fn suggest_scoped_rules_rejects_banned_launchers_and_never_falls_back_tool_wide() {
    for banned in [
        "sh -c 'echo hi'",
        "bash -c 'ls'",
        "python -c 'print(1)'",
        "python3 script.py",
        "sudo ls",
        "env FOO=1 ls",
        "xargs rm",
        "find . -delete",
        "git status && sh -c 'id'",
    ] {
        assert!(
            suggest_scoped_rules(&shell_request("default", "run", banned, None), None).is_empty(),
            "banned launcher must produce no rule: {banned}"
        );
    }
    assert!(is_banned_launcher("/usr/bin/bash"));
    assert!(is_banned_launcher("cmd.exe"));
    assert!(!is_banned_launcher("git"));

    // Valid compound command emits exact per-subcommand rules preserving workdir.
    let suggested = suggest_scoped_rules(
        &shell_request(
            "default",
            "run",
            "timeout 5 git status && cargo test",
            Some("crates/a"),
        ),
        Some(std::path::Path::new("/ws")),
    );
    assert_eq!(suggested.len(), 2);
    assert_eq!(suggested[0].command.as_deref(), Some("git status"));
    assert_eq!(suggested[0].workdir.as_deref(), Some("/ws/crates/a"));
    assert_eq!(suggested[0].source, RuleSource::Grant);
    assert_eq!(suggested[1].command.as_deref(), Some("cargo test"));
    assert_eq!(suggested[1].workdir.as_deref(), Some("/ws/crates/a"));

    // Exceeding subcommand cap returns empty.
    let many = (0..9)
        .map(|i| format!("echo {i}"))
        .collect::<Vec<_>>()
        .join(" && ");
    assert!(suggest_scoped_rules(&shell_request("default", "run", &many, None), None).is_empty());

    assert!(
        suggest_scoped_rules_rejects_with_reason(&shell_request("default", "run", &many, None))
            .contains("subcommands")
    );

    // Unannotated tool with arbitrary args never produces a tool-wide fallback rule.
    let unannotated = request("default", "mystery_tool", json!({ "flag": true }), false);
    assert!(suggest_scoped_rules(&unannotated, None).is_empty());
    assert!(suggest_scoped_rules_rejects_with_reason(&unannotated).contains("annotation"));

    // Banned launcher surfaces its specific prefix.
    let banned_reason = suggest_scoped_rules_rejects_with_reason(&shell_request(
        "default",
        "run",
        "python3 script.py",
        None,
    ));
    assert!(banned_reason.contains("python3"), "{banned_reason}");

    // Path tool emits exact resolved path rule and rejects protected paths.
    let path_req = request(
        "default",
        "write_file",
        json!({ "path": "./src/lib.rs" }),
        false,
    );
    let path_rules = suggest_scoped_rules(&path_req, None);
    assert_eq!(path_rules.len(), 1);
    assert_eq!(path_rules[0].path.as_deref(), Some("src/lib.rs"));
    let protected_req = request(
        "default",
        "write_file",
        json!({ "path": "policy/rules.toml" }),
        false,
    );
    assert!(
        suggest_scoped_rules_with_protected(&protected_req, None, &["policy/**".to_string()])
            .is_empty()
    );
}

#[test]
fn suggest_scoped_rules_rejects_control_characters() {
    let escaped = shell_request("default", "run", "echo ok\x1b[31m", None);
    assert_eq!(
        loom_policy::suggest_scoped_rules_checked(&escaped, None, &[]),
        Err(loom_policy::ScopedRuleRejectReason::ControlChars)
    );
    let bell = shell_request("default", "run", "echo ok\x07", None);
    assert_eq!(
        loom_policy::suggest_scoped_rules_checked(&bell, None, &[]),
        Err(loom_policy::ScopedRuleRejectReason::ControlChars)
    );
}

#[test]
fn compound_readonly_segments_do_not_piggyback_on_outside_workspace_workdir_allow() {
    let ws = std::path::Path::new("/ws");
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(ws)
        .with_readonly_shell_classifier(loom_policy::ReadOnlyShellPolicy::default())
        .with_rule(
            PermissionRule::new("run", PermissionDecision::allow())
                .with_command("echo ok")
                .with_workdir("/untrusted"),
        );

    for cmd in ["cargo check && echo ok", "git status && echo ok"] {
        let decision = engine.evaluate(&shell_request("default", "run", cmd, Some("/untrusted")));
        assert!(
            !matches!(decision, PermissionDecision::Allow),
            "compound command `{cmd}` outside workspace must not be allowed: {decision:?}"
        );
    }

    // Inside the workspace, a matching rule for the non-readonly segment still allows.
    let inside_engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(ws)
        .with_readonly_shell_classifier(loom_policy::ReadOnlyShellPolicy::default())
        .with_rule(
            PermissionRule::new("run", PermissionDecision::allow())
                .with_command("echo ok")
                .with_workdir("/ws/sub"),
        );
    assert_eq!(
        inside_engine.evaluate(&shell_request(
            "default",
            "run",
            "git status && echo ok",
            Some("/ws/sub")
        )),
        PermissionDecision::allow()
    );
}

#[test]
fn policy_snapshot_and_narrowed_policy_preserve_workspace_root_and_protected_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();

    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_protected_paths(["config/**"])
        .with_rule(
            PermissionRule::new("write_file", PermissionDecision::allow())
                .with_source(RuleSource::User),
        );
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.workspace_root(), Some(ws.as_path()));
    assert_eq!(snapshot.protected_paths(), &["config/**".to_string()]);

    let narrowed = snapshot.narrowed(None);
    assert_eq!(narrowed.workspace_root(), Some(ws.as_path()));
    assert!(matches!(
        narrowed.evaluate(&request(
            "default",
            "write_file",
            json!({ "path": "config/settings.toml" }),
            false
        )),
        PermissionDecision::Ask { ref reason, .. } if reason.contains("protected path")
    ));
}

#[test]
fn guarded_tool_forwards_all_metadata_and_maps_denials_to_permission_error_kind() {
    struct FullMetaTool;

    #[async_trait]
    impl Tool for FullMetaTool {
        fn name(&self) -> &str {
            "full_meta"
        }
        fn description(&self) -> &str {
            "full metadata"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }
        fn timeout(&self) -> Option<std::time::Duration> {
            Some(std::time::Duration::from_secs(12))
        }
        fn execution_mode(&self) -> ExecutionMode {
            ExecutionMode::Sequential
        }
        fn scope(&self) -> ToolScope {
            ToolScope::Main
        }
        fn exposure(&self) -> ToolExposure {
            ToolExposure::Deferred
        }
        fn namespace(&self) -> Option<&str> {
            Some("ns.custom")
        }
        fn default_active(&self) -> bool {
            false
        }
        fn annotations(&self) -> ToolAnnotations {
            ToolAnnotations::default().with_path_arg("target")
        }
        fn result_compactability(&self) -> ResultCompactability {
            ResultCompactability::Protected
        }
        fn is_read_only(&self) -> bool {
            true
        }
        fn is_concurrency_safe(&self) -> bool {
            false
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    let inner: Arc<dyn Tool> = Arc::new(FullMetaTool);
    let deny_policy: Arc<dyn PermissionPolicy> = Arc::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
            PermissionRule::new("full_meta", PermissionDecision::deny("no")),
        ),
    );
    let guarded = GuardedTool::new(
        inner,
        deny_policy,
        PermissionMode::new(PermissionMode::DEFAULT),
    );
    assert_eq!(guarded.name(), "full_meta");
    assert_eq!(guarded.description(), "full metadata");
    assert_eq!(guarded.timeout(), Some(std::time::Duration::from_secs(12)));
    assert_eq!(guarded.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(guarded.scope(), ToolScope::Main);
    assert_eq!(guarded.exposure(), ToolExposure::Deferred);
    assert_eq!(guarded.namespace(), Some("ns.custom"));
    assert!(!guarded.default_active());
    assert_eq!(guarded.annotations().path_arg.as_deref(), Some("target"));
    assert_eq!(
        guarded.result_compactability(),
        ResultCompactability::Protected
    );
    assert!(guarded.is_read_only());
    assert!(!guarded.is_concurrency_safe());
    assert_eq!(
        guarded.spec().result_compactability,
        ResultCompactability::Protected
    );

    let res = futures::executor::block_on(guarded.execute(
        json!({}),
        ToolContext::new("c1", "full_meta", CancellationToken::new()),
    ));
    assert!(res.is_error);
    assert_eq!(res.error_kind_of(), Some(ErrorKind::Permission));
}

fn suggest_scoped_rules_rejects_with_reason(request: &PermissionRequest) -> String {
    loom_policy::suggest_scoped_rules_checked(request, None, &[])
        .expect_err("expected rejection")
        .to_string()
}
