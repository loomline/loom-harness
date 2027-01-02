use super::*;
use loom_core::{PermissionMode, ToolAnnotations};
use loom_policy::PermissionRule;
use serde_json::json;

fn plan_state() -> PlanModeState {
    PlanModeState::new("/tmp/loom-plan-ws", "sess1")
}

fn policy_with_base(mode: &str, plan: &PlanModeState) -> CodingPermissionPolicy {
    CodingPermissionPolicy::new(PolicyEngine::new(PermissionMode::new(mode)), plan.clone())
}

fn request(tool_name: &str, arguments: serde_json::Value, is_read_only: bool) -> PermissionRequest {
    let annotations = match tool_name {
        "write" | "edit" | "exit_plan_mode" => ToolAnnotations::default().with_file_edit_hint(true),
        "read" | "glob" | "enter_plan_mode" | "skill" | "tool_search" => ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        },
        "bash" => ToolAnnotations::default().with_shell_command_arg("command"),
        _ => ToolAnnotations::default(),
    };
    PermissionRequest::new(
        "call-1",
        tool_name,
        arguments,
        PermissionMode::new("default"),
        is_read_only,
    )
    .with_annotations(annotations)
}

#[test]
fn plan_paths_are_lexical_and_workspace_bound() {
    let plan = plan_state();
    let expected_dir = crate::config::workspace_layout(Path::new("/tmp/loom-plan-ws"))
        .state_dir()
        .join("plans");
    assert_eq!(plan.plan_dir(), expected_dir.as_path());
    assert_eq!(plan.plan_path(), expected_dir.join("sess1.md"));
    assert!(!plan.is_active());
    plan.set_active(true);
    assert!(plan.is_active());
    plan.set_active(false);
    assert!(!plan.is_active());
}

#[test]
fn exit_plan_mode_asks_only_while_active() {
    let plan = plan_state();
    let policy = policy_with_base("bypass", &plan);
    let exit = request("exit_plan_mode", json!({"plan": "p"}), false);
    assert_eq!(policy.evaluate(&exit), PermissionDecision::allow());

    plan.set_active(true);
    assert_eq!(
        policy.evaluate(&exit),
        PermissionDecision::ask("approve plan before leaving plan mode")
    );
}

#[test]
fn active_plan_allows_read_only_and_meta_tools() {
    let plan = plan_state();
    plan.set_active(true);
    let policy = policy_with_base("default", &plan);
    assert_eq!(
        policy.evaluate(&request("read", json!({"path": "any.txt"}), true)),
        PermissionDecision::allow()
    );
    assert_eq!(
        policy.evaluate(&request("glob", json!({"pattern": "*"}), true)),
        PermissionDecision::allow()
    );
    for tool in ["enter_plan_mode", "skill", "tool_search"] {
        assert_eq!(
            policy.evaluate(&request(tool, json!({}), true)),
            PermissionDecision::allow(),
            "{tool}"
        );
    }
}

#[test]
fn active_plan_allows_write_edit_only_inside_plan_dir() {
    let plan = plan_state();
    plan.set_active(true);
    let policy = policy_with_base("bypass", &plan);
    let plan_file = plan.plan_path();
    let plan_sub = plan.plan_dir().join("sub").join("..").join("sess1.md");
    let escape = plan.plan_dir().join("..").join("..").join("notes.txt");
    let plan_file_str = plan_file.to_string_lossy().to_string();
    let plan_sub_str = plan_sub.to_string_lossy().to_string();
    let escape_str = escape.to_string_lossy().to_string();

    for tool in ["write", "edit"] {
        for allowed in [plan_file_str.as_str(), plan_sub_str.as_str()] {
            assert_eq!(
                policy.evaluate(&request(tool, json!({"path": allowed}), false)),
                PermissionDecision::allow(),
                "{tool} {allowed}"
            );
        }
        for denied in [
            "notes.txt",
            "src/.loom/plans/sess1.md",
            "../outside.md",
            escape_str.as_str(),
            "/tmp/other/sess1.md",
            "/etc/passwd",
        ] {
            assert_eq!(
                policy.evaluate(&request(tool, json!({"path": denied}), false)),
                PermissionDecision::deny(PLAN_WRITE_DENIED),
                "{tool} {denied}"
            );
        }
        assert_eq!(
            policy.evaluate(&request(tool, json!({}), false)),
            PermissionDecision::deny(PLAN_WRITE_DENIED),
            "{tool} missing path"
        );
    }
}

#[cfg(unix)]
#[test]
fn active_plan_denies_write_through_symlinked_plan_paths() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, workspace.join(".loom").join("plans")).unwrap();
    let plan = PlanModeState::new(&workspace, "sess1");
    plan.set_active(true);
    let policy = policy_with_base("bypass", &plan);
    assert_eq!(
        policy.evaluate(&request(
            "write",
            json!({"path": ".loom/plans/sess1.md"}),
            false
        )),
        PermissionDecision::deny(PLAN_WRITE_DENIED),
        "symlinked plan directory must not escape the workspace"
    );

    let workspace = dir.path().join("ws2");
    std::fs::create_dir_all(workspace.join(".loom").join("plans")).unwrap();
    let target = dir.path().join("target.txt");
    std::fs::write(&target, "keep").unwrap();
    symlink(&target, workspace.join(".loom/plans/sess1.md")).unwrap();
    let plan = PlanModeState::new(&workspace, "sess1");
    plan.set_active(true);
    let policy = policy_with_base("bypass", &plan);
    assert_eq!(
        policy.evaluate(&request(
            "edit",
            json!({"path": ".loom/plans/sess1.md"}),
            false
        )),
        PermissionDecision::deny(PLAN_WRITE_DENIED),
        "symlinked plan file must not redirect the write"
    );
}

#[test]
fn active_plan_denies_other_mutating_tools() {
    let plan = plan_state();
    plan.set_active(true);
    let policy = policy_with_base("bypass", &plan);
    assert_eq!(
        policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
        PermissionDecision::deny(
            "plan mode is read-only; tool `bash` is unavailable until the plan is approved"
        )
    );
}

#[cfg(unix)]
#[test]
fn plan_contents_ignores_symlink_target() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let plan = PlanModeState::new(&workspace, "sess1");
    std::fs::create_dir_all(plan.plan_dir()).unwrap();
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "TOP SECRET").unwrap();
    symlink(&secret, plan.plan_path()).unwrap();
    assert_eq!(plan.plan_contents(), None);
}

#[cfg(unix)]
#[test]
fn plan_contents_rejects_fifo_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let plan = PlanModeState::new(&workspace, "sess1");
    std::fs::create_dir_all(plan.plan_dir()).unwrap();
    let c_path = CString::new(plan.plan_path().as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    assert_eq!(plan.plan_contents(), None);
}

#[test]
fn plan_contents_caps_size_and_rejects_non_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let plan = PlanModeState::new(&workspace, "sess1");
    std::fs::create_dir_all(plan.plan_dir()).unwrap();
    std::fs::write(plan.plan_path(), "# Plan\n- step").unwrap();
    assert_eq!(plan.plan_contents().as_deref(), Some("# Plan\n- step"));

    std::fs::write(plan.plan_path(), "x".repeat(128 * 1024)).unwrap();
    assert_eq!(plan.plan_contents(), None);

    std::fs::remove_file(plan.plan_path()).unwrap();
    std::fs::create_dir(plan.plan_path()).unwrap();
    assert_eq!(plan.plan_contents(), None);
}

#[test]
fn active_plan_preserves_explicit_base_deny_rules() {
    let plan = plan_state();
    plan.set_active(true);
    let base = PolicyEngine::with_rules(
        PermissionMode::new("default"),
        vec![
            PermissionRule::new("bash", PermissionDecision::deny("bash blocked")),
            PermissionRule::new("read", PermissionDecision::deny("read blocked")),
            PermissionRule::new("exit_plan_mode", PermissionDecision::deny("exit blocked")),
        ],
    );
    let policy = CodingPermissionPolicy::new(base, plan);
    assert_eq!(
        policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
        PermissionDecision::deny("bash blocked")
    );
    assert_eq!(
        policy.evaluate(&request("read", json!({"path": "any.txt"}), true)),
        PermissionDecision::deny("read blocked")
    );
    assert_eq!(
        policy.evaluate(&request("exit_plan_mode", json!({"plan": "p"}), false)),
        PermissionDecision::deny("exit blocked")
    );
}

#[test]
fn active_plan_preserves_explicit_base_ask_rules() {
    let plan = plan_state();
    plan.set_active(true);
    let base = PolicyEngine::with_rules(
        PermissionMode::new("default"),
        vec![
            PermissionRule::new("bash", PermissionDecision::ask("ask bash")),
            PermissionRule::new("read", PermissionDecision::ask("ask read")),
            PermissionRule::new("exit_plan_mode", PermissionDecision::ask("ask exit")),
        ],
    );
    let policy = CodingPermissionPolicy::new(base, plan);
    assert_eq!(
        policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
        PermissionDecision::ask("ask bash")
    );
    assert_eq!(
        policy.evaluate(&request("read", json!({"path": "any.txt"}), true)),
        PermissionDecision::ask("ask read")
    );
    assert_eq!(
        policy.evaluate(&request("exit_plan_mode", json!({"plan": "p"}), false)),
        PermissionDecision::ask("ask exit")
    );
}

#[test]
fn active_plan_ignores_mode_fallback_ask_for_plan_writes() {
    let plan = plan_state();
    plan.set_active(true);
    let policy = policy_with_base("default", &plan);
    let plan_file = plan.plan_path().to_string_lossy().to_string();
    assert_eq!(
        policy.evaluate(&request("write", json!({"path": plan_file}), false)),
        PermissionDecision::allow()
    );
    assert_eq!(
        policy.evaluate(&request("write", json!({"path": "notes.txt"}), false)),
        PermissionDecision::deny(PLAN_WRITE_DENIED)
    );
}

#[test]
fn inactive_plan_delegates_to_base_policy() {
    let plan = plan_state();
    let policy = policy_with_base("default", &plan);
    assert_eq!(
        policy.evaluate(&request("read", json!({"path": "x"}), true)),
        PermissionDecision::allow()
    );
    assert_eq!(
        policy.evaluate(&request("write", json!({"path": "x"}), false)),
        PermissionDecision::ask("tool `write` requires approval")
    );

    // Bypass allows everything except an explicit deny rule.
    let plan = plan_state();
    let base = PolicyEngine::with_rules(
        PermissionMode::new("bypass"),
        vec![PermissionRule::new(
            "bash",
            PermissionDecision::deny("blocked"),
        )],
    );
    let policy = CodingPermissionPolicy::new(base, plan);
    assert_eq!(
        policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
        PermissionDecision::deny("blocked")
    );
    assert_eq!(
        policy.evaluate(&request("write", json!({"path": "x"}), false)),
        PermissionDecision::allow()
    );
}

#[test]
fn permission_snapshot_composes_definition_modes_without_widening() {
    let plan = plan_state();
    let rules =
        vec![PermissionRule::new("write", PermissionDecision::allow()).with_path("allowed.txt")];
    let parent = CodingPermissionSnapshot::new(PermissionMode::new("bypass"), rules, plan.clone());
    let child = parent.narrowed_by_mode(Some(&PermissionMode::new("dont-ask")));
    assert_eq!(child.mode().as_str(), PermissionMode::DONT_ASK);
    let allowed_write = request("write", json!({"path": "allowed.txt"}), false);
    assert_eq!(child.evaluate(&allowed_write), PermissionDecision::allow());
    let other_write = request("write", json!({"path": "other.txt"}), false);
    assert_eq!(
        child.evaluate(&other_write),
        PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
    );
    assert_eq!(
        child.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
        PermissionDecision::deny("tool `bash` requires approval (dont-ask mode)")
    );

    // A less restrictive grandchild definition cannot widen the already
    // narrowed parent snapshot, and the effective mode stays narrowed.
    let grandchild = child.narrowed_by_mode(Some(&PermissionMode::new("bypass")));
    assert_eq!(grandchild.mode().as_str(), PermissionMode::DONT_ASK);
    assert_eq!(
        grandchild.evaluate(&other_write),
        PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
    );

    // Explicit parent ask rules still beat a bypass definition mode.
    let ask_parent = CodingPermissionSnapshot::new(
        PermissionMode::new("default"),
        vec![PermissionRule::new(
            "write",
            PermissionDecision::ask("confirm write"),
        )],
        plan.clone(),
    );
    let elevated = ask_parent.narrowed_by_mode(Some(&PermissionMode::new("bypass")));
    assert_eq!(
        elevated.evaluate(&allowed_write),
        PermissionDecision::ask("confirm write")
    );
    assert_eq!(elevated.mode().as_str(), PermissionMode::DEFAULT);

    // The existing unrestricted `narrowed` path still blocks everything.
    let legacy = parent.narrowed(Some(Arc::new(PolicyEngine::new(PermissionMode::new(
        "dont-ask",
    )))));
    assert_eq!(
        legacy.evaluate(&allowed_write),
        PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
    );
}

#[test]
fn always_allow_rule_scopes_by_command_path_or_tool() {
    let shell = ToolAnnotations::default().with_shell_command_arg("command");
    let bash = always_allow_rule("bash", &json!({"command": "echo hi*"}), &shell).unwrap();
    assert_eq!(
        bash,
        PermissionRule::new("bash", PermissionDecision::allow())
            .with_command("echo hi\\*")
            .with_source(loom_policy::RuleSource::Grant)
    );
    let edit = ToolAnnotations::default().with_file_edit_hint(true);
    let write = always_allow_rule("write", &json!({"path": "src/a.rs"}), &edit).unwrap();
    assert_eq!(
        write,
        PermissionRule::new("write", PermissionDecision::allow())
            .with_path("src/a.rs")
            .with_source(loom_policy::RuleSource::Grant)
    );
    // Unannotated tools and annotated shell tools without their command
    // argument never fall back to a tool-wide allow rule.
    assert!(
        always_allow_rule("custom", &json!({"other": 1}), &ToolAnnotations::default()).is_none()
    );
    assert!(always_allow_rule("bash", &json!({"path": "x"}), &shell).is_none());
}

#[test]
fn always_allow_rule_uses_annotated_argument_keys_for_custom_tools() {
    let shell = ToolAnnotations::default().with_shell_command_arg("cmdline");
    let custom_shell = always_allow_rule("run", &json!({"cmdline": "ls *"}), &shell).unwrap();
    assert_eq!(
        custom_shell,
        PermissionRule::new("run", PermissionDecision::allow())
            .with_command("ls \\*")
            .with_source(loom_policy::RuleSource::Grant)
    );
    let edit = ToolAnnotations::default().with_file_edit_hint(true);
    let custom_edit = always_allow_rule("apply_patch", &json!({"path": "a b.rs"}), &edit).unwrap();
    assert_eq!(
        custom_edit,
        PermissionRule::new("apply_patch", PermissionDecision::allow())
            .with_path("a b.rs")
            .with_source(loom_policy::RuleSource::Grant)
    );
    // Unannotated tools with path args get a scoped path rule from
    // `suggest_scoped_rules_with_protected`.
    let scoped = always_allow_rule(
        "custom",
        &json!({"path": "src/a.rs"}),
        &ToolAnnotations::default(),
    );
    assert_eq!(
        scoped,
        Some(
            PermissionRule::new("custom", PermissionDecision::allow())
                .with_path("src/a.rs")
                .with_source(loom_policy::RuleSource::Grant)
        )
    );
}

#[test]
fn active_plan_uses_annotations_for_custom_tools() {
    let plan = plan_state();
    plan.set_active(true);
    let policy = policy_with_base("bypass", &plan);
    let edit = ToolAnnotations::default().with_file_edit_hint(true);
    let plan_file = plan.plan_path().to_string_lossy().to_string();

    let allowed =
        request("apply_patch", json!({"path": plan_file}), false).with_annotations(edit.clone());
    assert_eq!(policy.evaluate(&allowed), PermissionDecision::allow());

    let denied = request("apply_patch", json!({"path": "notes.txt"}), false).with_annotations(edit);
    assert!(matches!(
        policy.evaluate(&denied),
        PermissionDecision::Deny { .. }
    ));

    let read_only = request("inspect_state", json!({}), true).with_annotations(ToolAnnotations {
        read_only_hint: true,
        ..ToolAnnotations::default()
    });
    assert_eq!(policy.evaluate(&read_only), PermissionDecision::allow());

    let hint_only = request("inspect_state", json!({}), false).with_annotations(ToolAnnotations {
        read_only_hint: true,
        ..ToolAnnotations::default()
    });
    assert!(matches!(
        policy.evaluate(&hint_only),
        PermissionDecision::Deny { .. }
    ));

    let destructive = request("inspect_state", json!({}), true).with_annotations(ToolAnnotations {
        read_only_hint: true,
        destructive_hint: true,
        ..ToolAnnotations::default()
    });
    assert!(matches!(
        policy.evaluate(&destructive),
        PermissionDecision::Deny { .. }
    ));

    let destructive_edit = request(
        "destroy_plan",
        json!({"path": ".loom/plans/sess1.md"}),
        false,
    )
    .with_annotations(ToolAnnotations {
        file_edit_hint: true,
        destructive_hint: true,
        ..ToolAnnotations::default()
    });
    assert!(matches!(
        policy.evaluate(&destructive_edit),
        PermissionDecision::Deny { .. }
    ));

    let unannotated = request(
        "custom_mutate",
        json!({"path": ".loom/plans/sess1.md"}),
        false,
    );
    assert!(matches!(
        policy.evaluate(&unannotated),
        PermissionDecision::Deny { .. }
    ));
}

#[test]
fn set_plan_file_if_confined_rejects_plan_dir_and_non_md_paths() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let plan = PlanModeState::new(&workspace, "sess1");
    let original = plan.plan_path();
    let plan_dir = plan.plan_dir().to_path_buf();
    let plan_dir_str = plan_dir.to_string_lossy().to_string();
    let plan_dir_slash = format!("{plan_dir_str}/");
    let notes_txt = plan_dir.join("notes.txt").to_string_lossy().to_string();
    let custom_md = plan_dir.join("custom.md").to_string_lossy().to_string();
    assert!(!plan.set_plan_file_if_confined(&plan_dir_str));
    assert!(!plan.set_plan_file_if_confined(&plan_dir_slash));
    assert!(!plan.set_plan_file_if_confined(&notes_txt));
    assert!(!plan.set_plan_file_if_confined("notes.md"));
    assert_eq!(plan.plan_path(), original);
    assert!(plan.set_plan_file_if_confined(&custom_md));
    assert!(plan.plan_path().ends_with("custom.md"));
}

#[cfg(unix)]
#[test]
fn symlinked_state_dir_and_plans_root_are_rejected_across_all_plan_helpers() {
    use std::os::unix::fs::symlink;

    // Symlinked `<state_dir>/plans -> /outside`
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("cfg");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let plan = PlanModeState::with_config_dir(&ws, "sess-root-sym", Some(&cfg));
    std::fs::create_dir_all(plan.state_dir()).unwrap();
    symlink(&outside, plan.plan_dir()).unwrap();
    std::fs::write(outside.join("sess-root-sym.md"), "SECRET").unwrap();

    assert!(!plan.plan_path_is_confined());
    assert!(!plan.allows_write_path(&plan.plan_path().to_string_lossy()));
    assert_eq!(plan.plan_contents(), None);
    assert!(plan.write_plan_file_confined(b"overwrite").is_err());
    assert_eq!(
        std::fs::read_to_string(outside.join("sess-root-sym.md")).unwrap(),
        "SECRET"
    );

    // Symlinked `<state_dir> -> /outside2`
    let ws2 = dir.path().join("ws2");
    let cfg2 = dir.path().join("cfg2");
    let outside2 = dir.path().join("outside2");
    std::fs::create_dir_all(&ws2).unwrap();
    std::fs::create_dir_all(outside2.join("plans")).unwrap();
    let plan2 = PlanModeState::with_config_dir(&ws2, "sess-state-sym", Some(&cfg2));
    std::fs::create_dir_all(plan2.state_dir().parent().unwrap()).unwrap();
    symlink(&outside2, plan2.state_dir()).unwrap();
    std::fs::write(outside2.join("plans").join("sess-state-sym.md"), "SECRET2").unwrap();

    assert!(!plan2.plan_path_is_confined());
    assert!(!plan2.allows_write_path(&plan2.plan_path().to_string_lossy()));
    assert_eq!(plan2.plan_contents(), None);
    assert!(plan2.write_plan_file_confined(b"overwrite").is_err());
    assert_eq!(
        std::fs::read_to_string(outside2.join("plans").join("sess-state-sym.md")).unwrap(),
        "SECRET2"
    );

    // Symlinked `<state_dir>/worktrees -> /outside3`
    let ws3 = dir.path().join("ws3");
    let cfg3 = dir.path().join("cfg3");
    let outside3 = dir.path().join("outside3");
    std::fs::create_dir_all(&ws3).unwrap();
    std::fs::create_dir_all(outside3.join("child-1")).unwrap();
    let state3 = crate::config::workspace_layout_for(&ws3, Some(&cfg3))
        .state_dir()
        .to_path_buf();
    std::fs::create_dir_all(&state3).unwrap();
    symlink(&outside3, state3.join("worktrees")).unwrap();
    let wt_target = state3.join("worktrees").join("child-1").join("a.rs");
    assert_eq!(
        resolve_child_worktree_id_with_config_dir(&ws3, Some(&cfg3), &wt_target.to_string_lossy()),
        None
    );
}

#[cfg(unix)]
#[test]
fn write_plan_file_confined_rejects_fifo_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("cfg");
    let plan = PlanModeState::with_config_dir(&ws, "sess-fifo", Some(&cfg));
    std::fs::create_dir_all(plan.plan_dir()).unwrap();
    let c_path = CString::new(plan.plan_path().as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let (tx, rx) = std::sync::mpsc::channel();
    let plan_clone = plan.clone();
    std::thread::spawn(move || {
        let _ = tx.send(plan_clone.write_plan_file_confined(b"blocked"));
    });
    let result = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("write_plan_file_confined hung on FIFO");
    assert!(
        result.is_err(),
        "expected FIFO write failure, got {result:?}"
    );
}

#[test]
fn active_plan_overlay_does_not_widen_policy_or_snapshot_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    let plan = PlanModeState::with_config_dir(&ws, "sess-nowiden", Some(&cfg));
    plan.set_active(true);
    let plan_file = plan.plan_path().to_string_lossy().to_string();
    let protected = coding_protected_paths(Some(&cfg));

    let outside_read = request("read", json!({"path": "/etc/passwd"}), true);
    let dangerous_ro_bash =
        request("bash", json!({"command": "rm -rf /"}), true).with_annotations(ToolAnnotations {
            read_only_hint: true,
            shell_command_arg: Some("command".to_string()),
            ..ToolAnnotations::default()
        });
    let exit_req = request("exit_plan_mode", json!({"plan": "p"}), false);
    let in_ws_read = request("read", json!({"path": "README.md"}), true);
    let plan_write = request("write", json!({"path": plan_file}), false);

    // default mode: outside-workspace read stays Ask; dangerous read-only command stays UserOnce Ask.
    let default_policy = CodingPermissionPolicy::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
            .with_workspace_root(ws.clone())
            .with_protected_paths(protected.clone()),
        plan.clone(),
    );
    let default_snapshot = CodingPermissionSnapshot::new(
        PermissionMode::new(PermissionMode::DEFAULT),
        Vec::new(),
        plan.clone(),
    )
    .with_workspace_root(ws.clone())
    .with_protected_paths(protected.clone());
    assert!(matches!(
        default_policy.evaluate(&outside_read),
        PermissionDecision::Ask { .. }
    ));
    assert!(matches!(
        default_snapshot.evaluate(&outside_read),
        PermissionDecision::Ask { .. }
    ));
    assert!(matches!(
        default_policy.evaluate(&dangerous_ro_bash),
        PermissionDecision::Ask {
            approval_mode: loom_core::ApprovalMode::UserOnce,
            ..
        }
    ));
    assert!(matches!(
        default_snapshot.evaluate(&dangerous_ro_bash),
        PermissionDecision::Ask {
            approval_mode: loom_core::ApprovalMode::UserOnce,
            ..
        }
    ));
    assert_eq!(
        default_policy.evaluate(&plan_write),
        PermissionDecision::allow()
    );
    assert_eq!(
        default_snapshot.evaluate(&plan_write),
        PermissionDecision::allow()
    );

    // guarded mode: UserOnce ask on confined plan write (protected/outside-ws) is NOT widened.
    let guarded_policy = CodingPermissionPolicy::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::GUARDED))
            .with_workspace_root(ws.clone())
            .with_protected_paths(protected.clone()),
        plan.clone(),
    );
    let guarded_snapshot = CodingPermissionSnapshot::new(
        PermissionMode::new(PermissionMode::GUARDED),
        Vec::new(),
        plan.clone(),
    )
    .with_workspace_root(ws.clone())
    .with_protected_paths(protected.clone());
    assert!(matches!(
        guarded_policy.evaluate(&plan_write),
        PermissionDecision::Ask {
            approval_mode: loom_core::ApprovalMode::UserOnce,
            ..
        }
    ));
    assert!(matches!(
        guarded_snapshot.evaluate(&plan_write),
        PermissionDecision::Ask {
            approval_mode: loom_core::ApprovalMode::UserOnce,
            ..
        }
    ));

    // dont-ask mode: exit_plan_mode, read, and plan write are NOT widened.
    let dont_ask_policy = CodingPermissionPolicy::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::DONT_ASK))
            .with_workspace_root(ws.clone())
            .with_protected_paths(protected.clone()),
        plan.clone(),
    );
    let dont_ask_snapshot = CodingPermissionSnapshot::new(
        PermissionMode::new(PermissionMode::DONT_ASK),
        Vec::new(),
        plan.clone(),
    )
    .with_workspace_root(ws.clone())
    .with_protected_paths(protected);
    assert!(dont_ask_policy.evaluate(&exit_req).is_denied());
    assert!(dont_ask_snapshot.evaluate(&exit_req).is_denied());
    assert!(dont_ask_policy.evaluate(&outside_read).is_denied());
    assert!(dont_ask_snapshot.evaluate(&outside_read).is_denied());
    assert!(dont_ask_policy.evaluate(&plan_write).is_denied());
    assert!(dont_ask_snapshot.evaluate(&plan_write).is_denied());
    // In-workspace read is still allowed in dont-ask mode.
    assert_eq!(
        dont_ask_policy.evaluate(&in_ws_read),
        PermissionDecision::allow()
    );
    assert_eq!(
        dont_ask_snapshot.evaluate(&in_ws_read),
        PermissionDecision::allow()
    );
}

#[test]
fn plan_mode_state_with_config_dir_isolates_plan_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("isolated-cfg");
    let plan = PlanModeState::with_config_dir(&ws, "sess-iso", Some(&cfg));
    let expected = crate::config::workspace_layout_with_config_dir(&ws, &cfg)
        .state_dir()
        .join("plans");
    assert_eq!(plan.plan_dir(), expected.as_path());
    assert_eq!(plan.plan_path(), expected.join("sess-iso.md"));
    assert!(plan.plan_dir().starts_with(&cfg));
}

#[cfg(unix)]
#[test]
fn worktree_symlink_into_loom_dir_is_not_exempted() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg).unwrap();
    let state_dir = crate::config::workspace_layout_for(&ws, Some(&cfg))
        .state_dir()
        .to_path_buf();
    let wt_1 = state_dir.join("worktrees").join("child-1");
    std::fs::create_dir_all(wt_1.join(".loom").join("sub")).unwrap();
    std::fs::write(wt_1.join(".loom").join("config.toml"), "secret = true").unwrap();
    symlink(".loom/sub", wt_1.join("escape_dir")).unwrap();

    let escaped_raw = wt_1
        .join("escape_dir")
        .join("..")
        .join("config.toml")
        .to_string_lossy()
        .to_string();
    assert_eq!(
        resolve_child_worktree_id_with_config_dir(&ws, Some(&cfg), &escaped_raw),
        None
    );

    let hook: ChildWorktreeAccessHook = Arc::new(|id| ChildWorktreeAccess::Allowed {
        child_session_id: id.to_string(),
    });
    let protected = coding_protected_paths(Some(&cfg));
    let req = request("write", json!({"path": escaped_raw}), false);
    let base = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS))
        .with_workspace_root(ws.clone())
        .with_protected_paths(protected.clone())
        .evaluate(&req);
    let decision = evaluate_child_worktree_overlay(
        &ws,
        Some(&cfg),
        &hook,
        &PermissionMode::new(PermissionMode::BYPASS),
        &[],
        &protected,
        &req,
        base.clone(),
    );
    assert_eq!(
        decision, base,
        "symlink traversing .loom inside child worktree must not receive .loom exemption"
    );
}

#[cfg(unix)]
#[test]
fn worktree_symlink_into_running_sibling_worktree_stays_conflict_denied() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg).unwrap();
    let state_dir = crate::config::workspace_layout_for(&ws, Some(&cfg))
        .state_dir()
        .to_path_buf();
    let wt_1 = state_dir.join("worktrees").join("child-1");
    let wt_2 = state_dir.join("worktrees").join("child-2");
    std::fs::create_dir_all(&wt_1).unwrap();
    std::fs::create_dir_all(wt_2.join("sub")).unwrap();
    std::fs::create_dir_all(wt_2.join("src")).unwrap();
    symlink("../child-2/sub", wt_1.join("link")).unwrap();

    let raw_target = wt_1
        .join("link")
        .join("..")
        .join("src")
        .join("lib.rs")
        .to_string_lossy()
        .to_string();
    assert_eq!(
        resolve_child_worktree_id_with_config_dir(&ws, Some(&cfg), &raw_target),
        None
    );

    let hook: ChildWorktreeAccessHook = Arc::new(|id| {
        if id == "child-2" {
            ChildWorktreeAccess::ConflictRunning {
                child_session_id: "child-2".to_string(),
            }
        } else {
            ChildWorktreeAccess::Allowed {
                child_session_id: id.to_string(),
            }
        }
    });
    let protected = coding_protected_paths(Some(&cfg));
    let req = request("write", json!({"path": raw_target}), false);
    let expected = worktree_conflict_denial("child-2");
    let base = PermissionDecision::allow();
    assert_eq!(
        evaluate_child_worktree_overlay(
            &ws,
            Some(&cfg),
            &hook,
            &PermissionMode::new(PermissionMode::BYPASS),
            &[],
            &protected,
            &req,
            base,
        ),
        expected
    );

    let plan = PlanModeState::with_config_dir(&ws, "sess-wt-conflict", Some(&cfg));
    let policy = CodingPermissionPolicy::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS))
            .with_workspace_root(ws.clone())
            .with_protected_paths(protected.clone()),
        plan.clone(),
    )
    .with_child_worktree_hook(Arc::clone(&hook));
    assert_eq!(policy.evaluate(&req), expected);

    let snapshot = CodingPermissionSnapshot::new(
        PermissionMode::new(PermissionMode::BYPASS),
        Vec::new(),
        plan,
    )
    .with_workspace_root(ws)
    .with_protected_paths(protected)
    .with_child_worktree_hook(hook);
    assert_eq!(snapshot.evaluate(&req), expected);
}

#[cfg(unix)]
#[test]
fn plan_allows_write_path_rejects_unnormalized_symlinked_config_dir_and_workspace_escape() {
    use std::os::unix::fs::symlink;

    // Scenario A: symlinked config_dir with absolute path climbing above root via `..`.
    let dir_a = tempfile::tempdir().unwrap();
    let ws_a = dir_a.path().join("ws");
    let real_cfg_a = dir_a.path().join("real_cfg");
    let cfg_a = dir_a.path().join("cfg");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&real_cfg_a).unwrap();
    symlink(&real_cfg_a, &cfg_a).unwrap();
    let plan_a = PlanModeState::with_config_dir(&ws_a, "sess-a", Some(&cfg_a));
    std::fs::create_dir_all(plan_a.plan_dir()).unwrap();
    let rel_from_root = plan_a
        .plan_dir()
        .strip_prefix(plan_a.state_dir())
        .unwrap()
        .to_string_lossy()
        .to_string();
    let escaped_a_from_state = format!(
        "{}/../../../../../{}/{}/escaped.md",
        plan_a.state_dir().display(),
        cfg_a.to_string_lossy().trim_start_matches('/'),
        rel_from_root
    );
    let escaped_a_from_tmp = format!(
        "/tmp/x/../../../{}/{}/escaped.md",
        plan_a
            .plan_dir()
            .parent()
            .unwrap()
            .to_string_lossy()
            .trim_start_matches('/'),
        rel_from_root
    );
    assert!(!plan_a.allows_write_path(&escaped_a_from_state));
    assert!(!plan_a.set_plan_file_if_confined(&escaped_a_from_state));
    assert!(!plan_a.allows_write_path(&escaped_a_from_tmp));
    assert!(!plan_a.set_plan_file_if_confined(&escaped_a_from_tmp));

    // Scenario B: symlinked workspace with relative `../cfg/.../plans/escaped.md`.
    let dir_b = tempfile::tempdir().unwrap();
    let deep_real_ws = dir_b.path().join("deep").join("real_ws");
    let ws_b = dir_b.path().join("ws");
    let cfg_b = dir_b.path().join("cfg");
    std::fs::create_dir_all(&deep_real_ws).unwrap();
    std::fs::create_dir_all(&cfg_b).unwrap();
    symlink(&deep_real_ws, &ws_b).unwrap();
    let plan_b = PlanModeState::with_config_dir(&ws_b, "sess-b", Some(&cfg_b));
    std::fs::create_dir_all(plan_b.plan_dir()).unwrap();
    let plan_rel_from_cfg = plan_b
        .plan_dir()
        .strip_prefix(&cfg_b)
        .unwrap()
        .to_string_lossy()
        .to_string();
    let escaped_b = format!("../cfg/{plan_rel_from_cfg}/escaped.md");
    assert!(!plan_b.allows_write_path(&escaped_b));
    assert!(!plan_b.set_plan_file_if_confined(&escaped_b));
}
