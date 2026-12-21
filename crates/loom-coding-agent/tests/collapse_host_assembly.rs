mod host_assembly_support;

use std::sync::Arc;

use host_assembly_support::*;
use loom_app_server::ApprovalRecorder;
use loom_coding_agent::CodingSession;
use loom_coding_agent::config;
use loom_coding_agent::host::{
    CodingHostAssembly, CodingHostOptions, CodingHostSession, CodingHostState, CodingPlanState,
    validate_runtime_subagent_config,
};
use loom_coding_agent::permission::PlanModeState;
use loom_core::{
    AgentEndReason, ContentBlock, PendingInteraction, PermissionDecision, PermissionMode,
    PermissionRequest, ToolAnnotations, ToolOrigin,
};
use loom_policy::PermissionRule;
use loom_runtime::McpConfig;
use loom_runtime::session::SessionPlanState;
use loom_session::{EntryKind, SubagentNotificationKind};
use loom_testing::ScriptedProvider;
use serde_json::json;

#[tokio::test]
async fn assembled_session_runs_coding_turn_with_builtin_tools_and_prompt_snapshot() {
    let fixture = Fixture::new();
    std::fs::write(fixture.workspace.join("note.txt"), "hello from note\n").unwrap();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-1", "read", json!({"path": "note.txt"})),
        assistant_text("done"),
    ]));
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        provider.clone(),
        fixture.options(),
    )
    .unwrap();

    let tool_names: Vec<String> = host
        .session()
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for expected in [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
        "ask_user",
        "delegate",
        "send_message",
        "stop_subagent",
    ] {
        assert!(
            tool_names.iter().any(|name| name == expected),
            "missing coding builtin tool `{expected}` in {tool_names:?}"
        );
    }
    assert_eq!(
        host.session().tool_origins().get("read"),
        Some(&ToolOrigin::Builtin)
    );
    let active_names: Vec<String> = host
        .session()
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(
        active_names.iter().any(|name| name == "read"),
        "{active_names:?}"
    );

    let prompt_ids: Vec<String> = host
        .session()
        .system_prompt()
        .sections
        .iter()
        .map(|section| section.id.clone())
        .collect();
    for expected in ["role", "workspace", "tools", "guidelines"] {
        assert!(
            prompt_ids.iter().any(|id| id == expected),
            "missing prompt section `{expected}` in {prompt_ids:?}"
        );
    }
    let rendered = host.session().system_prompt().render();
    assert!(rendered.contains("You are loom, a coding agent"));
    assert!(rendered.contains("Read a file and return its contents"));

    let mut events = Vec::new();
    let reason = host
        .session_mut()
        .run_turn(
            "read the note",
            loom_core::CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 2);
    let first_request = &provider.requests()[0];
    assert!(
        first_request
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("You are loom, a coding agent")
    );
    assert!(
        first_request.tools.iter().any(|tool| tool.name == "read"),
        "{:?}",
        first_request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );

    let results = tool_results(&host);
    let read = results
        .iter()
        .find(|(call_id, _, _)| call_id == "call-1")
        .expect("read tool result");
    assert!(!read.1, "{read:?}");
    assert!(read.2.contains("hello from note"), "{read:?}");

    let snapshot = host
        .session()
        .latest_prompt_snapshot()
        .unwrap()
        .expect("prompt snapshot");
    assert!(snapshot.prompt.contains("You are loom, a coding agent"));
    let snapshot_ids: Vec<String> = snapshot
        .sections
        .iter()
        .map(|section| section.id.clone())
        .collect();
    for expected in ["role", "workspace", "tools", "guidelines"] {
        assert!(
            snapshot_ids.iter().any(|id| id == expected),
            "snapshot missing section `{expected}` in {snapshot_ids:?}"
        );
    }
    assert!(snapshot.tools.iter().any(|name| name == "read"));
    let session = host.session().load_session().unwrap();
    let snapshot_entries = session
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::PromptSnapshot { .. }))
        .count();
    assert!(snapshot_entries >= 1, "{snapshot_entries}");
}

#[test]
fn prepared_parts_expose_coding_runtime_configuration_and_mcp_paths() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let parts = CodingHostAssembly::new(
        &fixture.workspace,
        config.clone(),
        resolved,
        Some(provider),
        fixture.options(),
    )
    .prepare()
    .unwrap();

    assert_eq!(parts.paths.workspace(), fixture.workspace.as_path());
    assert_eq!(parts.paths.state_dir_name, ".loom");
    assert_eq!(
        parts.paths.config_dir.as_deref(),
        Some(fixture.config_dir.as_path())
    );
    assert_eq!(parts.runtime_config.model.as_deref(), Some("test-model"));
    assert_eq!(
        parts.hooks.default_permission_mode.as_deref(),
        Some("bypass")
    );
    assert!(parts.hooks.prompt_assembler.is_some());
    assert!(parts.hooks.compaction_handler.is_some());
    assert!(parts.hooks.plan_state.is_some());
    assert!(parts.hooks.background_input_hook.is_some());
    assert!(parts.hooks.model_config_validator.is_some());
    assert!(parts.hooks.extension_load_policy.is_some());
    assert!(!parts.hooks.rebuild_hooks.is_empty());
    assert!(parts.hooks.shutdown_hook.is_some());
    for command in ["init", "mode", "plan", "ext"] {
        assert!(
            parts.hooks.command_handlers.contains_key(command),
            "missing command handler `{command}`"
        );
    }
    let group_names: Vec<String> = parts
        .hooks
        .tool_groups
        .iter()
        .map(|group| group.name.clone())
        .collect();
    for group in ["files", "search", "shell", "planning"] {
        assert!(
            group_names.iter().any(|name| name == group),
            "{group_names:?}"
        );
    }
    assert!(parts.hooks.hooks.len() >= 2);

    let session_slot = parts.options.user_input_slot.clone().expect("input slot");
    assert!(Arc::ptr_eq(&session_slot, &parts.state.user_input_slot()));
    assert!(!parts.options.extensions_disabled);
    assert_eq!(
        parts
            .options
            .extension_features
            .iter()
            .any(|feature| feature == "scripting"),
        cfg!(feature = "scripting")
    );
    assert_eq!(
        parts.options.package_validator.is_some(),
        cfg!(feature = "scripting")
    );
    assert!(parts.options.session_store.is_some());
    assert!(parts.options.mcp_oauth_store.is_some());
    let mcp = parts.options.mcp_config.clone().expect("mcp config");
    let McpConfig::Paths {
        user_config_path,
        project_config_path,
        project_trusted,
    } = mcp
    else {
        panic!("expected MCP path config");
    };
    assert_eq!(
        user_config_path,
        Some(loom_coding_agent::mcp::user_mcp_config_path(
            &fixture.config_dir
        ))
    );
    assert_eq!(
        project_config_path,
        Some(loom_coding_agent::mcp::project_mcp_config_path(
            &fixture.workspace
        ))
    );
    assert_eq!(project_trusted, config.trust_project);

    let host = parts.start().unwrap();
    assert!(host.session().services().mcp_config().is_some());
    assert!(host.session().mcp_statuses().is_empty());
    assert_eq!(host.session().permission_mode().as_str(), "bypass");
    assert!(!host.session().services().extensions_disabled());
}

#[test]
fn host_wide_extension_disable_sets_runtime_disable_and_skips_factory() {
    let fixture = Fixture::new();
    let mut config = test_config();
    config.extensions_enabled = Some(false);
    let resolved = fixture.resolved(&config);
    let factory = Arc::new(RecordingFactory::new());
    let options = fixture
        .options()
        .with_extension_host_factory(factory.clone());
    let parts = CodingHostAssembly::new(
        &fixture.workspace,
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        CodingHostOptions::from_session(options),
    )
    .prepare()
    .unwrap();
    assert!(parts.options.extensions_disabled);
    assert!(parts.options.extension_host.is_none());
    assert!(!parts.state.bundled_goal());
    let host = parts.start().unwrap();
    assert!(host.session().services().extensions_disabled());
    assert!(host.session().extension_host().is_none());
    assert!(factory.captured().is_empty());
}

#[test]
fn plan_adapter_matches_coding_plan_state_rules_and_paths() {
    let fixture = Fixture::new();
    let workspace = fixture.workspace.clone();
    let plan = PlanModeState::new(&workspace, "sess1");
    assert_eq!(plan.plan_dir(), workspace.join(".loom/plans"));
    assert_eq!(plan.plan_path(), workspace.join(".loom/plans/sess1.md"));
    let adapter = CodingPlanState::new(plan.clone());

    let write_outside = request(
        "write",
        json!({"path": "notes.txt"}),
        false,
        ToolAnnotations::default().with_file_edit_hint(true),
    );
    let write_plan = request(
        "write",
        json!({"path": ".loom/plans/sess1.md"}),
        false,
        ToolAnnotations::default().with_file_edit_hint(true),
    );
    let write_missing_path = request(
        "write",
        json!({}),
        false,
        ToolAnnotations::default().with_file_edit_hint(true),
    );
    let exit = request(
        "exit_plan_mode",
        json!({"plan": "plan"}),
        false,
        ToolAnnotations::default().with_file_edit_hint(true),
    );
    let read = request(
        "read",
        json!({"path": "notes.txt"}),
        true,
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        },
    );
    let bash = request(
        "bash",
        json!({"command": "echo hi"}),
        false,
        ToolAnnotations::default().with_shell_command_arg("command"),
    );

    assert!(!<CodingPlanState as SessionPlanState>::is_active(&adapter));
    assert_eq!(
        <CodingPlanState as SessionPlanState>::overlay(
            &adapter,
            &write_outside,
            PermissionDecision::allow(),
            false
        ),
        PermissionDecision::allow()
    );

    <CodingPlanState as SessionPlanState>::set_active(&adapter, true).unwrap();
    assert!(<CodingPlanState as SessionPlanState>::is_active(&adapter));
    assert_eq!(
        <CodingPlanState as SessionPlanState>::contents(&adapter),
        None
    );

    assert_eq!(
        <CodingPlanState as SessionPlanState>::overlay(
            &adapter,
            &exit,
            PermissionDecision::allow(),
            false
        ),
        PermissionDecision::ask("approve plan before leaving plan mode")
    );
    assert_eq!(
        <CodingPlanState as SessionPlanState>::overlay(
            &adapter,
            &read,
            PermissionDecision::allow(),
            false
        ),
        PermissionDecision::allow()
    );
    assert_eq!(
        <CodingPlanState as SessionPlanState>::overlay(
            &adapter,
            &write_plan,
            PermissionDecision::allow(),
            false
        ),
        PermissionDecision::allow()
    );
    let denied_outside = <CodingPlanState as SessionPlanState>::overlay(
        &adapter,
        &write_outside,
        PermissionDecision::allow(),
        false,
    );
    assert!(matches!(denied_outside, PermissionDecision::Deny { .. }));
    let denied_missing = <CodingPlanState as SessionPlanState>::overlay(
        &adapter,
        &write_missing_path,
        PermissionDecision::allow(),
        false,
    );
    assert!(matches!(denied_missing, PermissionDecision::Deny { .. }));
    let denied_bash = <CodingPlanState as SessionPlanState>::overlay(
        &adapter,
        &bash,
        PermissionDecision::allow(),
        false,
    );
    assert!(matches!(denied_bash, PermissionDecision::Deny { .. }));

    // Explicit deny/ask rules keep precedence over plan mode; an explicit
    // allow rule does not bypass the plan restriction.
    let explicit_deny = PermissionDecision::deny("blocked");
    assert_eq!(
        <CodingPlanState as SessionPlanState>::overlay(
            &adapter,
            &bash,
            explicit_deny.clone(),
            true
        ),
        explicit_deny
    );
    let explicit_ask = PermissionDecision::ask("confirm");
    assert_eq!(
        <CodingPlanState as SessionPlanState>::overlay(&adapter, &read, explicit_ask.clone(), true),
        explicit_ask
    );
    assert!(matches!(
        <CodingPlanState as SessionPlanState>::overlay(
            &adapter,
            &write_outside,
            PermissionDecision::allow(),
            true
        ),
        PermissionDecision::Deny { .. }
    ));

    <CodingPlanState as SessionPlanState>::set_active(&adapter, false).unwrap();
    assert!(!<CodingPlanState as SessionPlanState>::is_active(&adapter));
}

#[tokio::test]
async fn plan_mode_translates_to_state_path_and_denies_mutating_tools() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call(
            "call-plan",
            "write",
            json!({"path": "notes.txt", "content": "x"}),
        ),
        assistant_text("done"),
    ]));
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        provider,
        fixture.options(),
    )
    .unwrap();
    let session_id = host.session().session_id().to_string();
    assert_eq!(
        host.state().plan().plan_path(),
        fixture
            .workspace
            .join(format!(".loom/plans/{session_id}.md"))
    );
    host.session_mut().set_plan_mode(true).unwrap();
    assert!(host.session().is_plan_mode());
    assert!(host.state().plan().is_active());
    assert_eq!(
        host.session().plan_contents(),
        host.state().plan().plan_contents()
    );

    host.run_turn(
        "write notes",
        loom_core::CancellationToken::new(),
        &mut |_| {},
    )
    .await
    .unwrap();
    let results = tool_results(&host);
    let write = results
        .iter()
        .find(|(call_id, _, _)| call_id == "call-plan")
        .expect("write result");
    assert!(
        write.1,
        "plan mode must deny writes outside the plan dir: {write:?}"
    );
    assert!(write.2.contains("plan mode is read-only"), "{write:?}");
    assert!(!fixture.workspace.join("notes.txt").exists());
    host.session_mut().set_plan_mode(false).unwrap();
    assert!(!host.session().is_plan_mode());
}

#[tokio::test]
async fn permission_default_bypass_rules_and_approvals_apply_through_runtime() {
    let fixture = Fixture::new();
    let config = test_config();
    assert!(config.permission_mode.is_none());
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-read", "read", json!({"path": "note.txt"})),
        assistant_text("done"),
    ]));
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        provider,
        fixture.options(),
    )
    .unwrap();
    assert_eq!(host.session().permission_mode().as_str(), "bypass");

    let bash_rule = PermissionRule::new("bash", PermissionDecision::deny("no bash"));
    assert!(
        host.session_mut()
            .add_permission_rule(bash_rule.clone())
            .unwrap()
    );
    assert!(
        !host
            .session_mut()
            .add_permission_rule(bash_rule.clone())
            .unwrap()
    );
    assert!(host.session().permission_rules().contains(&bash_rule));

    let read_rule = PermissionRule::new("read", PermissionDecision::deny("blocked read"));
    host.add_permission_rule(read_rule.clone()).unwrap();
    assert!(host.session().permission_rules().contains(&read_rule));
    let written = std::fs::read_to_string(host.state().user_config_path()).unwrap();
    assert!(written.contains("blocked read"), "{written}");

    host.run_turn("read", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let results = tool_results(&host);
    let read = results
        .iter()
        .find(|(call_id, _, _)| call_id == "call-read")
        .expect("read result");
    assert!(read.1, "{read:?}");
    assert!(read.2.contains("blocked read"), "{read:?}");

    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-2",
        "write",
        json!({"path": "src/a.rs"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    let recorder: Arc<dyn ApprovalRecorder> = host.approval_recorder();
    let remembered = recorder.remember_tool_approval(&interaction).unwrap();
    let approval_request = PermissionRequest::new(
        "call-2",
        "write",
        json!({"path": "src/a.rs"}),
        PermissionMode::new("default"),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    assert!(remembered.matches(&approval_request));
    // Repeating the approval before the queue is drained must not duplicate the
    // persisted or queued rule.
    recorder.remember_tool_approval(&interaction).unwrap();
    assert_eq!(
        host.state().pending_approval_rules().lock().unwrap().len(),
        1
    );
    let written = std::fs::read_to_string(host.state().user_config_path()).unwrap();
    assert_eq!(written.matches("src/a.rs").count(), 1, "{written}");
    assert_eq!(host.apply_pending_approval_rules().unwrap(), 1);
    assert_eq!(host.apply_pending_approval_rules().unwrap(), 0);
    let expected_rule =
        PermissionRule::new("write", PermissionDecision::allow()).with_path("src/a.rs");
    assert!(host.session().permission_rules().contains(&expected_rule));
    let count = host
        .session()
        .permission_rules()
        .iter()
        .filter(|rule| **rule == expected_rule)
        .count();
    assert_eq!(count, 1);
}

#[test]
fn model_config_validator_rejects_unknown_subagent_model() {
    let fixture = Fixture::new();
    let mut config = test_config();
    config.subagents.insert(
        "reviewer".to_string(),
        loom_coding_agent::config::SubagentDefinitionConfig {
            description: "review".to_string(),
            model: Some("missing-model".to_string()),
            ..Default::default()
        },
    );
    let runtime_config = config.runtime_config();
    let catalog = config::build_catalog(&config);
    let resolved = config::resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    let error = validate_runtime_subagent_config(&runtime_config, &catalog, &resolved).unwrap_err();
    assert!(error.message.contains("missing-model"), "{error}");
    let _ = fixture.dir;
}

#[tokio::test]
async fn subagent_background_rebuild_and_shutdown_hooks_are_registered_and_active() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        provider,
        fixture.options(),
    )
    .unwrap();
    let state: CodingHostState = host.state().clone();
    let session_id = host.session().session_id().to_string();

    state
        .notifications()
        .deliver(
            &session_id,
            SubagentNotificationKind::Completed,
            "child-1",
            None,
            "child finished",
        )
        .unwrap();
    assert_eq!(state.notifications().pending_wake_count(), 1);
    assert_eq!(host.session().background_work_summary().queued, 1);
    let wakes = host.session().take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    let text = wakes[0]
        .input
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(text.contains("child finished"), "{text}");
    assert_eq!(host.session().background_work_summary().queued, 0);

    state
        .notifications()
        .deliver(
            &session_id,
            SubagentNotificationKind::Completed,
            "child-2",
            None,
            "again",
        )
        .unwrap();
    assert_eq!(state.notifications().consecutive_wake_turns(), 2);
    host.run_turn("hello", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(state.notifications().pending_wake_count(), 0);
    assert_eq!(state.notifications().consecutive_wake_turns(), 0);

    host.session_mut().set_plan_mode(true).unwrap();
    let context = state.subagent().snapshot().expect("subagent context");
    assert_eq!(context.session_id, session_id);
    assert!(context.permission_snapshot.is_plan_mode());
    assert!(context.extension_definitions.is_empty());
    assert!(context.provider_resolver.is_some());

    assert!(!host.session().extension_runtime().is_shutdown());
    host.session_mut().shutdown();
    assert!(host.session().extension_runtime().is_shutdown());
    host.session_mut().shutdown();
    assert!(host.session().extension_runtime().is_shutdown());
}

#[test]
fn custom_extension_host_factory_receives_expected_options() {
    let fixture = Fixture::new();
    let mut config = test_config();
    config.extensions.insert(
        "fake".to_string(),
        json!({"enabled": true, "level": "debug"}),
    );
    let resolved = fixture.resolved(&config);
    let factory = Arc::new(RecordingFactory::new());
    let options = fixture
        .options()
        .with_extension_host_factory(factory.clone());
    let host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(Vec::new())),
        options,
    )
    .unwrap();

    let captured = factory.captured();
    assert_eq!(captured.len(), 1);
    let request = &captured[0];
    assert_eq!(request.session_id, host.session().session_id());
    assert_eq!(
        request.extension_configs.get("fake"),
        Some(&json!({"enabled": true, "level": "debug"}))
    );
    assert!(
        !request
            .package_dirs
            .iter()
            .any(|dir| dir.starts_with(fixture.config_dir.join("bundled"))),
        "custom host must not receive bundled goal package dirs: {:?}",
        request.package_dirs
    );
    for token in [
        "tool:read",
        "tool:write",
        "tool:ask_user",
        "tool:tool_search",
        "mode:bypass",
        "mode:plan",
    ] {
        assert!(
            request.capabilities.supports(token),
            "host capabilities missing `{token}`: {:?}",
            request.capabilities.tokens()
        );
    }
    assert_eq!(
        request.capabilities.supports("feature:scripting"),
        cfg!(feature = "scripting")
    );
    assert!(request.has_entry_sink);
    assert!(request.has_ui_broker);
    assert!(request.has_input_sink);
    assert!(request.has_model_job_sink);
    assert!(request.has_nested_executor);
    assert!(request.has_ui_descriptor_sink);
    assert!(request.has_session_control_sink);
    assert!(request.has_bus_sink);
    assert!(request.has_cache_sink);
    assert!(host.session().extension_host().is_some());
}

#[cfg(feature = "scripting")]
#[test]
fn default_extension_host_loads_and_host_wide_disable_skips_bundled_goal() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config.clone(),
        resolved.clone(),
        Arc::new(ScriptedProvider::new(Vec::new())),
        fixture.options(),
    )
    .unwrap();
    assert!(host.session().extension_host().is_some());
    assert!(host.state().bundled_goal());
    assert!(
        fixture
            .config_dir
            .join("bundled")
            .join("loom-goal")
            .join("0.1.0")
            .exists()
    );

    let disabled_fixture = Fixture::new();
    let mut disabled = config;
    disabled.extensions_enabled = Some(false);
    let options = disabled_fixture.options();
    assert!(matches!(
        options.extension_host,
        loom_coding_agent::session::ExtensionHostOption::Default
    ));
    let host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &disabled_fixture.workspace,
        disabled,
        resolved,
        Arc::new(ScriptedProvider::new(Vec::new())),
        options,
    )
    .unwrap();
    assert!(host.session().extension_host().is_none());
    assert!(!host.state().bundled_goal());
    assert!(!disabled_fixture.config_dir.join("bundled").exists());
}

#[test]
fn coding_session_builder_and_host_assembly_share_resolved_inputs() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let coding = CodingSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config.clone(),
        fixture.resolved(&config),
        Arc::new(ScriptedProvider::new(Vec::new())),
        fixture.options(),
    )
    .unwrap();
    let host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(Vec::new())),
        fixture.options(),
    )
    .unwrap();
    let coding_tools: Vec<String> = coding
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    let host_tools: Vec<String> = host
        .session()
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for name in ["read", "write", "edit", "bash", "glob", "grep", "ask_user"] {
        assert!(coding_tools.iter().any(|tool| tool == name), "{name}");
        assert!(host_tools.iter().any(|tool| tool == name), "{name}");
    }
    assert_eq!(coding.workspace(), host.session().workspace());
    assert_eq!(coding.model(), host.session().model());
    assert_eq!(coding.provider_name(), host.session().provider_name());
    let _ = fixture.dir;
}

#[tokio::test]
async fn host_wrapper_commands_and_pending_approval_application_before_turn() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("done")]));
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        provider,
        fixture.options(),
    )
    .unwrap();

    assert_eq!(
        host.run_command("init", "").await.unwrap(),
        loom_coding_agent::commands::INIT_PROMPT
    );
    assert_eq!(
        host.run_command("mode", "").await.unwrap(),
        "permission mode: bypass"
    );
    assert_eq!(
        host.run_command("plan", "on").await.unwrap(),
        "plan mode enabled"
    );
    assert!(host.is_plan_mode());
    assert!(host.state().plan().is_active());
    assert_eq!(
        host.run_command("mode", "").await.unwrap(),
        "permission mode: bypass (plan mode active)"
    );
    assert_eq!(
        host.run_command("plan", "off").await.unwrap(),
        "plan mode disabled"
    );
    assert!(!host.is_plan_mode());
    assert_eq!(
        host.run_command("mode", "bypass").await.unwrap(),
        "permission mode set to bypass"
    );

    let rule = PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo hi");
    host.state()
        .pending_approval_rules()
        .lock()
        .unwrap()
        .push(rule.clone());
    host.run_turn("hello", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(host.session().permission_rules().contains(&rule));
    assert!(
        host.state()
            .pending_approval_rules()
            .lock()
            .unwrap()
            .is_empty()
    );
}
