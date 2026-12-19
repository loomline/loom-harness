use loom_core::ErrorKind;
use loom_ext::{
    ApiVersionRange, DEFAULT_ENTRY, EXTENSION_API_VERSION, ExtensionManifest, parse_manifest_toml,
};

#[test]
fn parse_minimal_manifest_defaults() {
    let manifest = parse_manifest_toml(
        r#"
name = "my-ext"
version = "1.2.3"
"#,
    )
    .unwrap();
    assert_eq!(manifest.name, "my-ext");
    assert_eq!(manifest.version, "1.2.3");
    assert_eq!(manifest.api_version, None);
    assert_eq!(manifest.entry, DEFAULT_ENTRY);
    assert!(manifest.requires.is_empty());
    assert_eq!(manifest.sha256, None);
    assert_eq!(manifest.description, None);
    assert!(manifest.skills.is_empty());
    assert!(manifest.prompts.is_empty());
    assert_eq!(manifest.config_schema, None);
}

#[test]
fn parse_full_manifest() {
    let sha = "a".repeat(64);
    let manifest = parse_manifest_toml(&format!(
        r#"
name = "full_ext-2"
version = "0.1.0-alpha.1+build.5"
api_version = ">=1, <2"
entry = "scripts/main.lua"
requires = ["session:write", "tool:register", "feature:beta"]
sha256 = "{sha}"
description = "An extension"
skills = ["skills/one/SKILL.md", "./skills/two.md"]
prompts = ["prompts\\review.md"]
"#
    ))
    .unwrap();
    assert_eq!(manifest.name, "full_ext-2");
    assert_eq!(manifest.version, "0.1.0-alpha.1+build.5");
    assert_eq!(manifest.api_version.as_deref(), Some(">=1, <2"));
    assert_eq!(manifest.entry, "scripts/main.lua");
    assert_eq!(
        manifest.requires,
        vec!["session:write", "tool:register", "feature:beta"]
    );
    assert_eq!(manifest.sha256.as_deref(), Some(sha.as_str()));
    assert_eq!(manifest.description.as_deref(), Some("An extension"));
    assert_eq!(
        manifest.skills,
        vec!["skills/one/SKILL.md", "./skills/two.md"]
    );
    assert_eq!(manifest.prompts, vec!["prompts\\review.md"]);
    manifest.check_api_version(1).unwrap();
}

#[test]
fn unknown_top_level_keys_are_tolerated() {
    let manifest = parse_manifest_toml(
        r#"
name = "ext"
version = "1.0.0"
future_field = "ignored"
[future_table]
value = 1
"#,
    )
    .unwrap();
    assert_eq!(manifest.name, "ext");
}

#[test]
fn malformed_manifest_structure_is_an_error() {
    let missing_name = parse_manifest_toml("version = \"1.0.0\"").unwrap_err();
    assert_eq!(missing_name.kind, ErrorKind::Config);
    assert!(missing_name.message.contains("`name`"));

    let missing_version = parse_manifest_toml("name = \"ext\"").unwrap_err();
    assert_eq!(missing_version.kind, ErrorKind::Config);
    assert!(missing_version.message.contains("`version`"));

    let wrong_type =
        parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\nrequires = \"x:y\"").unwrap_err();
    assert_eq!(wrong_type.kind, ErrorKind::Config);

    let bad_toml = parse_manifest_toml("name = ").unwrap_err();
    assert_eq!(bad_toml.kind, ErrorKind::Config);
}

#[test]
fn name_validation_is_strict_ascii() {
    for name in ["a", "my-ext_2", "A-Z_09"] {
        let manifest =
            parse_manifest_toml(&format!("name = \"{name}\"\nversion = \"1.0.0\"")).unwrap();
        assert_eq!(manifest.name, name);
    }
    for name in ["", "bad name", "a/b", "a:b", "a.b", "héllo"] {
        let error =
            parse_manifest_toml(&format!("name = \"{name}\"\nversion = \"1.0.0\"")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "name `{name}`");
    }
}

#[test]
fn version_validation_is_semver_like() {
    for version in [
        "0.1.0",
        "1.2.3",
        "1.2.3-alpha",
        "1.2.3-alpha.1",
        "1.2.3-alpha.1+build.5",
        "10.20.30+sha.abc-123",
    ] {
        parse_manifest_toml(&format!("name = \"ext\"\nversion = \"{version}\""))
            .unwrap_or_else(|error| panic!("version `{version}` should parse: {error}"));
    }
    for version in [
        "",
        "1",
        "1.2",
        "1.2.3.4",
        "v1.2.3",
        "1.2.x",
        "1.2.3-",
        "1.2.3+",
        "1.2.3-a..b",
        " 1.2.3",
    ] {
        let error =
            parse_manifest_toml(&format!("name = \"ext\"\nversion = \"{version}\"")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "version `{version}`");
    }
}

#[test]
fn sha256_validation_requires_64_hex_chars() {
    let upper = "AB".repeat(32);
    parse_manifest_toml(&format!(
        "name = \"ext\"\nversion = \"1.0.0\"\nsha256 = \"{upper}\""
    ))
    .unwrap();

    for sha in ["", "abc", &"a".repeat(63), &"g".repeat(64), &"a".repeat(65)] {
        let error = parse_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nsha256 = \"{sha}\""
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "sha `{sha}`");
    }
}

#[test]
fn requires_tokens_are_validated() {
    let valid = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nrequires = [\"mode:plan\", \"tool:read:layout:new\"]",
    )
    .unwrap();
    assert_eq!(valid.requires.len(), 2);

    for bad in ["\"mode\"", "\":value\"", "\"mode:\"", "\"has space:x\""] {
        let error = parse_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nrequires = [{bad}]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "requires {bad}");
    }
}

#[test]
fn relative_paths_reject_absolute_and_escapes() {
    for bad in [
        "/etc/passwd",
        "\\windows\\path",
        "../escape.lua",
        "a/../b.lua",
        "a/../../b",
        "C:\\drive.lua",
        "c:relative-drive.lua",
        "a//b.lua",
        "dir/",
        "",
        ".",
        "./",
    ] {
        let error = parse_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nentry = \"{bad}\""
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "entry `{bad}`");
    }
    for bad in ["../skill.md", "/abs/skill.md", "ok/../../skill.md"] {
        let error = parse_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nskills = [\"{bad}\"]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "skill `{bad}`");
        let error = parse_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nprompts = [\"{bad}\"]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "prompt `{bad}`");
    }
    let manifest = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nentry = \"./main.lua\"\nskills = [\"skills/a.md\"]",
    )
    .unwrap();
    assert_eq!(manifest.entry, "./main.lua");
}

#[test]
fn api_version_range_parsing_and_matching() {
    let exact = ApiVersionRange::parse("1").unwrap();
    assert!(exact.is_compatible(1));
    assert!(!exact.is_compatible(0));
    assert!(!exact.is_compatible(2));

    let explicit_eq = ApiVersionRange::parse("=1").unwrap();
    assert!(explicit_eq.is_compatible(1));
    assert!(!explicit_eq.is_compatible(2));

    let range = ApiVersionRange::parse(">=1,<2").unwrap();
    assert!(range.is_compatible(1));
    assert!(!range.is_compatible(0));
    assert!(!range.is_compatible(2));
    assert_eq!(range.to_string(), ">=1,<2");

    let spaced = ApiVersionRange::parse("  >= 1 , < 3  ").unwrap();
    assert!(spaced.is_compatible(2));
    assert!(!spaced.is_compatible(3));

    assert!(ApiVersionRange::parse(">1").unwrap().is_compatible(2));
    assert!(!ApiVersionRange::parse(">1").unwrap().is_compatible(1));
    assert!(ApiVersionRange::parse("<=2").unwrap().is_compatible(2));
    assert!(!ApiVersionRange::parse("<=2").unwrap().is_compatible(3));
    assert!(ApiVersionRange::parse("<2").unwrap().is_compatible(1));
    assert!(!ApiVersionRange::parse("<2").unwrap().is_compatible(2));
    assert!(!ApiVersionRange::parse(">=2,<2").unwrap().is_compatible(2));
}

#[test]
fn api_version_range_rejects_malformed_input() {
    for bad in [
        "",
        "   ",
        ">=",
        "> 1,",
        ",",
        ">=1,",
        ">=a",
        "1.2",
        "==1",
        ">>1",
        ">= 1 < 2",
        ">=1,foo",
        ">=",
        "1 2",
        ">=99999999999999999999999999",
    ] {
        let error = ApiVersionRange::parse(bad).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "range `{bad}`");
        assert!(error.message.contains("api_version"), "range `{bad}`");
    }
}

#[test]
fn check_api_version_defaults_and_failures() {
    let manifest = ExtensionManifest {
        name: "ext".to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: Vec::new(),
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
    };
    manifest.check_api_version(EXTENSION_API_VERSION).unwrap();
    let error = manifest
        .check_api_version(EXTENSION_API_VERSION + 1)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("host provides 2"));

    let ranged =
        parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = \">=2,<3\"")
            .unwrap();
    let error = ranged.check_api_version(1).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(">=2,<3"));
    ranged.check_api_version(2).unwrap();
}

#[test]
fn parsed_manifest_round_trips_json() {
    let manifest =
        parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\nrequires = [\"session:write\"]")
            .unwrap();
    let json = serde_json::to_string(&manifest).unwrap();
    let decoded: ExtensionManifest = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, manifest);
}
