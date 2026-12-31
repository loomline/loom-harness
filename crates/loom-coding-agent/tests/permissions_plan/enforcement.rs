use super::*;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[test]
fn config_permission_mode_parse_merge_default_and_invalid() {
    let default = Config::default();
    assert!(default.permission_mode.is_none());
    assert_eq!(
        resolved_permission_mode(&default).unwrap(),
        PermissionMode::new("default")
    );

    let parsed: Config = toml::from_str("permission_mode = \"default\"\n").unwrap();
    assert_eq!(parsed.permission_mode.as_deref(), Some("default"));
    let trimmed: Config = toml::from_str("permission_mode = \" accept-edits \"\n").unwrap();
    assert_eq!(
        resolved_permission_mode(&trimmed).unwrap(),
        PermissionMode::new("accept-edits")
    );
    for mode in PermissionMode::BUILTIN_MODES {
        let config = Config {
            permission_mode: Some(mode.to_string()),
            ..Config::default()
        };
        assert_eq!(
            resolved_permission_mode(&config).unwrap(),
            PermissionMode::new(mode)
        );
    }

    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "permission_mode = \"default\"\n").unwrap();
    std::fs::write(&project_path, "model = \"m\"\n").unwrap();
    let inherited = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(inherited.permission_mode.as_deref(), Some("default"));
    // Project config is repository-controlled and cannot override the user's
    // permission mode.
    std::fs::write(&project_path, "permission_mode = \"dont-ask\"\n").unwrap();
    let overridden = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(overridden.permission_mode.as_deref(), Some("default"));

    let invalid = Config {
        permission_mode: Some("bogus".to_string()),
        ..Config::default()
    };
    let error = resolved_permission_mode(&invalid).unwrap_err();
    assert!(error.kind == loom_core::ErrorKind::Config, "{error:?}");
    assert!(error.to_string().contains("unknown permission mode: bogus"));
}

#[tokio::test]
async fn session_rejects_invalid_permission_mode() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let error = match CodingSession::builder(&workspace)
        .config(config_with_mode("bogus"))
        .provider(provider)
        .build()
    {
        Ok(_) => panic!("invalid permission mode must be rejected"),
        Err(error) => error,
    };
    assert!(error.kind == loom_core::ErrorKind::Config, "{error:?}");
    assert!(error.to_string().contains("unknown permission mode: bogus"));
}

// ---------------------------------------------------------------------------
// Permission enforcement
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_mode_asks_for_bash_and_write_and_broker_allow_executes() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call(
            "call_bash",
            "bash",
            json!({"command": "touch bash-ran.txt"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider)
        .build()
        .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "{}", results[0].2);
    assert!(
        results[0].2.contains("wrote 5 bytes to notes.txt"),
        "{}",
        results[0].2
    );
    assert!(!results[1].1, "{}", results[1].2);
    assert!(workspace.join("bash-ran.txt").exists());

    let requests = broker.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tool_name, "write");
    assert_eq!(requests[1].tool_name, "bash");
    for request in &requests {
        assert_eq!(request.mode, PermissionMode::new("default"));
        assert!(!request.is_read_only);
    }
}

#[tokio::test]
async fn default_mode_broker_deny_returns_denied_tool_result() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider)
        .build()
        .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::deny("not allowed by broker"));
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("notes.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .2
            .contains("tool call denied: not allowed by broker"),
        "{}",
        results[0].2
    );
    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "write");
}

#[tokio::test]
async fn default_mode_without_broker_fails_closed_with_approval_required() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "touch nope.txt"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("notes.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    for (tool, is_error, text) in &results {
        assert!(*is_error, "{tool} unexpectedly executed: {text}");
        assert!(
            text.contains("tool call denied: approval required:"),
            "{text}"
        );
    }
    assert!(
        results[0].2.contains("tool `write` requires approval"),
        "{}",
        results[0].2
    );
    assert!(
        results[1].2.contains("tool `bash` requires approval"),
        "{}",
        results[1].2
    );
}

#[tokio::test]
async fn bypass_mode_allows_tools_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "echo hi-bypass"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("bypass"))
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(session.permission_mode(), &PermissionMode::new("bypass"));

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    for (tool, is_error, text) in &results {
        assert!(!*is_error, "{tool} failed: {text}");
    }
    assert!(results[1].2.contains("hi-bypass"), "{}", results[1].2);
}

#[tokio::test]
async fn accept_edits_allows_write_without_broker_but_asks_bash() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "touch nope.txt"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("accept-edits"))
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "write should be allowed: {}", results[0].2);
    assert!(results[1].1, "bash should require approval");
    assert!(
        results[1]
            .2
            .contains("tool call denied: approval required: tool `bash` requires approval"),
        "{}",
        results[1].2
    );
}

#[tokio::test]
async fn omitted_permission_mode_defaults_to_default_and_allows_workspace_read() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("hello.txt"), "hi there").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_read", "read", json!({"path": "hello.txt"})),
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "nope"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(session.permission_mode(), &PermissionMode::new("default"));

    assert_eq!(
        run_turn(&mut session, "read and write").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("notes.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "read should be allowed: {}", results[0].2);
    assert!(results[0].2.contains("hi there"), "{}", results[0].2);
    assert!(
        results[1].1,
        "write should prompt/fail-closed without broker"
    );
    assert!(
        results[1]
            .2
            .contains("tool call denied: approval required: tool `write` requires approval"),
        "{}",
        results[1].2
    );
}

#[tokio::test]
async fn dont_ask_denies_bash_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("dont-ask"))
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("marker.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .2
            .contains("tool call denied: tool `bash` requires approval (dont-ask mode)"),
        "{}",
        results[0].2
    );
}
