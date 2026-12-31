use loom_core::ErrorKind;
use loom_ext::{
    ABI_API_VERSION, AbiManifest, ApiVersionRange, DependencySpec, HOST_VERSION, HostCompatibility,
    parse_abi_manifest_toml, topological_abi_extension_order,
};

fn manifest_with(name: &str, depends_on: &[&str], order: Option<i64>) -> AbiManifest {
    let mut manifest = AbiManifest::minimal(name, "1.0.0");
    manifest.depends_on = depends_on
        .iter()
        .map(|dep| DependencySpec::new(*dep))
        .collect();
    manifest.order = order;
    manifest
}

#[test]
fn parse_minimal_manifest_defaults() {
    let manifest = parse_abi_manifest_toml(
        r#"
name = "my-ext"
version = "1.2.3"
"#,
    )
    .unwrap();
    assert_eq!(manifest.id, "my-ext");
    assert_eq!(manifest.name, "my-ext");
    assert_eq!(manifest.version, "1.2.3");
    assert_eq!(manifest.api_version, ABI_API_VERSION);
    assert_eq!(manifest.api_version_range, None);
    assert_eq!(manifest.runtime, None);
    assert_eq!(manifest.entry, None);
    assert!(manifest.requires.is_empty());
    assert_eq!(manifest.sha256, None);
    assert_eq!(manifest.description, None);
    assert!(manifest.skills.is_empty());
    assert!(manifest.prompts.is_empty());
    assert_eq!(manifest.config_schema, None);
    assert_eq!(manifest.config_schema_path, None);
}

#[test]
fn parse_full_manifest() {
    let sha = "a".repeat(64);
    let manifest = parse_abi_manifest_toml(&format!(
        r#"
name = "full_ext-2"
version = "0.1.0-alpha.1+build.5"
api_version = ">=1, <2"
entry = "scripts/entry.bin"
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
    assert_eq!(manifest.api_version, 1);
    assert_eq!(manifest.api_version_range.as_deref(), Some(">=1, <2"));
    assert_eq!(manifest.entry.as_deref(), Some("scripts/entry.bin"));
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
    let manifest = parse_abi_manifest_toml(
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
    let missing_name = parse_abi_manifest_toml("version = \"1.0.0\"").unwrap_err();
    assert_eq!(missing_name.kind, ErrorKind::Config);
    assert!(missing_name.message.contains("`name`"));

    let missing_version = parse_abi_manifest_toml("name = \"ext\"").unwrap_err();
    assert_eq!(missing_version.kind, ErrorKind::Config);
    assert!(missing_version.message.contains("`version`"));

    let wrong_type =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\nrequires = \"x:y\"")
            .unwrap_err();
    assert_eq!(wrong_type.kind, ErrorKind::Config);

    let bad_toml = parse_abi_manifest_toml("name = ").unwrap_err();
    assert_eq!(bad_toml.kind, ErrorKind::Config);
}

#[test]
fn name_validation_is_strict_ascii() {
    for name in ["a", "my-ext_2", "A-Z_09"] {
        let manifest =
            parse_abi_manifest_toml(&format!("name = \"{name}\"\nversion = \"1.0.0\"")).unwrap();
        assert_eq!(manifest.name, name);
    }
    for name in ["", "bad name", "a/b", "a:b", "a.b", "héllo"] {
        let error = parse_abi_manifest_toml(&format!("name = \"{name}\"\nversion = \"1.0.0\""))
            .unwrap_err();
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
        parse_abi_manifest_toml(&format!("name = \"ext\"\nversion = \"{version}\""))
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
        let error = parse_abi_manifest_toml(&format!("name = \"ext\"\nversion = \"{version}\""))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "version `{version}`");
    }
}

#[test]
fn sha256_validation_requires_64_hex_chars() {
    let upper = "AB".repeat(32);
    parse_abi_manifest_toml(&format!(
        "name = \"ext\"\nversion = \"1.0.0\"\nsha256 = \"{upper}\""
    ))
    .unwrap();

    for sha in ["", "abc", &"a".repeat(63), &"g".repeat(64), &"a".repeat(65)] {
        let error = parse_abi_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nsha256 = \"{sha}\""
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "sha `{sha}`");
    }
}

#[test]
fn requires_tokens_are_validated() {
    let valid = parse_abi_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nrequires = [\"mode:plan\", \"tool:read:layout:new\"]",
    )
    .unwrap();
    assert_eq!(valid.requires.len(), 2);

    for bad in ["\"mode\"", "\":value\"", "\"mode:\"", "\"has space:x\""] {
        let error = parse_abi_manifest_toml(&format!(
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
        "../escape.ext",
        "a/../b.ext",
        "a/../../b",
        "C:\\drive.ext",
        "c:relative-drive.ext",
        "a//b.ext",
        "dir/",
        "",
        ".",
        "./",
    ] {
        let error = parse_abi_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nentry = \"{bad}\""
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "entry `{bad}`");
    }
    for bad in ["../skill.md", "/abs/skill.md", "ok/../../skill.md"] {
        let error = parse_abi_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nskills = [\"{bad}\"]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "skill `{bad}`");
        let error = parse_abi_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\nprompts = [\"{bad}\"]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "prompt `{bad}`");
    }
    let manifest = parse_abi_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nentry = \"./entry.bin\"\nskills = [\"skills/a.md\"]",
    )
    .unwrap();
    assert_eq!(manifest.entry.as_deref(), Some("./entry.bin"));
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
    let manifest = AbiManifest::minimal("ext", "1.0.0");
    manifest.check_api_version(ABI_API_VERSION).unwrap();
    let error = manifest.check_api_version(ABI_API_VERSION + 1).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("host provides 2"));

    let ranged =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\napi_version = \">=2,<3\"")
            .unwrap();
    let error = ranged.check_api_version(1).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(">=2,<3"));
    ranged.check_api_version(2).unwrap();
}

#[test]
fn host_compatibility_bounds_fail_closed() {
    let mut manifest = AbiManifest::minimal("ext", "1.0.0");
    manifest.host_compat = Some(HostCompatibility {
        min_host_version: Some(HOST_VERSION.to_string()),
        max_host_version: Some("9.9.9".to_string()),
        max_api_version: Some(ABI_API_VERSION.to_string()),
    });
    manifest.validate().unwrap();
    manifest.check_host_compatibility(HOST_VERSION).unwrap();
    assert!(manifest.check_host_compatibility("10.0.0").is_err());

    manifest.host_compat = Some(HostCompatibility {
        min_host_version: Some("2.0.0".to_string()),
        max_host_version: Some("1.0.0".to_string()),
        max_api_version: None,
    });
    assert_eq!(manifest.validate().unwrap_err().kind, ErrorKind::Config);

    manifest.host_compat = Some(HostCompatibility {
        min_host_version: None,
        max_host_version: None,
        max_api_version: Some("0".to_string()),
    });
    assert_eq!(manifest.validate().unwrap_err().kind, ErrorKind::Config);
}

#[test]
fn parsed_manifest_round_trips_json() {
    let manifest = parse_abi_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\nrequires = [\"session:write\"]",
    )
    .unwrap();
    let json = serde_json::to_string(&manifest).unwrap();
    let decoded: AbiManifest = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, manifest);
}

#[test]
fn manifest_parses_dependency_and_order_metadata() {
    let manifest = parse_abi_manifest_toml(
        r#"
name = "app"
version = "1.0.0"
depends_on = ["base", "ext-2", "org.pkg"]
order = -3
"#,
    )
    .unwrap();
    assert_eq!(
        manifest.depends_on,
        vec![
            DependencySpec::new("base"),
            DependencySpec::new("ext-2"),
            DependencySpec::new("org.pkg"),
        ]
    );
    assert_eq!(manifest.order, Some(-3));

    let minimal = parse_abi_manifest_toml("name = \"app\"\nversion = \"1.0.0\"").unwrap();
    assert!(minimal.depends_on.is_empty());
    assert_eq!(minimal.order, None);

    let roundtrip: AbiManifest =
        serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
    assert_eq!(roundtrip, manifest);
    let minimal_json = serde_json::to_value(&minimal).unwrap();
    assert!(minimal_json.get("order").is_none());
}

#[test]
fn manifest_validates_depends_on_entries() {
    for bad in ["", "bad name", "a/b", "a:b", "héllo"] {
        let error = parse_abi_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\ndepends_on = [\"{bad}\"]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "dep `{bad}`");
        assert!(error.message.contains("depends_on"), "{}", error.message);
    }

    let duplicate =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\ndepends_on = [\"a\", \"a\"]")
            .unwrap_err();
    assert_eq!(duplicate.kind, ErrorKind::Config);
    assert!(
        duplicate.message.contains("depends_on"),
        "{}",
        duplicate.message
    );

    let self_dep =
        parse_abi_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\ndepends_on = [\"ext\"]")
            .unwrap_err();
    assert_eq!(self_dep.kind, ErrorKind::Config);
    assert!(
        self_dep.message.contains("depends_on"),
        "{}",
        self_dep.message
    );

    let mut programmatic = AbiManifest::minimal("ext", "1.0.0");
    programmatic.depends_on = vec![DependencySpec::new("ext")];
    assert_eq!(programmatic.validate().unwrap_err().kind, ErrorKind::Config);
    programmatic.depends_on = vec![DependencySpec::new("a"), DependencySpec::new("a")];
    assert_eq!(programmatic.validate().unwrap_err().kind, ErrorKind::Config);
}

#[test]
fn topological_order_honors_dependencies_and_order_then_name() {
    let empty: Vec<(String, AbiManifest)> = Vec::new();
    assert!(topological_abi_extension_order(&empty).unwrap().is_empty());

    let chain = vec![
        ("c".to_string(), manifest_with("c", &["b"], None)),
        ("b".to_string(), manifest_with("b", &["a"], None)),
        ("a".to_string(), manifest_with("a", &[], None)),
    ];
    assert_eq!(
        topological_abi_extension_order(&chain).unwrap(),
        ["a", "b", "c"]
    );

    let ties = vec![
        ("d".to_string(), manifest_with("d", &[], Some(1))),
        ("b".to_string(), manifest_with("b", &[], Some(0))),
        ("a".to_string(), manifest_with("a", &[], None)),
        ("c".to_string(), manifest_with("c", &[], Some(-1))),
    ];
    assert_eq!(
        topological_abi_extension_order(&ties).unwrap(),
        ["c", "a", "b", "d"]
    );

    let priority_vs_dependency = vec![
        ("a".to_string(), manifest_with("a", &["b"], Some(-10))),
        ("b".to_string(), manifest_with("b", &[], Some(100))),
        ("z".to_string(), manifest_with("z", &[], Some(0))),
    ];
    assert_eq!(
        topological_abi_extension_order(&priority_vs_dependency).unwrap(),
        ["z", "b", "a"]
    );

    let diamond = vec![
        ("d".to_string(), manifest_with("d", &["b", "c"], Some(0))),
        ("b".to_string(), manifest_with("b", &["a"], Some(9))),
        ("c".to_string(), manifest_with("c", &["a"], Some(1))),
        ("a".to_string(), manifest_with("a", &[], Some(5))),
    ];
    assert_eq!(
        topological_abi_extension_order(&diamond).unwrap(),
        ["a", "c", "b", "d"]
    );

    let ids_differ_from_names = vec![
        ("id-b".to_string(), manifest_with("b", &[], None)),
        ("id-a".to_string(), manifest_with("a", &["b"], None)),
    ];
    assert_eq!(
        topological_abi_extension_order(&ids_differ_from_names).unwrap(),
        ["id-b", "id-a"]
    );
}

#[test]
fn topological_order_rejects_missing_dependencies_and_cycles() {
    let missing =
        topological_abi_extension_order(&[("a".to_string(), manifest_with("a", &["ghost"], None))])
            .unwrap_err();
    assert_eq!(missing.kind, ErrorKind::Config);
    assert!(missing.message.contains("missing"), "{}", missing.message);
    assert!(missing.message.contains("ghost"), "{}", missing.message);
    assert!(missing.message.contains('a'), "{}", missing.message);

    let cycle = topological_abi_extension_order(&[
        ("a".to_string(), manifest_with("a", &["b"], None)),
        ("b".to_string(), manifest_with("b", &["a"], None)),
    ])
    .unwrap_err();
    assert_eq!(cycle.kind, ErrorKind::Config);
    assert!(cycle.message.contains("cycle"), "{}", cycle.message);

    let self_dep =
        topological_abi_extension_order(&[("a".to_string(), manifest_with("a", &["a"], None))])
            .unwrap_err();
    assert_eq!(self_dep.kind, ErrorKind::Config);
}
