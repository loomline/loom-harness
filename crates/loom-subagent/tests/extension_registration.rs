use loom_core::{ErrorKind, PermissionMode};
use loom_ext::abi::{ExtensionContribution, ExtensionContributionSet, ExtensionOrigin};
use loom_ext::{DEFAULT_ENTRY, ExtensionHost, ExtensionManifest, Generation, SUBAGENT_REGISTER};
use loom_subagent::{
    SUBAGENT_DEFINITION_KIND, SubagentDefinition, decode_subagent_definition,
    encode_subagent_definition, register_subagent, subagent_definitions,
    subagent_definitions_from_contributions,
};

fn manifest(requires: &[&str]) -> ExtensionManifest {
    ExtensionManifest {
        name: "ext".to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: requires.iter().map(|token| token.to_string()).collect(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

fn worker(description: &str) -> SubagentDefinition {
    SubagentDefinition::named("worker")
        .with_description(description)
        .with_prompt("do the task")
        .with_model("provider/model")
        .with_tools(vec!["read".to_string(), "bash".to_string()])
        .with_disallowed_tools(vec!["delegate".to_string()])
        .with_permission_mode(PermissionMode::new("accept-edits"))
        .with_max_turns(4)
        .with_timeout_ms(5000)
}

#[test]
fn extension_registration_roundtrips_definition_and_preserves_last_wins() {
    let definition = worker("first");
    let encoded = encode_subagent_definition(&definition).unwrap();
    assert_eq!(decode_subagent_definition(&encoded).unwrap(), definition);

    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("ext", manifest(&[SUBAGENT_REGISTER]))
            .unwrap();
        let handle = register_subagent(&mut api, definition.clone()).unwrap();
        assert_eq!(handle.generation, Generation::new(1));
        register_subagent(&mut api, worker("second")).unwrap();
    }
    let snapshot = builder.publish().unwrap();
    assert_eq!(
        snapshot
            .extension_values_of_kind(SUBAGENT_DEFINITION_KIND)
            .len(),
        1
    );
    assert_eq!(subagent_definitions(&snapshot), vec![worker("second")]);
}

#[test]
fn extension_registration_rejects_missing_capability() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder.begin_extension("ext", manifest(&[])).unwrap();
        let error = register_subagent(&mut api, worker("worker")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(
            error.message.contains(SUBAGENT_REGISTER),
            "{}",
            error.message
        );
    }
    let snapshot = builder.finish();
    assert!(subagent_definitions(&snapshot).is_empty());
}

#[test]
fn extension_registration_rejects_stale_generation_and_unregisters_handles() {
    let host = ExtensionHost::default();
    let mut builder1 = host.begin_generation();
    let mut stale_api = builder1
        .begin_extension("stale", manifest(&[SUBAGENT_REGISTER]))
        .unwrap();
    let builder2 = host.begin_generation();
    let error = register_subagent(&mut stale_api, worker("late")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("stale extension generation"),
        "{}",
        error.message
    );
    drop(stale_api);
    drop(builder2);
    let snapshot = builder1.finish();
    assert!(subagent_definitions(&snapshot).is_empty());

    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let handle;
    {
        let mut api = builder
            .begin_extension("ext", manifest(&[SUBAGENT_REGISTER]))
            .unwrap();
        handle = register_subagent(&mut api, worker("worker")).unwrap();
    }
    builder.unregister(handle).unwrap();
    assert!(subagent_definitions(&builder.finish()).is_empty());
}

#[test]
fn decoding_rejects_invalid_definition_values() {
    let encoded = encode_subagent_definition(&worker("valid")).unwrap();
    let mut invalid = encoded;
    invalid["max_turns"] = serde_json::json!(0);
    let error = decode_subagent_definition(&invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("max_turns"), "{}", error.message);
}

#[test]
fn subagent_definitions_from_contributions_decodes_valid_and_skips_invalid() {
    let first = worker("alpha");
    let second = SubagentDefinition::named("reviewer")
        .with_description("review code")
        .with_prompt("review changes");
    let mut invalid = encode_subagent_definition(&worker("bad")).unwrap();
    invalid["max_turns"] = serde_json::json!(0);

    let mut contrib = ExtensionContribution::new("ext-sub", ExtensionOrigin::extension("ext-sub"));
    contrib
        .subagents
        .push(encode_subagent_definition(&first).unwrap());
    contrib.subagents.push(invalid);
    contrib
        .subagents
        .push(encode_subagent_definition(&second).unwrap());

    let mut set = ExtensionContributionSet::new();
    set.push(contrib);

    assert_eq!(
        subagent_definitions_from_contributions(&set),
        vec![first, second]
    );
}
