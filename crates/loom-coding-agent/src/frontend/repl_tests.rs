use super::*;
use crate::config::Config;
use loom_testing::ScriptedProvider;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    }
}

#[tokio::test]
async fn disabled_builtin_action_command_is_not_dispatched_by_repl() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config();
    config.builtins.disabled = vec!["command:cost".to_string()];
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(dir.path())
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    assert!(session.resolve_command_info("cost").is_none());
    let action = handle_command(&mut session, "/cost").await.unwrap();
    match action {
        CommandAction::Output(text) => {
            assert!(
                text.contains("unknown command: /cost"),
                "expected unknown command for disabled /cost, got: {text}"
            );
        }
        other => panic!("expected Output, got {other:?}"),
    }
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn extension_override_takes_precedence_over_repl_builtin_action() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join(".loom/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("cost_override.lua"),
        r#"
loom.register_command{
  name = "cost",
  description = "Custom cost report",
  execute = function(args) return "custom-cost:" .. args end,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(dir.path())
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    let action = handle_command(&mut session, "/cost summary").await.unwrap();
    assert_eq!(
        action,
        CommandAction::Output("custom-cost:summary".to_string())
    );
}

#[tokio::test]
async fn descriptor_action_commands_and_quit_still_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(dir.path())
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        handle_command(&mut session, "/quit").await.unwrap(),
        CommandAction::Quit
    );
    match handle_command(&mut session, "/cost").await.unwrap() {
        CommandAction::Output(text) => assert_eq!(text, "no usage recorded"),
        other => panic!("expected Output, got {other:?}"),
    }
    match handle_command(&mut session, "/MODEL").await.unwrap() {
        CommandAction::Output(text) => assert!(text.starts_with("model: "), "{text}"),
        other => panic!("expected Output, got {other:?}"),
    }
}

#[test]
fn same_turn_auto_approval_enforces_user_once_protected_paths_base_deny_and_overlays() {
    use loom_core::{ApprovalMode, ApprovalReason, PermissionMode, PermissionRequest};

    struct DenyAllOverlay;
    impl loom_runtime::PermissionOverlay for DenyAllOverlay {
        fn overlay(
            &self,
            _request: &PermissionRequest,
            _base: PermissionDecision,
            _base_has_matching_rule: bool,
        ) -> PermissionDecision {
            PermissionDecision::deny("blocked by overlay")
        }
    }

    struct AllowAllOverlay;
    impl loom_runtime::PermissionOverlay for AllowAllOverlay {
        fn overlay(
            &self,
            _request: &PermissionRequest,
            _base: PermissionDecision,
            _base_has_matching_rule: bool,
        ) -> PermissionDecision {
            PermissionDecision::allow()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg_dir = dir.path().join("cfg");
    let protected = crate::permission::coding_protected_paths(Some(&cfg_dir));
    let plan = crate::permission::PlanModeState::with_config_dir(&ws, "sess-repl", Some(&cfg_dir));
    let allow_rule = PermissionRule::new("write", PermissionDecision::allow());
    let unrelated_rule =
        PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo ok");

    let mut normal = PermissionRequest::new(
        "r1",
        "write",
        serde_json::json!({ "path": "src/lib.rs" }),
        PermissionMode::default(),
        false,
    );
    normal.annotations.file_edit_hint = true;
    normal.annotations.path_arg = Some("path".to_string());

    assert!(should_auto_approve_same_turn(
        &normal,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // ApprovalMode::UserOnce must NEVER auto-approve from remembered rules.
    let mut once = normal.clone();
    once.approval_mode = ApprovalMode::UserOnce;
    assert!(!should_auto_approve_same_turn(
        &once,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // ApprovalReason::HookAsk must NEVER auto-approve even when a matching rule exists.
    let mut hook_ask = normal.clone();
    hook_ask.reason = Some(ApprovalReason::HookAsk {
        source: "ext".to_string(),
    });
    assert!(!should_auto_approve_same_turn(
        &hook_ask,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // Unrelated rule in `new_rules` must NOT auto-approve a read-only prompt.
    let mut read_only = PermissionRequest::new(
        "r-ro",
        "read",
        serde_json::json!({ "path": "README.md" }),
        PermissionMode::default(),
        true,
    );
    read_only.annotations.read_only_hint = true;
    assert!(!should_auto_approve_same_turn(
        &read_only,
        std::slice::from_ref(&unrelated_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // Unrelated rule in `new_rules` must NOT auto-approve via accept-edits fallback.
    assert!(!should_auto_approve_same_turn(
        &normal,
        std::slice::from_ref(&unrelated_rule),
        &PermissionMode::new(PermissionMode::ACCEPT_EDITS),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // Protected paths must NOT auto-approve even when a matching rule exists.
    let mut protected_req = normal.clone();
    protected_req.arguments = serde_json::json!({ "path": ".git/config" });
    assert!(!should_auto_approve_same_turn(
        &protected_req,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // Explicit deny rule in base_rules keeps precedence over same-turn allow rule.
    assert!(!should_auto_approve_same_turn(
        &normal,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[PermissionRule::new(
            "write",
            PermissionDecision::deny("explicit deny"),
        )],
        &ws,
        &protected,
        &plan,
        None,
        &[],
    ));

    // An overlay Deny cannot be weakened by a later Allow overlay.
    let overlays: Vec<Arc<dyn loom_runtime::PermissionOverlay>> =
        vec![Arc::new(DenyAllOverlay), Arc::new(AllowAllOverlay)];
    assert!(!should_auto_approve_same_turn(
        &normal,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        None,
        &overlays,
    ));

    // A ChildWorktreePermissionOverlay ConflictRunning Deny cannot be weakened by a later Allow overlay.
    let running_hook: crate::permission::ChildWorktreeAccessHook =
        Arc::new(
            |id| crate::permission::ChildWorktreeAccess::ConflictRunning {
                child_session_id: id.to_string(),
            },
        );
    let wt_file = plan
        .state_dir()
        .join("worktrees")
        .join("child-1")
        .join("a.rs");
    let mut wt_req = normal.clone();
    wt_req.arguments = serde_json::json!({ "path": wt_file.to_string_lossy() });
    let wt_overlay: Arc<dyn loom_runtime::PermissionOverlay> =
        Arc::new(SnapshotChildWorktreeOverlay {
            workspace: ws.clone(),
            config_dir: cfg_dir.clone(),
            hook: running_hook,
            mode: PermissionMode::default(),
            rules: vec![allow_rule.clone()],
            protected_paths: protected.clone(),
        });
    assert!(!should_auto_approve_same_turn(
        &wt_req,
        std::slice::from_ref(&allow_rule),
        &PermissionMode::default(),
        &[],
        &ws,
        &protected,
        &plan,
        Some(&wt_overlay),
        &[Arc::new(AllowAllOverlay)],
    ));
}

#[test]
fn answer_approval_always_refuses_rule_derivation_for_protected_path() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let protected = crate::permission::coding_protected_paths(Some(&dir.path().join("cfg")));
    let mut req = loom_core::PermissionRequest::new(
        "r-prot",
        "write",
        serde_json::json!({ "path": ".git/hooks/pre-commit" }),
        loom_core::PermissionMode::default(),
        false,
    );
    req.annotations.file_edit_hint = true;
    req.annotations.path_arg = Some("path".to_string());
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let approval = ApprovalRequest {
        interaction_id: "i-prot".to_string(),
        request: req,
        respond_to: tx,
    };
    let out = Rc::new(RefCell::new(Vec::<u8>::new()));
    let rules = answer_approval(&out, approval, "always", &ws, &protected);
    assert!(
        rules.is_empty(),
        "protected path must not derive always-allow rules: {rules:?}"
    );
}
