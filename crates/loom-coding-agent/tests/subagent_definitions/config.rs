use super::*;

#[test]
fn subagent_settings_and_definitions_parse_merge_and_resolve() {
    let parsed: Config = toml::from_str(
        r#"
[subagent]
max_concurrent = 2
max_turns = 3
max_depth = 2
timeout_ms = 500
worktree_cleanup = "clean_on_success"
max_background_children = 6

[subagents.reviewer]
description = "reviews code"
prompt = "Review carefully."
model = "openai/gpt-4o-mini"
tools = ["read", "grep"]
disallowed_tools = ["grep"]
permission_mode = "dont-ask"
max_turns = 4
timeout_ms = 1000
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.subagent.resolved(),
        SubagentLimits {
            max_concurrent: 2,
            max_turns: 3,
            max_depth: 2,
        }
    );
    assert_eq!(parsed.subagent.resolved_timeout_ms(), Some(500));
    assert_eq!(
        parsed.subagent.worktree_cleanup,
        Some(WorktreeCleanup::CleanOnSuccess)
    );
    assert_eq!(parsed.subagent.max_background_children, Some(6));
    assert_eq!(parsed.subagent.resolved_max_background_children(), 6);
    assert_eq!(
        SubagentSettings::default().resolved_max_background_children(),
        64
    );
    assert_eq!(
        SubagentSettings::default().resolved(),
        SubagentLimits {
            max_concurrent: 4,
            max_turns: 20,
            max_depth: 1,
        }
    );
    assert_eq!(SubagentSettings::default().resolved_timeout_ms(), None);

    let definition = parsed
        .subagents
        .get("reviewer")
        .expect("reviewer")
        .to_definition("reviewer");
    assert_eq!(definition.name, "reviewer");
    assert_eq!(definition.description, "reviews code");
    assert_eq!(definition.prompt.as_deref(), Some("Review carefully."));
    assert_eq!(definition.model.as_deref(), Some("openai/gpt-4o-mini"));
    assert_eq!(definition.tools, Some(vec!["read".into(), "grep".into()]));
    assert_eq!(definition.disallowed_tools, vec!["grep".to_string()]);
    assert_eq!(
        definition.permission_mode,
        Some(PermissionMode::new("dont-ask"))
    );
    assert_eq!(definition.max_turns, Some(4));
    assert_eq!(definition.timeout_ms, Some(1000));
    definition.validate().unwrap();

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: Some(2),
            timeout_ms: Some(500),
            worktree_cleanup: Some(WorktreeCleanup::Clean),
            max_background_children: Some(8),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    let overlay = Config {
        subagent: SubagentSettings {
            max_concurrent: Some(1),
            max_depth: Some(3),
            max_background_children: Some(4),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(merged.subagent.max_concurrent, Some(1));
    assert_eq!(merged.subagent.max_turns, Some(5));
    assert_eq!(merged.subagent.max_depth, Some(3));
    assert_eq!(merged.subagent.timeout_ms, Some(500));
    assert_eq!(merged.subagent.max_background_children, Some(4));
    assert_eq!(
        merged.subagent.worktree_cleanup,
        Some(WorktreeCleanup::Clean)
    );

    let error = toml::from_str::<Config>("[subagents.reviewer]\ntoolz = [\"read\"]\n")
        .expect_err("unknown definition field must fail to parse");
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn subagent_config_validation_rejects_invalid_settings_and_definitions() {
    assert_invalid_definition(
        "[subagent]\ntimeout_ms = 0\n",
        "timeout_ms must be at least 1",
    );
    for field in [
        "max_concurrent",
        "max_turns",
        "max_depth",
        "max_background_children",
    ] {
        assert_invalid_definition(
            &format!("[subagent]\n{field} = 0\n"),
            &format!("{field} must be at least 1"),
        );
    }
    assert_invalid_definition(
        "[subagents.\"  \"]\ndescription = \"blank\"\n",
        "name must not be empty",
    );
    assert_invalid_definition(
        "[subagents.x]\nmax_turns = 0\n",
        "max_turns must be at least 1",
    );
    assert_invalid_definition(
        "[subagents.x]\ntimeout_ms = 0\n",
        "timeout_ms must be at least 1",
    );
    assert_invalid_definition(
        "[subagents.x]\npermission_mode = \"nope\"\n",
        "unsupported permission_mode `nope`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"   \"\n",
        "model must not be empty",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"openai/\"\n",
        "expected `provider/model`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"missing-model\"\n",
        "unknown model `missing-model`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"mystery/gpt-4o\"\n",
        "unknown provider `mystery`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"anthropic/gpt-4o\"\n",
        "model `gpt-4o` belongs to provider `openai` not `anthropic`",
    );
}

#[test]
fn config_load_resolves_valid_definitions_and_fails_closed_on_invalid_ones() {
    let valid = r#"
model = "test-model"
provider = "openai"

[models."test-model"]
provider = "openai"

[subagents.explicit]
model = "openai/gpt-4o-mini"

[subagents.bare]
model = "test-model"

[subagents.cross]
model = "anthropic/claude-haiku-4-5"
"#;
    let config = load_user_toml(valid).unwrap();
    assert_eq!(config.subagents.len(), 3);
    let catalog = build_catalog(&config);
    let bare = resolve_subagent_model(&config, &catalog, "openai", "test-model").unwrap();
    assert_eq!(bare.provider, "openai");
    assert_eq!(bare.model, "test-model");
    let cross =
        resolve_subagent_model(&config, &catalog, "openai", "anthropic/claude-haiku-4-5").unwrap();
    assert_eq!(cross.provider, "anthropic");
    assert_eq!(cross.model, "claude-haiku-4-5");
    assert!(
        cross.params.max_tokens.is_some(),
        "anthropic models default max_tokens"
    );

    let base = "model = \"test-model\"\nprovider = \"openai\"\n\n[models.\"test-model\"]\nprovider = \"openai\"\n\n";
    assert_load_invalid(
        &format!("{base}[subagents.bad]\nmodel = \"missing-model\"\n"),
        "unknown model `missing-model`",
    );
    assert_load_invalid(
        &format!("{base}[subagents.bad]\nmodel = \"mystery/gpt-4o\"\n"),
        "unknown provider `mystery`",
    );
    assert_load_invalid(
        &format!("{base}[subagent]\ntimeout_ms = 0\n"),
        "timeout_ms must be at least 1",
    );
    for field in [
        "max_concurrent",
        "max_turns",
        "max_depth",
        "max_background_children",
    ] {
        assert_load_invalid(
            &format!("{base}[subagent]\n{field} = 0\n"),
            &format!("{field} must be at least 1"),
        );
    }
}

#[test]
fn session_creation_rejects_invalid_subagent_config() {
    let (_dir, workspace) = make_workspace();
    let mut bad_model = test_config();
    bad_model.subagents.insert(
        "bad".to_string(),
        SubagentDefinitionConfig {
            model: Some("missing-model".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let mut bad_timeout = test_config();
    bad_timeout.subagent.timeout_ms = Some(0);
    let mut cases = vec![
        (bad_model, "unknown model `missing-model`".to_string()),
        (bad_timeout, "timeout_ms must be at least 1".to_string()),
    ];
    for field in [
        "max_concurrent",
        "max_turns",
        "max_depth",
        "max_background_children",
    ] {
        let mut config = test_config();
        match field {
            "max_concurrent" => config.subagent.max_concurrent = Some(0),
            "max_turns" => config.subagent.max_turns = Some(0),
            "max_depth" => config.subagent.max_depth = Some(0),
            "max_background_children" => config.subagent.max_background_children = Some(0),
            _ => unreachable!(),
        }
        cases.push((config, format!("{field} must be at least 1")));
    }
    for (config, needle) in cases {
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let error = CodingSession::new_with_provider(&workspace, config, provider)
            .err()
            .expect("invalid subagent config must fail session creation");
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains(&needle), "{error}");
    }
}

#[test]
fn delegate_description_lists_definitions_and_parallel_guidance() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.subagents.insert(
        "reviewer".to_string(),
        SubagentDefinitionConfig {
            description: "reviews code".to_string(),
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "tiny".to_string(),
        SubagentDefinitionConfig {
            description: "  ".to_string(),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();
    let delegate = session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    let description = delegate.description();
    assert!(
        description.contains("Available subagent definitions:"),
        "{description}"
    );
    assert!(
        description.lines().any(|line| line == "default"),
        "{description}"
    );
    assert!(
        description
            .lines()
            .any(|line| line == "reviewer: reviews code"),
        "{description}"
    );
    assert!(
        description.lines().any(|line| line == "tiny"),
        "{description}"
    );
    assert!(!description.contains("tiny:"), "{description}");
    assert!(
        description.contains("disjoint write sets"),
        "parallel workspace guidance missing: {description}"
    );
    let parameters = delegate.parameters();
    assert_eq!(parameters["properties"]["subagent"]["type"], "string");
    assert_eq!(parameters["required"], json!(["prompt"]));
}
