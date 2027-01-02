use std::sync::Arc;

use crate::host_assembly_support::*;
use loom_app_server::ApprovalRecorder;
use loom_coding_agent::CodingSession;
use loom_coding_agent::config;
use loom_coding_agent::host::{
    CodingHostAssembly, CodingHostOptions, CodingHostSession, CodingHostState,
};
use loom_core::{
    AgentEndReason, ContentBlock, PendingInteraction, PermissionDecision, PermissionMode,
    PermissionRequest, ToolAnnotations, ToolOrigin,
};
use loom_policy::PermissionRule;
use loom_runtime::McpConfig;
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
    for expected in ["role", "workspace", "guidelines"] {
        assert!(
            prompt_ids.iter().any(|id| id == expected),
            "missing prompt section `{expected}` in {prompt_ids:?}"
        );
    }
    assert!(
        !prompt_ids.iter().any(|id| id == "tools"),
        "S0 must not duplicate tools section: {prompt_ids:?}"
    );
    let rendered = host.session().system_prompt().render();
    assert!(rendered.contains("You are loom, a coding agent"));
    assert!(!rendered.contains("Read a file and return its contents"));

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
    for expected in ["role", "workspace", "guidelines"] {
        assert!(
            snapshot_ids.iter().any(|id| id == expected),
            "snapshot missing section `{expected}` in {snapshot_ids:?}"
        );
    }
    assert!(!snapshot_ids.iter().any(|id| id == "tools"));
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
        parts.hooks.permissions.default_mode.as_deref(),
        Some("default")
    );
    assert!(parts.hooks.prompt.prompt_assembler.is_some());
    assert!(parts.hooks.context.compaction_handler.is_some());
    assert!(parts.hooks.lifecycle.background_input_hook.is_some());
    assert!(parts.hooks.lifecycle.model_config_validator.is_some());
    assert!(parts.hooks.lifecycle.extension_load_policy.is_some());
    assert!(!parts.hooks.lifecycle.rebuild_hooks.is_empty());
    assert!(!parts.hooks.lifecycle.shutdown_hooks.is_empty());
    for command in ["init", "mode", "ext", "mcp", "model", "compact"] {
        assert!(
            parts.hooks.ui.command_specs.contains_key(command),
            "missing command spec `{command}`"
        );
    }
    let group_names: Vec<String> = parts
        .hooks
        .tools
        .groups
        .iter()
        .map(|group| group.name.clone())
        .collect();
    for group in ["files", "search", "shell", "planning"] {
        assert!(
            group_names.iter().any(|name| name == group),
            "{group_names:?}"
        );
    }
    assert!(!parts.hooks.hooks.is_empty());

    let session_slot = parts.options.user_input_slot.clone().expect("input slot");
    assert!(loom_runtime::SharedSlot::ptr_eq(
        &session_slot,
        &parts.state.user_input_slot()
    ));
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
    assert_eq!(host.session().permission_mode().as_str(), "default");
    assert!(!host.session().services().extensions_disabled());
}

#[test]
fn host_wide_extension_disable_sets_runtime_disable_and_skips_factory() {
    let fixture = Fixture::new();
    let mut config = test_config();
    config.extensions_enabled = Some(false);
    let resolved = fixture.resolved(&config);
    let (spec, source) = recording_extension_spec();
    let options = fixture.options().with_extension_host_spec(spec);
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
    assert!(host.session().composite_host().is_none());
    assert!(source.captured().is_empty());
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
        loom_coding_agent::config::workspace_layout_for(
            &fixture.workspace,
            Some(&fixture.config_dir)
        )
        .state_dir()
        .join(format!("plans/{session_id}.md"))
    );
    host.state().plan().set_active(true);
    assert!(host.state().plan().is_active());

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
        "plan mode must block writes outside the plan dir: {write:?}"
    );
    assert!(
        write.2.contains("plan mode is read-only") || write.2.contains("unknown tool: write"),
        "{write:?}"
    );
    assert!(!fixture.workspace.join("notes.txt").exists());
    host.state().plan().set_active(false);
    assert!(!host.state().plan().is_active());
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
    assert_eq!(host.session().permission_mode().as_str(), "default");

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
    // With live permissions wired, RuntimeApprovalRecorder records into the
    // live policy and returns a NoopRememberedApproval so live overlays and
    // execution_scope isolation stay authoritative.
    assert!(!remembered.matches(&approval_request));
    assert!(matches!(
        host.session()
            .live_permission_policy()
            .evaluate(&approval_request),
        PermissionDecision::Allow
    ));
    let expected_rule = PermissionRule::new("write", PermissionDecision::allow())
        .with_path("src/a.rs")
        .with_source(loom_policy::RuleSource::Grant);
    assert!(host.session().permission_rules().contains(&expected_rule));
    // Repeating the approval must not duplicate the persisted or live rule.
    recorder.remember_tool_approval(&interaction).unwrap();
    assert_eq!(host.apply_pending_approval_rules().unwrap(), 0);
    let count = host
        .session()
        .permission_rules()
        .iter()
        .filter(|rule| **rule == expected_rule)
        .count();
    assert_eq!(count, 1);
    let written = std::fs::read_to_string(host.state().user_config_path()).unwrap();
    assert!(!written.contains("src/a.rs"), "{written}");
    let layout = config::workspace_layout_with_config_dir(&fixture.workspace, &fixture.config_dir);
    let grants = layout.state_dir().join("grants.json");
    let grant_store = loom_runtime::FileGrantStore::new(&grants);
    let persisted = loom_runtime::GrantStore::load_rules(&grant_store).unwrap();
    assert_eq!(
        persisted
            .iter()
            .filter(|rule| **rule == expected_rule)
            .count(),
        1,
        "{persisted:?}"
    );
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
    let catalog = config::build_catalog(&config);
    let resolved = config::resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    let error =
        loom_coding_agent::config::validate_subagent_config(&config, &catalog, &resolved.provider)
            .unwrap_err();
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

    host.state().plan().set_active(true);
    let context = state.subagent().snapshot().expect("subagent context");
    assert_eq!(context.session_id, session_id);
    assert!(context.permission_snapshot.is_plan_mode());
    #[cfg(not(feature = "scripting"))]
    assert!(context.extension_definitions.is_empty());
    #[cfg(feature = "scripting")]
    assert!(
        !context.extension_definitions.is_empty(),
        "bundled packages contribute subagent definitions when scripting is enabled"
    );
    assert!(context.provider_resolver.is_some());

    host.session_mut().shutdown();
    host.session_mut().shutdown();
}

#[test]
fn custom_extension_host_spec_receives_expected_options() {
    let fixture = Fixture::new();
    let mut config = test_config();
    config.extensions.insert(
        "fake".to_string(),
        json!({"enabled": true, "level": "debug"}),
    );
    let resolved = fixture.resolved(&config);
    let (spec, source) = recording_extension_spec();
    let options = fixture.options().with_extension_host_spec(spec);
    let host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(Vec::new())),
        options,
    )
    .unwrap();

    let captured = source.captured();
    assert_eq!(captured.len(), 1);
    let ctx = &captured[0];
    assert_eq!(
        ctx.extension_configs.get("fake"),
        Some(&json!({"enabled": true, "level": "debug"}))
    );
    assert!(
        !ctx.package_dirs
            .iter()
            .any(|dir| dir.starts_with(fixture.config_dir.join("bundled"))),
        "custom host must not receive bundled goal package dirs: {:?}",
        ctx.package_dirs
    );
    for token in [
        "tool:read",
        "tool:write",
        "tool:ask_user",
        "tool:tool_search",
        "mode:bypass",
    ] {
        assert!(
            ctx.capabilities.supports(token),
            "host capabilities missing `{token}`: {:?}",
            ctx.capabilities.tokens()
        );
    }
    assert_eq!(
        ctx.capabilities.supports("feature:scripting"),
        cfg!(feature = "scripting")
    );
    assert!(host.session().composite_host().is_some());
    assert!(host.session().extension_controller().is_some());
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
    assert!(host.session().composite_host().is_some());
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
    assert!(host.session().composite_host().is_none());
    assert!(!host.state().bundled_goal());
    assert!(!disabled_fixture.config_dir.join("bundled").exists());
}

#[test]
fn coding_session_builder_and_host_assembly_share_resolved_inputs() {
    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let coding = CodingSession::builder(&fixture.workspace)
        .config(config.clone())
        .resolved(fixture.resolved(&config))
        .provider(Arc::new(ScriptedProvider::new(Vec::new())))
        .options(fixture.options())
        .build()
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
    let mode_out = host.run_command("mode", "").await.unwrap();
    assert!(
        mode_out.starts_with("permission mode: default\n"),
        "{mode_out}"
    );
    assert_eq!(
        host.run_command("plan", "on").await.unwrap(),
        "plan mode enabled"
    );
    assert!(host.state().plan().is_active());
    let mode_plan_out = host.run_command("mode", "").await.unwrap();
    assert!(
        mode_plan_out.starts_with("permission mode: default (plan mode active)\n"),
        "{mode_plan_out}"
    );
    assert_eq!(
        host.run_command("plan", "off").await.unwrap(),
        "plan mode disabled"
    );
    assert!(!host.state().plan().is_active());
    let mode_set_out = host.run_command("mode", "bypass").await.unwrap();
    assert!(
        mode_set_out.starts_with("permission mode set to bypass\n"),
        "{mode_set_out}"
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

#[tokio::test]
async fn lock_free_mode_switch_updates_worktree_overlay_and_live_metadata() {
    use loom_app_server::SessionBackend;
    use loom_core::PermissionPolicy;
    use loom_runtime::RuntimeSessionBackend;
    use loom_subagent::{ChildPhase, ChildState};

    let fixture = Fixture::new();
    let config = test_config();
    let resolved = fixture.resolved(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &fixture.workspace,
        config,
        resolved,
        provider,
        fixture.options(),
    )
    .unwrap();
    let state = host.state().clone();
    let session_id = host.session().session_id().to_string();
    assert!(state.subagent().runtime().ensure_tracked_child(
        "child-1",
        loom_subagent::TrackedChildMeta::new(&session_id, None, 1, None),
        ChildState::Idle,
        ChildPhase::Finished,
    ));
    let (session, _state) = host.into_parts();
    let backend = RuntimeSessionBackend::new(session);
    let handle = backend
        .permission_mode_switch_handle()
        .expect("runtime backend exposes lock-free mode handle");
    handle.set_permission_mode("dont-ask").unwrap();

    let worktree = config::workspace_layout(&fixture.workspace)
        .state_dir()
        .join("worktrees")
        .join("child-1")
        .join("note.txt");
    let request = PermissionRequest::new(
        "call-worktree",
        "write",
        json!({"path": worktree.display().to_string()}),
        PermissionMode::new("default"),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    let policy = backend.session().live_permission_policy();
    assert!(
        matches!(
            PermissionPolicy::evaluate(policy.as_ref(), &request),
            PermissionDecision::Deny { .. }
        ),
        "lock-free switch to dont-ask must deny worktree writes instead of using stale mode"
    );
    assert_eq!(
        backend.session().live_permission_mode().as_str(),
        PermissionMode::DONT_ASK
    );
}
