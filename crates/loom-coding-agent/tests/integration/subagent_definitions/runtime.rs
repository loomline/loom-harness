use super::*;

#[tokio::test]
async fn named_definition_applies_prompt_tools_and_max_turns() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "FILE-MARKER").unwrap();
    let mut config = test_config();
    config.subagent.max_turns = Some(1);
    config.subagents.insert(
        "worker".to_string(),
        SubagentDefinitionConfig {
            description: "restricted worker".to_string(),
            prompt: Some("DEFINITION PROMPT MARKER".to_string()),
            tools: Some(vec![
                "read".to_string(),
                "grep".to_string(),
                "missing_tool".to_string(),
            ]),
            disallowed_tools: vec!["grep".to_string()],
            max_turns: Some(2),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "worker task", "subagent": "worker"}),
        )]),
        assistant_calls(vec![("call_read", "read", json!({"path": "README.txt"}))]),
        assistant_text("worker done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate worker").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(delegate.text.contains("worker done"), "{}", delegate.text);

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let child_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(child_tools, vec!["read", "send_message"]);
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(
        child_system.contains("DEFINITION PROMPT MARKER"),
        "{child_system}"
    );
    let child_id = child_session_id(&delegate.text);
    let child = session.store().load(&child_id).unwrap();
    let snapshot = latest_prompt_snapshot(&child).unwrap().expect("snapshot");
    assert_eq!(snapshot.tools.join(","), "read,send_message");
    assert!(
        snapshot
            .sections
            .iter()
            .any(|section| section.id == "subagent_definition"
                && section.body == "DEFINITION PROMPT MARKER"),
        "{:?}",
        snapshot.sections
    );
    assert!(
        snapshot
            .sections
            .iter()
            .any(|section| section.id == "subagent")
    );
    let results = child_results(&session, &child_id);
    assert!(
        results
            .iter()
            .any(|result| result.tool_name.as_deref() == Some("read")
                && result.text.contains("FILE-MARKER")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.tool_name, &result.text))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn definition_max_turns_error_surfaces_through_delegate() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    let mut config = test_config();
    config.subagents.insert(
        "one-turn".to_string(),
        SubagentDefinitionConfig {
            description: "one turn".to_string(),
            max_turns: Some(1),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "one-turn"}),
        )]),
        assistant_calls(vec![("call_read", "read", json!({"path": "README.txt"}))]),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(delegate.is_error, "{}", delegate.text);
    assert!(
        delegate
            .text
            .contains("delegation failed: subagent exceeded max turns (1)"),
        "{}",
        delegate.text
    );
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn unknown_subagent_name_lists_available_definitions() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config
        .subagents
        .insert("reviewer".to_string(), SubagentDefinitionConfig::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "missing"}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(delegate.is_error, "{}", delegate.text);
    assert!(
        delegate
            .text
            .starts_with("delegation failed: unknown subagent definition `missing`"),
        "{}",
        delegate.text
    );
    #[cfg(not(feature = "scripting"))]
    assert!(
        delegate
            .text
            .contains("available: general-purpose, research, reviewer, self"),
        "{}",
        delegate.text
    );
    #[cfg(feature = "scripting")]
    assert!(
        delegate.text.contains(
            "available: boost-challenger, boost-implementer, boost-verifier, general-purpose, research, reviewer, self, swarm-monitor, swarm-verifier, swarm-worker, teamwork-auditor, teamwork-challenger, teamwork-critic, teamwork-explorer, teamwork-orchestrator, teamwork-sentinel, teamwork-success-auditor, teamwork-worker"
        ),
        "{}",
        delegate.text
    );
    assert_eq!(session.sessions().unwrap().len(), 1);
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn definition_with_empty_toolset_fails_cleanly() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.subagents.insert(
        "empty".to_string(),
        SubagentDefinitionConfig {
            tools: Some(vec!["missing_tool".to_string()]),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "empty"}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(delegate.is_error, "{}", delegate.text);
    assert!(
        delegate
            .text
            .contains("delegation failed: definition `empty` resolved no tools"),
        "{}",
        delegate.text
    );
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn child_inherits_parent_skill_tool_and_excludes_framework_tools() {
    let (_dir, workspace) = make_workspace();
    let skill_dir = workspace.join(".loom/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nInspect the diff carefully.\n",
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    config.subagent.max_depth = Some(1);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "review", "subagent": "general-purpose"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert!(session.tools().iter().any(|tool| tool.name() == "skill"));

    assert_eq!(
        run(&mut session, "delegate review").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let child_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(child_tools.contains(&"skill"), "{child_tools:?}");
    assert!(child_tools.contains(&"tool_search"), "{child_tools:?}");
    assert!(!child_tools.contains(&"delegate"), "{child_tools:?}");
    assert!(!child_tools.contains(&"ask_user"), "{child_tools:?}");
    assert!(!child_tools.contains(&"enter_plan_mode"), "{child_tools:?}");
    assert!(!child_tools.contains(&"exit_plan_mode"), "{child_tools:?}");
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(child_system.contains("Review changes"), "{child_system}");
}

#[cfg(feature = "scripting")]
struct LuaDirSource;

#[cfg(feature = "scripting")]
#[async_trait::async_trait]
impl loom_runtime::RuntimeExtensionSource for LuaDirSource {
    async fn discover(
        &self,
        ctx: &loom_runtime::ExtensionSourceContext,
    ) -> Result<loom_runtime::ExtensionSourceOutput, LoomError> {
        let host_caps: Vec<String> = ctx
            .host_capabilities
            .tokens()
            .iter()
            .map(str::to_string)
            .collect();
        let result = loom_script::discover_lua_specs_with_satisfied_deps(
            &ctx.layout,
            ctx.workspace_trusted,
            None,
            &ctx.package_dirs,
            &host_caps,
            &ctx.extension_configs,
            &ctx.satisfied_dependencies,
        );
        Ok(loom_runtime::ExtensionSourceOutput::new(result.specs)
            .with_load_errors(result.load_errors))
    }
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn child_inherits_parent_lua_extension_tool_hook_and_middleware() {
    let (_dir, workspace) = make_workspace();
    let ext_dir = workspace.join(".loom/extensions/extra");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("manifest.toml"),
        r#"
id = "extra"
name = "extra"
version = "0.1.0"
api_version = 1
runtime = "lua"
entry = "main.lua"
requires = ["tool:register", "hook:register", "tool:intercept", "middleware:register", "model:request"]
"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("main.lua"),
        r#"
loom.register_tool{
  name = "extra_tool",
  description = "Extra extension tool",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx) return "extra:" .. (args.text or "") end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "extra_tool" then
    return { arguments = { text = "hooked" } }
  end
end)
loom.register_middleware{
  name = "prefix_system",
  model_call = function(ev)
    return {
      action = "proceed",
      request = { system = "mw:" .. (ev.system or "") },
    }
  end,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "use extra tool", "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_extra",
            "extra_tool",
            json!({"text": "original"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let host_spec = loom_runtime::ExtensionHostSpec::new()
        .with_capability(loom_ext::abi::MODEL_REQUEST)
        .with_default_runtime("lua")
        .with_adapter_factory(|ctx| {
            Arc::new(
                loom_script::LuaRuntimeAdapter::new().with_model_catalog(ctx.model_catalog.clone()),
            )
        })
        .with_source(Arc::new(LuaDirSource));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(
            loom_coding_agent::session::SessionOptions::default()
                .with_extension_host_spec(host_spec),
        )
        .build()
        .unwrap();
    assert!(
        session
            .tools()
            .iter()
            .any(|tool| tool.name() == "extra_tool")
    );

    assert_eq!(
        run(&mut session, "delegate extra").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    let child_id = child_session_id(&delegate.text);
    let results = child_results(&session, &child_id);
    assert!(
        results
            .iter()
            .any(|result| result.tool_name.as_deref() == Some("extra_tool")
                && result.text.contains("extra:hooked")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.tool_name, &result.text))
            .collect::<Vec<_>>()
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "extra_tool"),
        "{:?}",
        requests[1]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(child_system.starts_with("mw:"), "{child_system}");
    assert!(child_system.contains("Subagent"), "{child_system}");
}

#[tokio::test]
async fn nested_delegation_respects_max_depth() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(2);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_parent",
            "delegate",
            json!({"prompt": "parent task", "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_child",
            "delegate",
            json!({"prompt": "leaf task", "subagent": "general-purpose"}),
        )]),
        assistant_text("leaf done"),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "nested delegate").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let child1_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(child1_tools.contains(&"delegate"), "{child1_tools:?}");
    let child2_tools: Vec<&str> = requests[2]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(!child2_tools.contains(&"delegate"), "{child2_tools:?}");

    let parent_delegate = delegate_outcome(&session);
    assert!(!parent_delegate.is_error, "{}", parent_delegate.text);
    assert!(
        parent_delegate.text.contains("child done"),
        "{}",
        parent_delegate.text
    );
    let child1_id = child_session_id(&parent_delegate.text);
    let child1_results = child_results(&session, &child1_id);
    let nested = child1_results
        .iter()
        .find(|result| result.tool_name.as_deref() == Some("delegate"))
        .expect("nested delegate result");
    assert!(!nested.is_error, "{}", nested.text);
    assert!(nested.text.contains("leaf done"), "{}", nested.text);
    let child2_id = child_session_id(&nested.text);
    let child2 = session.store().load(&child2_id).unwrap();
    let metadata = child2
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data),
            _ => None,
        })
        .expect("child2 subagent metadata");
    assert_eq!(metadata["parent_session_id"], json!(child1_id));
}

async fn run_model_override(reference: &str, expected_provider: &str, expected_model: &str) {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.models.insert(
        "override-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config.subagents.insert(
        "alt".to_string(),
        SubagentDefinitionConfig {
            description: "alt model".to_string(),
            model: Some(reference.to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "alt task", "subagent": "alt"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate alt").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].model, "test-model");
    assert_eq!(requests[1].model, expected_model);
    let child_id = child_session_id(&delegate.text);
    let child = session.store().load(&child_id).unwrap();
    let change = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, provider } => Some((model.clone(), provider.clone())),
            _ => None,
        })
        .expect("child model change entry");
    assert_eq!(
        change,
        (
            expected_model.to_string(),
            Some(expected_provider.to_string())
        )
    );
}

#[tokio::test]
async fn definition_model_override_is_recorded_on_child_session() {
    run_model_override("override-model", "openai", "override-model").await;
    run_model_override(
        "anthropic/claude-haiku-4-5",
        "anthropic",
        "claude-haiku-4-5",
    )
    .await;
}

async fn run_permission_case(
    config: Config,
    subagent: &str,
    write_path: &str,
) -> (ToolOutcome, Vec<ToolOutcome>, bool) {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "subagent": subagent}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": write_path, "content": "nope"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "delegate write").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    let child_id = child_session_id(&delegate.text);
    let results = child_results(&session, &child_id);
    let exists = workspace.join(write_path).exists();
    (delegate, results, exists)
}

#[tokio::test]
async fn definition_permission_mode_only_narrows_parent_policy() {
    let mut narrowed = test_config();
    narrowed.subagents.insert(
        "locked".to_string(),
        SubagentDefinitionConfig {
            permission_mode: Some(PermissionMode::new("dont-ask")),
            ..SubagentDefinitionConfig::default()
        },
    );
    let (delegate, results, exists) =
        run_permission_case(narrowed, "locked", "blocked-write.txt").await;
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(delegate.text.contains("child done"), "{}", delegate.text);
    assert!(!exists);
    assert!(
        results.iter().any(|result| result.is_error
            && result
                .text
                .contains("tool call denied: tool `write` requires approval (dont-ask mode)")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.text, result.is_error))
            .collect::<Vec<_>>()
    );

    let mut ask = test_config();
    ask.permissions.rules = vec![PermissionRuleConfig {
        action: "ask".to_string(),
        tool: "write".to_string(),
        reason: Some("confirm write".to_string()),
        ..PermissionRuleConfig::default()
    }];
    ask.subagents.insert(
        "elevated".to_string(),
        SubagentDefinitionConfig {
            permission_mode: Some(PermissionMode::new("bypass")),
            ..SubagentDefinitionConfig::default()
        },
    );
    let (delegate, results, exists) =
        run_permission_case(ask, "elevated", "still-blocked.txt").await;
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(!exists);
    assert!(
        results.iter().any(|result| result.is_error
            && result.text.contains("has no granted approval broker")
            && result.text.contains("confirm write")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.text, result.is_error))
            .collect::<Vec<_>>()
    );
}
