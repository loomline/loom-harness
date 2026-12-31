use loom_core::ErrorKind;
use loom_ext::{
    AbiManifest, CACHE_READ, CACHE_WRITE, COMMAND_REGISTER, CapabilityGrant, CapabilitySet,
    EVENT_PUBLISH, EVENT_SUBSCRIBE, HOOK_REGISTER, HostCapabilities, MIDDLEWARE_REGISTER,
    PROVIDER_REGISTER, RESOURCE_REGISTER, SESSION_CONTROL, SESSION_WRITE, SKILL_REGISTER,
    STANDARD_CAPABILITIES, SUBAGENT_REGISTER, TEMPLATE_REGISTER, TOOL_REGISTER, UI_REQUEST,
    validate_capability_token,
};

fn manifest_with_requires(name: &str, requires: &[&str]) -> AbiManifest {
    let mut manifest = AbiManifest::minimal(name, "1.0.0");
    manifest.requires = requires.iter().map(|token| (*token).to_string()).collect();
    manifest
}

fn manifest(name: &str) -> AbiManifest {
    manifest_with_requires(name, STANDARD_CAPABILITIES)
}

#[test]
fn capability_tokens_validate_category_and_value() {
    for token in [
        "session:write",
        "mode:plan",
        "skill:foo",
        "tool:read:layout:new",
        "custom:Value-Case",
    ] {
        validate_capability_token(token).unwrap();
    }
    for token in [
        "",
        "nocolon",
        ":value",
        "category:",
        ":",
        "has space:x",
        "category:has space",
        "tab\t:x",
    ] {
        let error = validate_capability_token(token).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "token `{token}`");
        assert!(error.message.contains("capability token"));
    }
}

#[test]
fn capability_set_is_ordered_deduplicated_and_case_sensitive() {
    let set =
        CapabilitySet::from_tokens(["tool:register", "session:write", "tool:register"]).unwrap();
    assert_eq!(set.as_slice(), ["tool:register", "session:write"]);
    assert_eq!(set.len(), 2);
    assert!(!set.is_empty());
    assert!(set.contains("tool:register"));
    assert!(!set.contains("Tool:register"));
    assert!(!set.contains("tool:Register"));

    let error = CapabilitySet::from_tokens(["valid:x", "bad"]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);

    let mut set = CapabilitySet::new();
    assert!(set.is_empty());
    assert!(set.insert("skill:one").unwrap());
    assert!(!set.insert("skill:one").unwrap());
    assert_eq!(set.iter().collect::<Vec<_>>(), ["skill:one"]);
}

#[test]
fn capability_set_serde_rejects_invalid_tokens() {
    let set = CapabilitySet::from_tokens(["mode:plan", "session:write"]).unwrap();
    let json = serde_json::to_string(&set).unwrap();
    assert_eq!(json, r#"["mode:plan","session:write"]"#);
    let decoded: CapabilitySet = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, set);
    assert!(serde_json::from_str::<CapabilitySet>(r#"["bad-token"]"#).is_err());
}

#[test]
fn host_capabilities_standard_tokens_are_supported() {
    let host = HostCapabilities::default();
    for token in STANDARD_CAPABILITIES {
        assert!(host.supports(token), "expected standard token {token}");
    }
    for token in [
        SESSION_WRITE,
        EVENT_SUBSCRIBE,
        TOOL_REGISTER,
        COMMAND_REGISTER,
        PROVIDER_REGISTER,
        HOOK_REGISTER,
        MIDDLEWARE_REGISTER,
        RESOURCE_REGISTER,
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        SUBAGENT_REGISTER,
        UI_REQUEST,
        SESSION_CONTROL,
        CACHE_READ,
        CACHE_WRITE,
        EVENT_PUBLISH,
    ] {
        assert!(STANDARD_CAPABILITIES.contains(&token));
    }
    assert_eq!(SESSION_CONTROL, "session:control");
    assert_eq!(CACHE_READ, "cache:read");
    assert_eq!(CACHE_WRITE, "cache:write");
    assert_eq!(EVENT_PUBLISH, "event:publish");
    assert!(!host.supports("feature:missing"));
    assert!(!host.supports("malformed"));
    assert!(!host.supports(""));
}

#[test]
fn host_capabilities_compatibility_builders() {
    let host = HostCapabilities::new()
        .with_modes(["plan"])
        .with_skills(["review"])
        .with_features(["beta"])
        .with_tools(["echo"])
        .with_capability("provider:custom")
        .with_capabilities(["hook:extra"]);
    for token in [
        "mode:plan",
        "skill:review",
        "feature:beta",
        "tool:echo",
        "provider:custom",
        "hook:extra",
        TOOL_REGISTER,
    ] {
        assert!(host.supports(token), "missing {token}");
    }
    assert!(!host.supports("mode:other"));
    assert!(!host.supports("Mode:plan"));
    assert!(!host.supports("feature:"));
}

#[test]
fn malformed_capability_builder_values_are_never_supported() {
    let host = HostCapabilities::new()
        .with_modes([""])
        .with_capability("no-colon");
    assert!(!host.supports("mode:"));
    assert!(!host.supports("no-colon"));
}

#[test]
fn grant_contains_only_declared_tokens() {
    let host = HostCapabilities::new();
    let manifest = manifest_with_requires("ext", &[SESSION_WRITE]);
    let grant = CapabilityGrant::from_abi_manifest(&manifest, &host).unwrap();
    assert!(grant.contains(SESSION_WRITE));
    grant.require(SESSION_WRITE).unwrap();
    // The host supports tool:register, but the extension did not request it.
    assert!(!grant.contains(TOOL_REGISTER));
    let error = grant.require(TOOL_REGISTER).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert!(error.message.contains(TOOL_REGISTER));
}

#[test]
fn grant_fails_closed_on_missing_host_requirement() {
    let host = HostCapabilities::new().with_features(["known"]);
    let manifest = manifest_with_requires("ext", &[SESSION_WRITE, "feature:missing"]);
    let error = CapabilityGrant::from_abi_manifest(&manifest, &host).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error
            .message
            .contains("missing requirement: feature:missing"),
        "unexpected message: {}",
        error.message
    );
    assert!(error.message.contains("ext"));
}

#[test]
fn grant_from_manifest_with_full_standard_requirements_succeeds() {
    let host = HostCapabilities::new();
    let manifest = manifest("ext");
    let grant = CapabilityGrant::from_abi_manifest(&manifest, &host).unwrap();
    for token in STANDARD_CAPABILITIES {
        grant.require(token).unwrap();
    }
    assert_eq!(grant.tokens().len(), STANDARD_CAPABILITIES.len());
}

#[test]
fn grant_serde_round_trips() {
    let host = HostCapabilities::new();
    let manifest = manifest_with_requires("ext", &[SESSION_WRITE, TOOL_REGISTER]);
    let grant = CapabilityGrant::from_abi_manifest(&manifest, &host).unwrap();
    let json = serde_json::to_string(&grant).unwrap();
    let decoded: CapabilityGrant = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, grant);
}
