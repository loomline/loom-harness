use super::*;

#[derive(Clone)]
struct SharedBuf(Rc<RefCell<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).unwrap()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn run_repl_lines(
    workspace: &Path,
    config: Config,
    provider: Arc<dyn ModelProvider>,
    lines: &[&str],
) -> (String, String) {
    let session = CodingSession::builder(workspace.to_path_buf())
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    let out = SharedBuf::new();
    let commands = stream::iter(
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>(),
    );
    run_repl_with_lines_mode(session, commands, out.clone(), false)
        .await
        .unwrap();
    (session_id, out.contents())
}

fn load_entries(workspace: &Path, session_id: &str) -> (loom_session::Session, Vec<SessionEntry>) {
    let loaded = FileSessionStore::new(sessions_dir(workspace))
        .load(session_id)
        .unwrap();
    let entries = loaded.entries.clone();
    (loaded, entries)
}

fn interaction_entries(
    entries: &[SessionEntry],
) -> (
    (usize, loom_core::PendingInteraction),
    (usize, InteractionResolution),
) {
    let (pending_index, pending) = entries
        .iter()
        .enumerate()
        .find_map(|(index, entry)| match &entry.kind {
            EntryKind::PendingInteraction { interaction } => Some((index, interaction.clone())),
            _ => None,
        })
        .expect("pending interaction entry");
    let (resolved_index, resolution) = entries
        .iter()
        .enumerate()
        .find_map(|(index, entry)| match &entry.kind {
            EntryKind::InteractionResolved {
                interaction_id,
                resolution,
            } if *interaction_id == pending.id => Some((index, resolution.clone())),
            _ => None,
        })
        .expect("resolved interaction entry");
    ((pending_index, pending), (resolved_index, resolution))
}

// ---------------------------------------------------------------------------
// Plan mode integration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn enter_plan_mode_restricts_tools_and_adds_plan_prompt() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call("call_bash", "bash", json!({"command": "echo nope"})),
        assistant_call(
            "call_write_outside",
            "write",
            json!({"path": "notes.txt", "content": "bad"}),
        ),
        assistant_call("call_write_plan", "write_plan", json!({"content": "draft"})),
        assistant_text("entered"),
        assistant_text("continued"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider.clone())
        .build()
        .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "plan the feature").await,
        AgentEndReason::Completed
    );
    assert!(session.is_plan_mode());
    assert!(!workspace.join("notes.txt").exists());
    let plan_path = session.plan_path().to_path_buf();
    assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), "draft");
    let results = tool_results(&session);
    assert_eq!(results.len(), 4);
    assert!(!results[0].1, "{}", results[0].2);
    assert!(
        results[0]
            .2
            .contains("plan mode enabled; write your plan to")
            && results[0].2.contains("then call exit_plan_mode"),
        "{}",
        results[0].2
    );
    assert!(results[1].1);
    assert!(
        results[1].2.contains(
            "plan mode is read-only; tool `bash` is unavailable until the plan is approved"
        ) || results[1].2.contains("unknown tool: bash"),
        "{}",
        results[1].2
    );
    assert!(results[2].1);
    assert!(
        results[2].2.contains(
            "plan mode is read-only; only files under the session plans directory may be modified"
        ) || results[2].2.contains("unknown tool: write"),
        "{}",
        results[2].2
    );
    assert!(!results[3].1, "{}", results[3].2);

    // Writing the plan file makes it visible in the next request's S3
    // `request_context` without mutating S0 or appending a new prompt snapshot.
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    std::fs::write(&plan_path, "# Planned\n- step one").unwrap();
    assert_eq!(
        session.plan_contents().as_deref(),
        Some("# Planned\n- step one")
    );

    assert_eq!(
        run_turn(&mut session, "continue").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 6);
    assert_plan_context(&requests[5], "# Planned\n- step one");
    let plan_msg = requests[5]
        .ephemeral_tail
        .iter()
        .find(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "coding_agent:plan")
        })
        .expect("plan context message in ephemeral_tail");
    let plan_text = plan_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan_text.contains(&plan_path.display().to_string()));
    assert!(
        plan_text.contains("Plan mode is active"),
        "active plan mode constraint must be present: {plan_text}"
    );

    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    let ids: Vec<&str> = snapshot.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["role", "workspace", "guidelines"]);
    assert!(!snapshot.prompt.contains("# Planned\n- step one"));
}

#[tokio::test]
async fn exit_plan_mode_asks_broker_and_writes_plan() {
    let (_dir, workspace) = make_workspace();
    let plan_text = "# Final\n1. ship";
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call("call_exit", "exit_plan_mode", json!({"plan": plan_text})),
        assistant_text("submitted"),
        assistant_text("next turn"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider.clone())
        .build()
        .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "finish plan").await,
        AgentEndReason::Completed
    );

    assert!(!session.is_plan_mode());
    assert_eq!(session.plan_contents().as_deref(), Some(plan_text));
    let plan_path = session.plan_path().to_path_buf();
    assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), plan_text);

    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "exit_plan_mode");
    assert_eq!(requests[0].call_id, "call_exit");
    assert_eq!(requests[0].arguments, json!({"plan": plan_text}));
    assert_eq!(requests[0].mode, PermissionMode::new("default"));

    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[1].1, "{}", results[1].2);
    assert!(
        results[1].2.contains(&format!(
            "plan saved to {}; plan mode disabled",
            plan_path.display()
        )),
        "{}",
        results[1].2
    );

    assert_eq!(
        run_turn(&mut session, "next").await,
        AgentEndReason::Completed
    );
    let modeled = provider.requests();
    assert_eq!(modeled.len(), 4);
    assert!(
        !modeled[3].all_messages().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "coding_agent:plan")
        }),
        "plan context must not be injected after exiting plan mode"
    );
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert!(!snapshot.prompt.contains(plan_text));
}

#[tokio::test]
async fn plan_persists_across_compaction_and_resume() {
    let (_dir, workspace) = make_workspace();
    let plan_text = "# Persisted\nbody";
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call("call_exit", "exit_plan_mode", json!({"plan": plan_text})),
        assistant_text("done"),
        assistant_text("summary text"),
        assistant_text("after compact"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    // Two older turns give forced compaction something to summarize while the
    // newest keep-turns window stays intact.
    assert_eq!(
        run_turn(&mut session, "first").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_turn(&mut session, "second").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_turn(&mut session, "do plan").await,
        AgentEndReason::Completed
    );
    assert_eq!(session.plan_contents().as_deref(), Some(plan_text));
    assert!(!session.is_plan_mode());

    let compacted = session.compact(true).await.unwrap();
    assert!(
        compacted.is_some(),
        "forced compaction should produce an entry"
    );
    assert_eq!(session.plan_contents().as_deref(), Some(plan_text));
    assert!(!session.is_plan_mode());

    assert_eq!(
        run_turn(&mut session, "after compact").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 7);
    assert!(
        !requests[6].all_messages().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "coding_agent:plan")
        }),
        "inactive plan must not be injected after compaction"
    );
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert!(
        !snapshot.sections.iter().any(|section| section.id == "plan"),
        "plan must stay out of S0 snapshot after compaction"
    );

    let session_id = session.session_id().to_string();
    drop(session);
    let resumed_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("resumed")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(resumed_provider.clone())
        .resume(&session_id)
        .build()
        .unwrap();
    assert!(!resumed.is_plan_mode());
    assert_eq!(resumed.plan_contents().as_deref(), Some(plan_text));

    assert_eq!(
        run_turn(&mut resumed, "resume").await,
        AgentEndReason::Completed
    );
    let resumed_requests = resumed_provider.requests();
    assert_eq!(resumed_requests.len(), 1);
    assert!(
        !resumed_requests[0].all_messages().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "coding_agent:plan")
        }),
        "inactive plan must not be injected after resume"
    );
    let resumed_loaded = resumed.load_session().unwrap();
    let resumed_snapshot = latest_prompt_snapshot(&resumed_loaded).unwrap().unwrap();
    assert!(
        !resumed_snapshot
            .sections
            .iter()
            .any(|section| section.id == "plan")
    );
}

// ---------------------------------------------------------------------------
// REPL slash commands and approval flow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn repl_mode_and_plan_commands() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_text("entered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    let CommandAction::Output(mode_out) = handle_command(&mut session, "/mode").await.unwrap()
    else {
        panic!("expected command output");
    };
    assert!(
        mode_out.starts_with("permission mode: default\n"),
        "{mode_out}"
    );
    let invalid_mode = handle_command(&mut session, "/mode bogus")
        .await
        .unwrap_err();
    assert!(
        invalid_mode
            .to_string()
            .contains("unknown permission mode: bogus"),
        "{invalid_mode}"
    );
    assert_eq!(session.permission_mode(), &PermissionMode::new("default"));
    let CommandAction::Output(mode_set_out) = handle_command(&mut session, "/mode accept-edits")
        .await
        .unwrap()
    else {
        panic!("expected command output");
    };
    assert!(
        mode_set_out.starts_with("permission mode set to accept-edits\n"),
        "{mode_set_out}"
    );
    assert_eq!(
        session.permission_mode(),
        &PermissionMode::new("accept-edits")
    );
    let CommandAction::Output(mode_after_out) =
        handle_command(&mut session, "/mode").await.unwrap()
    else {
        panic!("expected command output");
    };
    assert!(
        mode_after_out.starts_with("permission mode: accept-edits\n"),
        "{mode_after_out}"
    );

    let plan_path = session.plan_path().display().to_string();
    assert_eq!(
        handle_command(&mut session, "/plan").await.unwrap(),
        CommandAction::Output(format!("plan mode: inactive\nno plan yet ({plan_path})"))
    );

    assert_eq!(
        run_turn(&mut session, "plan it").await,
        AgentEndReason::Completed
    );
    assert!(session.is_plan_mode());
    let CommandAction::Output(mode_plan_out) = handle_command(&mut session, "/mode").await.unwrap()
    else {
        panic!("expected command output");
    };
    assert!(
        mode_plan_out.starts_with("permission mode: accept-edits (plan mode active)\n"),
        "{mode_plan_out}"
    );

    let session_plan_path = session.plan_path().to_path_buf();
    std::fs::create_dir_all(session_plan_path.parent().unwrap()).unwrap();
    std::fs::write(&session_plan_path, "# My plan\n- step").unwrap();
    assert_eq!(
        handle_command(&mut session, "/plan").await.unwrap(),
        CommandAction::Output(format!(
            "plan mode: active\nplan ({plan_path}):\n# My plan\n- step"
        ))
    );

    let usage_text = usage();
    for needle in [
        "/mode [default|auto|turbo|request-review|dont-ask]",
        "/plan",
        "/thinking [level]",
        "/cost",
        "/ext",
        "/skills",
    ] {
        assert!(
            usage_text.contains(needle),
            "usage missing `{needle}`: {usage_text}"
        );
    }
    assert_eq!(
        handle_command(&mut session, "/bogus").await.unwrap(),
        CommandAction::Output(
            "unknown command: /bogus; commands: /model /new /sessions /rename /fork /tree /compact /continue /mode /thinking /attach /cost /plan /tasks /agents /board /artifacts /mcp /init /ext /extensions /reload-extensions /reload-resources /skills /setup /trust /quit; prompt templates are also available as /<name> [args]"
                .to_string()
        )
    );
}

#[tokio::test]
async fn repl_approval_allow_persists_pending_and_resolved_entries() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let (session_id, output) = run_repl_lines(
        &workspace,
        config_with_mode("default"),
        provider,
        &["run bash", "y", "/quit"],
    )
    .await;

    assert!(
        output.contains("approve tool bash {\"command\":\"touch marker.txt\"}? [y/N/a]"),
        "missing approval prompt:\n{output}"
    );
    assert!(
        output.contains("(approved)"),
        "missing approval confirmation:\n{output}"
    );
    assert!(
        workspace.join("marker.txt").exists(),
        "bash output missing:\n{output}"
    );

    let (loaded, entries) = load_entries(&workspace, &session_id);
    let ((pending_index, pending), (resolved_index, resolution)) = interaction_entries(&entries);
    assert!(pending_index < resolved_index);
    match &pending.kind {
        InteractionKind::ToolApproval {
            call_id,
            tool_name,
            arguments,
            ..
        } => {
            assert_eq!(call_id, "call_bash");
            assert_eq!(tool_name, "bash");
            assert_eq!(arguments, &json!({"command": "touch marker.txt"}));
        }
        other => panic!("unexpected interaction kind: {other:?}"),
    }
    assert_eq!(resolution, InteractionResolution::approved());
    assert!(
        loom_session::pending_interactions(&loaded)
            .unwrap()
            .is_empty()
    );
    let results = results_from_messages(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].2);
}

#[tokio::test]
async fn repl_approval_deny_resolves_interaction_and_blocks_tool() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let (session_id, output) = run_repl_lines(
        &workspace,
        config_with_mode("default"),
        provider,
        &["run bash", "n", "/quit"],
    )
    .await;

    assert!(
        output.contains("approve tool bash {\"command\":\"touch marker.txt\"}? [y/N/a]"),
        "missing approval prompt:\n{output}"
    );
    assert!(
        output.contains("(denied)"),
        "missing denial confirmation:\n{output}"
    );
    assert!(!workspace.join("marker.txt").exists());

    let (loaded, entries) = load_entries(&workspace, &session_id);
    let ((_, _), (_, resolution)) = interaction_entries(&entries);
    assert_eq!(
        resolution,
        InteractionResolution::denied(Some("denied by user".to_string()))
    );
    assert!(
        loom_session::pending_interactions(&loaded)
            .unwrap()
            .is_empty()
    );
    let results = results_from_messages(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0].2.contains("tool call denied: denied by user"),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn repl_approval_eof_denies_with_no_input_available() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let (session_id, output) = run_repl_lines(
        &workspace,
        config_with_mode("default"),
        provider,
        &["run bash"],
    )
    .await;

    assert!(
        output.contains("approve tool bash {\"command\":\"touch marker.txt\"}? [y/N/a]"),
        "missing approval prompt:\n{output}"
    );

    let (loaded, entries) = load_entries(&workspace, &session_id);
    let ((_, _), (_, resolution)) = interaction_entries(&entries);
    assert_eq!(
        resolution,
        InteractionResolution::denied(Some("no input available for approval".to_string()))
    );
    assert!(
        loom_session::pending_interactions(&loaded)
            .unwrap()
            .is_empty()
    );
    let results = results_from_messages(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .2
            .contains("tool call denied: no input available for approval"),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn session_options_with_config_dir_isolates_plan_file_location() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("custom-cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call(
            "call_write_plan",
            "write_plan",
            json!({"content": "isolated"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider)
        .options(loom_coding_agent::session::SessionOptions::new().with_config_dir(&config_dir))
        .build()
        .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    let expected_dir =
        loom_coding_agent::config::workspace_layout_with_config_dir(&workspace, &config_dir)
            .state_dir()
            .join("plans");
    assert!(
        session.plan_path().starts_with(&expected_dir),
        "expected plan path under {}, got {}",
        expected_dir.display(),
        session.plan_path().display()
    );
    assert!(session.plan_path().starts_with(&config_dir));

    assert_eq!(
        run_turn(&mut session, "write plan").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        std::fs::read_to_string(session.plan_path()).unwrap(),
        "isolated"
    );
}
