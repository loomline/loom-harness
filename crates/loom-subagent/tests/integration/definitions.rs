use std::collections::BTreeMap;

use loom_core::{ErrorKind, PermissionMode};
use loom_subagent::{
    DefinitionSource, SubagentDefinition, SubagentDependencies, SubagentRegistry,
    validate_definition, validate_definition_name,
};
use serde_json::json;

#[test]
fn named_helper_and_builders_build_expected_definition() {
    let sparse = SubagentDefinition::named("worker");
    assert_eq!(sparse.name, "worker");
    assert!(sparse.description.is_empty());
    assert_eq!(sparse.prompt, None);
    assert_eq!(sparse.model, None);
    assert_eq!(sparse.thought_level, None);
    assert_eq!(sparse.tools, None);
    assert!(sparse.disallowed_tools.is_empty());
    assert!(!sparse.read_only);
    assert_eq!(sparse.permission_mode, None);
    assert_eq!(sparse.max_turns, None);
    assert_eq!(sparse.timeout_ms, None);
    assert_eq!(sparse.background, None);
    assert_eq!(sparse.inject_context_files, None);
    assert!(sparse.mcp_servers.is_empty());
    assert_eq!(sparse.return_budget, None);
    assert!(sparse.enabled);
    assert_eq!(sparse.color, None);
    assert!(!sparse.exclude_default_components);
    assert!(!sparse.main_agent);
    assert!(sparse.subagent);
    assert!(sparse.dependencies.is_empty());
    assert!(sparse.validate().is_ok());

    let mut servers = BTreeMap::new();
    servers.insert("docs".to_string(), json!({"url": "https://example.com"}));
    let deps = SubagentDependencies {
        skills: vec!["search".to_string()],
        plugins: vec!["pkg-alpha".to_string()],
        rules: vec!["./rule.md".to_string()],
        agents: vec!["helper".to_string()],
        hooks: vec!["hook-alpha".to_string()],
    };
    let builder = SubagentDefinition::named("reviewer")
        .with_description("reviews diffs")
        .with_prompt("Be strict.")
        .with_model("anthropic/claude-haiku")
        .with_thought_level("high")
        .with_tools(vec!["read".to_string(), "grep".to_string()])
        .with_disallowed_tools(vec!["bash".to_string()])
        .with_read_only(true)
        .with_permission_mode(PermissionMode::new(PermissionMode::DONT_ASK))
        .with_max_turns(4)
        .with_timeout_ms(0)
        .with_background(true)
        .with_inject_context_files(false)
        .with_mcp_servers(servers.clone())
        .with_return_budget(2000)
        .with_enabled(true)
        .with_color("accent")
        .with_exclude_default_components(true)
        .with_main_agent(true)
        .with_subagent(false)
        .with_dependencies(deps.clone());
    assert_eq!(builder.name, "reviewer");
    assert_eq!(builder.thought_level.as_deref(), Some("high"));
    assert!(builder.read_only);
    assert_eq!(builder.timeout_ms, Some(0));
    assert_eq!(builder.background, Some(true));
    assert_eq!(builder.inject_context_files, Some(false));
    assert_eq!(builder.mcp_servers, servers);
    assert_eq!(builder.return_budget, Some(2000));
    assert_eq!(builder.color.as_deref(), Some("accent"));
    assert!(builder.exclude_default_components);
    assert!(builder.main_agent);
    assert!(!builder.subagent);
    assert_eq!(builder.dependencies, deps);
    assert!(builder.validate().is_ok());
}

#[test]
fn definition_serde_accepts_snake_and_camel_case_and_rejects_unknown_fields() {
    let definition = SubagentDefinition::named("reviewer")
        .with_description("reviews diffs")
        .with_tools(vec!["read".to_string()])
        .with_max_turns(2)
        .with_read_only(true);
    let json = serde_json::to_value(&definition).unwrap();
    assert_eq!(json["name"], "reviewer");
    let decoded: SubagentDefinition = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, definition);

    let camel: SubagentDefinition = serde_json::from_value(json!({
        "name": "camel-agent",
        "thoughtLevel": "medium",
        "disallowedTools": ["write"],
        "readOnly": true,
        "permissionMode": "dont-ask",
        "maxTurns": 5,
        "timeoutMs": 0,
        "injectContextFiles": false,
        "mcpServers": {"docs": {"type": "http"}},
        "returnBudget": 1200,
        "excludeDefaultComponents": true,
        "mainAgent": true
    }))
    .unwrap();
    assert_eq!(camel.thought_level.as_deref(), Some("medium"));
    assert_eq!(camel.disallowed_tools, vec!["write"]);
    assert!(camel.read_only);
    assert_eq!(camel.max_turns, Some(5));
    assert_eq!(camel.timeout_ms, Some(0));
    assert_eq!(camel.inject_context_files, Some(false));
    assert_eq!(camel.return_budget, Some(1200));
    assert!(camel.exclude_default_components);
    assert!(camel.main_agent);
    camel.validate().unwrap();

    let unknown = serde_json::from_value::<SubagentDefinition>(json!({
        "name": "bad-agent",
        "temperature": 0.5
    }));
    assert!(unknown.is_err());
}

#[test]
fn validation_enforces_name_charset_length_and_numeric_bounds() {
    for invalid in [
        "",
        "a",
        "ab",
        "UPPER",
        "has_underscore",
        "has space",
        "a".repeat(51).as_str(),
    ] {
        let error = validate_definition_name(invalid).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest, "name={invalid}");
    }
    for valid in ["abc", "worker-1", "a".repeat(50).as_str()] {
        validate_definition_name(valid).unwrap();
    }

    let zero_turns = SubagentDefinition::named("worker").with_max_turns(0);
    assert!(
        validate_definition(&zero_turns)
            .unwrap_err()
            .message
            .contains("max_turns")
    );

    let zero_budget = SubagentDefinition::named("worker").with_return_budget(0);
    assert!(
        validate_definition(&zero_budget)
            .unwrap_err()
            .message
            .contains("return_budget")
    );

    // timeout_ms == Some(0) is explicitly valid (disables timeout).
    assert!(
        SubagentDefinition::named("worker")
            .with_timeout_ms(0)
            .validate()
            .is_ok()
    );

    let custom_mode = SubagentDefinition::named("worker")
        .with_permission_mode(PermissionMode::new("custom-mode"));
    let error = custom_mode.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("permission_mode"));

    for mode in PermissionMode::BUILTIN_MODES {
        let definition =
            SubagentDefinition::named("worker").with_permission_mode(PermissionMode::new(mode));
        assert!(definition.validate().is_ok(), "mode {mode} should be valid");
    }
}

#[test]
fn registry_tracks_roles_sources_and_session_temporary_hardening() {
    let mut registry = SubagentRegistry::new();
    registry
        .insert(
            SubagentDefinition::named("reviewer")
                .with_description("reviews")
                .with_main_agent(true)
                .with_subagent(false),
        )
        .unwrap();
    registry
        .insert(SubagentDefinition::named("researcher").with_description("reads"))
        .unwrap();
    registry
        .insert(SubagentDefinition::named("disabled-one").with_enabled(false))
        .unwrap();

    assert!(registry.resolve_main_agent("reviewer").is_ok());
    assert!(registry.resolve_subagent("reviewer").is_err());
    assert!(registry.resolve_subagent("researcher").is_ok());
    assert!(registry.resolve_main_agent("researcher").is_err());
    assert!(registry.resolve_subagent("disabled-one").is_err());

    let temp = registry
        .register_session_temporary(SubagentDefinition::named("temp-helper").with_prompt("help"))
        .unwrap();
    assert_eq!(temp.source, DefinitionSource::SessionTemporary);

    // Immutable / no shadowing.
    assert!(
        registry
            .register_session_temporary(SubagentDefinition::named("temp-helper"))
            .is_err()
    );
    assert!(
        registry
            .register_session_temporary(SubagentDefinition::named("researcher"))
            .is_err()
    );

    // Forbids mcp_servers, dependencies, exclude_default_components.
    let mut servers = BTreeMap::new();
    servers.insert("srv".to_string(), json!({}));
    assert!(
        registry
            .register_session_temporary(
                SubagentDefinition::named("bad-mcp").with_mcp_servers(servers)
            )
            .is_err()
    );
    assert!(
        registry
            .register_session_temporary(SubagentDefinition::named("bad-deps").with_dependencies(
                SubagentDependencies {
                    skills: vec!["x".to_string()],
                    ..Default::default()
                }
            ))
            .is_err()
    );
    assert!(
        registry
            .register_session_temporary(
                SubagentDefinition::named("bad-excl").with_exclude_default_components(true)
            )
            .is_err()
    );
}

#[test]
fn registry_resolve_returns_clone_or_lists_available_names() {
    let mut registry = SubagentRegistry::new();
    let error = registry.resolve("missing").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("none"));

    registry.insert(SubagentDefinition::named("alpha")).unwrap();
    registry
        .insert(SubagentDefinition::named("reviewer"))
        .unwrap();
    assert_eq!(registry.resolve("reviewer").unwrap().name, "reviewer");

    let error = registry.resolve("missing").unwrap_err();
    assert!(error.message.contains("alpha, reviewer"));
}
