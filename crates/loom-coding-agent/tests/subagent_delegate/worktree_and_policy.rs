use super::*;

#[tokio::test]
async fn delegate_worktree_isolates_writes_and_reports_diff() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "subagent": "general-purpose", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(results[0].text.contains("wrote"), "{}", results[0].text);
    assert!(!workspace.join("new.txt").exists());

    let child_id = child_session_id(&results[0].text);
    let worktree_file = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id)
        .join("new.txt");
    assert!(worktree_file.exists(), "{}", worktree_file.display());
    assert_eq!(std::fs::read_to_string(&worktree_file).unwrap(), "hi");
    assert!(runtime_worktree_registered(&workspace, &child_id));

    // Diff capture and worktree deletion happen on permanent Kill.
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let diff = session
        .subagent_host()
        .take_kill_diff_summary(&child_id)
        .expect("kill diff summary");
    assert!(diff.contains("worktree:"), "{diff}");
    assert!(diff.contains("new.txt"), "{diff}");
    assert!(!worktree_file.exists());
}

fn runtime_worktree_registered(workspace: &Path, child_id: &str) -> bool {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout).contains(child_id)
}

#[tokio::test]
async fn delegate_worktree_handles_relative_workspace_path() {
    let cwd = std::env::current_dir().unwrap();
    let base = cwd.join("target");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("subagent-relative-")
        .tempdir_in(&base)
        .unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);

    let relative = workspace.strip_prefix(&cwd).unwrap().to_path_buf();
    assert!(relative.is_relative());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "subagent": "general-purpose", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&relative)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(results[0].text.contains("wrote"), "{}", results[0].text);
    let child_id = child_session_id(&results[0].text);
    let worktree_file = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id)
        .join("new.txt");
    assert!(worktree_file.exists(), "{}", worktree_file.display());
    assert_eq!(std::fs::read_to_string(&worktree_file).unwrap(), "hi");
    assert!(runtime_worktree_registered(&workspace, &child_id));
    let expected_worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    let expected_canonical = std::fs::canonicalize(&expected_worktree).unwrap();
    let registered = worktree_list_paths(&workspace);
    assert!(
        registered
            .iter()
            .any(|path| std::fs::canonicalize(path).ok() == Some(expected_canonical.clone())),
        "expected registered worktree {} in {registered:?}",
        expected_worktree.display()
    );
    let nested = workspace
        .join(&relative)
        .join(".loom")
        .join("worktrees")
        .join(&child_id);
    assert!(!nested.exists(), "nested worktree at {}", nested.display());
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let diff = session
        .subagent_host()
        .take_kill_diff_summary(&child_id)
        .expect("kill diff summary");
    assert!(diff.contains("new.txt"), "{diff}");
}

fn worktree_list_paths(workspace: &Path) -> Vec<std::path::PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree ").map(std::path::PathBuf::from))
        .collect()
}

#[tokio::test]
async fn delegate_worktree_reports_staging_failure_warning() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "lock", "subagent": "general-purpose", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_lock",
            "bash",
            json!({"command": r#"touch "$(git rev-parse --absolute-git-dir)/loom-diff-index.lock""#}),
        )]),
        assistant_text("locked"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(results[0].text.contains("locked"), "{}", results[0].text);
    let child_id = child_session_id(&results[0].text);
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let diff = session
        .subagent_host()
        .take_kill_diff_summary(&child_id)
        .expect("kill diff summary");
    assert!(diff.contains("warning: git add -A failed"), "{diff}");
}

#[tokio::test]
async fn delegate_child_prompt_respects_parent_session_workspace_trust() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(
        workspace.join("SYSTEM.md"),
        "Workspace system marker TRUSTED-SYSTEM-MARKER.\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("AGENTS.md"),
        "Workspace agents marker TRUSTED-AGENTS-MARKER.\n",
    )
    .unwrap();

    let script = || {
        Arc::new(ScriptedProvider::new(vec![
            assistant_calls(vec![(
                "call_delegate",
                "delegate",
                json!({"prompt": "child task", "subagent": "general-purpose"}),
            )]),
            assistant_text("child done"),
            assistant_text("parent done"),
        ]))
    };
    let trusted_provider = script();
    let untrusted_provider = script();
    let mut trusted_config = test_config();
    trusted_config.trust_project = true;
    let untrusted_config = test_config();
    assert!(!untrusted_config.trust_project);

    // Create the untrusted session first, then the trusted one so the
    // process-global trust record is overwritten with `true`; the untrusted
    // session must still produce an untrusted request and child prompt.
    let mut untrusted = CodingSession::builder(&workspace)
        .config(untrusted_config)
        .provider(untrusted_provider.clone())
        .build()
        .unwrap();
    let mut trusted = CodingSession::builder(&workspace)
        .config(trusted_config)
        .provider(trusted_provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut untrusted, "delegate").await,
        AgentEndReason::Completed
    );
    let untrusted_requests = untrusted_provider.requests();
    assert_eq!(untrusted_requests.len(), 3);
    let untrusted_parent = untrusted_requests[0].system.as_deref().unwrap_or_default();
    let untrusted_child = untrusted_requests[1].system.as_deref().unwrap_or_default();
    assert!(
        !untrusted_child.contains("TRUSTED-SYSTEM-MARKER"),
        "{untrusted_child}"
    );
    assert!(
        untrusted_child.contains("TRUSTED-AGENTS-MARKER"),
        "{untrusted_child}"
    );
    assert!(
        !untrusted_parent.contains("TRUSTED-SYSTEM-MARKER"),
        "{untrusted_parent}"
    );

    assert_eq!(
        run(&mut trusted, "delegate").await,
        AgentEndReason::Completed
    );
    let trusted_requests = trusted_provider.requests();
    assert_eq!(trusted_requests.len(), 3);
    let trusted_parent = trusted_requests[0].system.as_deref().unwrap_or_default();
    let trusted_child = trusted_requests[1].system.as_deref().unwrap_or_default();
    assert!(
        trusted_child.contains("TRUSTED-SYSTEM-MARKER"),
        "{trusted_child}"
    );
    assert!(
        trusted_child.contains("TRUSTED-AGENTS-MARKER"),
        "{trusted_child}"
    );
    assert!(
        trusted_parent.contains("TRUSTED-SYSTEM-MARKER"),
        "{trusted_parent}"
    );
}

fn child_tool_result_text(session: &CodingSession, child_id: &str) -> String {
    let child = session.store().load(child_id).unwrap();
    let projected = child.project().unwrap();
    projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(tool_result_text(content)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn delegate_child_keeps_parent_ask_rule_and_fails_closed_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "run shell", "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_bash",
            "bash",
            json!({"command": "touch blocked-by-ask.txt"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut config = test_config();
    // Under explicit bypass mode, the explicit ask rule must still stay ask
    // for the child instead of being widened by bypass.
    config.permission_mode = Some("bypass".to_string());
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "ask".to_string(),
        tool: "bash".to_string(),
        command: Some("touch *".to_string()),
        reason: Some("confirm shell".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate shell").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        results[0].text.contains("child done"),
        "{}",
        results[0].text
    );
    assert!(
        !workspace.join("blocked-by-ask.txt").exists(),
        "child executed a tool matching the parent ask rule without approval"
    );
    let child_id = child_session_id(&results[0].text);
    let child_results = child_tool_result_text(&session, &child_id);
    assert!(
        child_results.contains("has no granted approval broker: confirm shell"),
        "{child_results}"
    );
}

#[tokio::test]
async fn delegate_child_inherits_parent_plan_mode_restrictions() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![
            ("call_enter", "enter_plan_mode", json!({})),
            (
                "call_delegate",
                "delegate",
                json!({"prompt": "mutate", "subagent": "general-purpose"}),
            ),
        ]),
        assistant_calls(vec![
            (
                "call_write",
                "write",
                json!({"path": "notes.txt", "content": "nope"}),
            ),
            (
                "call_edit",
                "edit",
                json!({"path": "README.txt", "old_string": "seed", "new_string": "changed"}),
            ),
            ("call_bash", "bash", json!({"command": "touch marker.txt"})),
        ]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "enter plan and delegate").await,
        AgentEndReason::Completed
    );
    assert!(session.is_plan_mode(), "parent should be in plan mode");
    let results = projected_tool_results(&session);
    let delegate = results
        .iter()
        .find(|result| result.tool_name.as_deref() == Some("delegate"))
        .expect("delegate result");
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(delegate.text.contains("child done"), "{}", delegate.text);
    assert!(!workspace.join("notes.txt").exists());
    assert!(!workspace.join("marker.txt").exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join("README.txt")).unwrap(),
        "seed"
    );
    let child_id = child_session_id(&delegate.text);
    let child_results = child_tool_result_text(&session, &child_id);
    assert!(
        child_results.contains("plan mode is read-only")
            || child_results.contains("unknown tool: write"),
        "{child_results}"
    );
}

#[tokio::test]
async fn delegate_child_keeps_parent_deny_rule() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "run shell", "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_bash",
            "bash",
            json!({"command": "touch blocked-by-deny.txt"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut config = test_config();
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "deny".to_string(),
        tool: "bash".to_string(),
        command: Some("touch *".to_string()),
        reason: Some("no touch".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate shell").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        !workspace.join("blocked-by-deny.txt").exists(),
        "child executed a tool matching the parent deny rule"
    );
    let child_id = child_session_id(&results[0].text);
    let child_results = child_tool_result_text(&session, &child_id);
    assert!(
        child_results.contains("tool call denied: no touch"),
        "{child_results}"
    );
}
