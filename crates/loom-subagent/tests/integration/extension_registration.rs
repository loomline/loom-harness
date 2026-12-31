use loom_core::{ErrorKind, PermissionMode};
use loom_ext::abi::{ExtensionContribution, ExtensionContributionSet, ExtensionOrigin};
use loom_subagent::{
    SubagentDefinition, decode_subagent_definition, encode_subagent_definition,
    subagent_definitions_from_contributions,
};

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
fn encoding_and_decoding_roundtrip_definition() {
    let definition = worker("first");
    let encoded = encode_subagent_definition(&definition).unwrap();
    assert_eq!(decode_subagent_definition(&encoded).unwrap(), definition);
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
