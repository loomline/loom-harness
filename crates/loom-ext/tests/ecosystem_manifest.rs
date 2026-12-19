use loom_core::ErrorKind;
use loom_ext::*;

mod support;
use support::*;

fn manifest_with(name: &str, depends_on: &[&str], order: Option<i64>) -> ExtensionManifest {
    let mut manifest = manifest_with_requires(name, &[]);
    manifest.depends_on = depends_on.iter().map(|dep| dep.to_string()).collect();
    manifest.order = order;
    manifest
}

#[test]
fn manifest_parses_dependency_and_order_metadata() {
    let manifest = parse_manifest_toml(
        r#"
name = "app"
version = "1.0.0"
depends_on = ["base", "ext-2"]
order = -3
"#,
    )
    .unwrap();
    assert_eq!(manifest.depends_on, vec!["base", "ext-2"]);
    assert_eq!(manifest.order, Some(-3));

    let minimal = parse_manifest_toml("name = \"app\"\nversion = \"1.0.0\"").unwrap();
    assert!(minimal.depends_on.is_empty());
    assert_eq!(minimal.order, None);

    let roundtrip: ExtensionManifest =
        serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
    assert_eq!(roundtrip, manifest);
    let minimal_json = serde_json::to_value(&minimal).unwrap();
    assert!(minimal_json.get("order").is_none());
}

#[test]
fn manifest_validates_depends_on_entries() {
    for bad in ["", "bad name", "a/b", "a:b", "a.b", "héllo"] {
        let error = parse_manifest_toml(&format!(
            "name = \"ext\"\nversion = \"1.0.0\"\ndepends_on = [\"{bad}\"]"
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "dep `{bad}`");
        assert!(error.message.contains("depends_on"), "{}", error.message);
    }

    let duplicate =
        parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\ndepends_on = [\"a\", \"a\"]")
            .unwrap_err();
    assert_eq!(duplicate.kind, ErrorKind::Config);
    assert!(
        duplicate.message.contains("depends_on"),
        "{}",
        duplicate.message
    );

    let self_dep =
        parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\ndepends_on = [\"ext\"]")
            .unwrap_err();
    assert_eq!(self_dep.kind, ErrorKind::Config);
    assert!(
        self_dep.message.contains("depends_on"),
        "{}",
        self_dep.message
    );

    let mut programmatic = manifest_with_requires("ext", &[]);
    programmatic.depends_on = vec!["ext".to_string()];
    assert_eq!(programmatic.validate().unwrap_err().kind, ErrorKind::Config);
    programmatic.depends_on = vec!["a".to_string(), "a".to_string()];
    assert_eq!(programmatic.validate().unwrap_err().kind, ErrorKind::Config);
}

#[test]
fn topological_order_honors_dependencies_and_order_then_name() {
    let empty: Vec<(String, ExtensionManifest)> = Vec::new();
    assert!(topological_extension_order(&empty).unwrap().is_empty());

    let chain = vec![
        ("c".to_string(), manifest_with("c", &["b"], None)),
        ("b".to_string(), manifest_with("b", &["a"], None)),
        ("a".to_string(), manifest_with("a", &[], None)),
    ];
    assert_eq!(
        topological_extension_order(&chain).unwrap(),
        ["a", "b", "c"]
    );

    let ties = vec![
        ("d".to_string(), manifest_with("d", &[], Some(1))),
        ("b".to_string(), manifest_with("b", &[], Some(0))),
        ("a".to_string(), manifest_with("a", &[], None)),
        ("c".to_string(), manifest_with("c", &[], Some(-1))),
    ];
    assert_eq!(
        topological_extension_order(&ties).unwrap(),
        ["c", "a", "b", "d"]
    );

    let priority_vs_dependency = vec![
        ("a".to_string(), manifest_with("a", &["b"], Some(-10))),
        ("b".to_string(), manifest_with("b", &[], Some(100))),
        ("z".to_string(), manifest_with("z", &[], Some(0))),
    ];
    assert_eq!(
        topological_extension_order(&priority_vs_dependency).unwrap(),
        ["z", "b", "a"]
    );

    let diamond = vec![
        ("d".to_string(), manifest_with("d", &["b", "c"], Some(0))),
        ("b".to_string(), manifest_with("b", &["a"], Some(9))),
        ("c".to_string(), manifest_with("c", &["a"], Some(1))),
        ("a".to_string(), manifest_with("a", &[], Some(5))),
    ];
    assert_eq!(
        topological_extension_order(&diamond).unwrap(),
        ["a", "c", "b", "d"]
    );

    let ids_differ_from_names = vec![
        ("id-b".to_string(), manifest_with("b", &[], None)),
        ("id-a".to_string(), manifest_with("a", &["b"], None)),
    ];
    assert_eq!(
        topological_extension_order(&ids_differ_from_names).unwrap(),
        ["id-b", "id-a"]
    );
}

#[test]
fn topological_order_rejects_missing_dependencies_and_cycles() {
    let missing =
        topological_extension_order(&[("a".to_string(), manifest_with("a", &["ghost"], None))])
            .unwrap_err();
    assert_eq!(missing.kind, ErrorKind::Config);
    assert!(missing.message.contains("missing"), "{}", missing.message);
    assert!(missing.message.contains("ghost"), "{}", missing.message);
    assert!(missing.message.contains('a'), "{}", missing.message);

    let cycle = topological_extension_order(&[
        ("a".to_string(), manifest_with("a", &["b"], None)),
        ("b".to_string(), manifest_with("b", &["a"], None)),
    ])
    .unwrap_err();
    assert_eq!(cycle.kind, ErrorKind::Config);
    assert!(cycle.message.contains("cycle"), "{}", cycle.message);

    let self_dep =
        topological_extension_order(&[("a".to_string(), manifest_with("a", &["a"], None))])
            .unwrap_err();
    assert_eq!(self_dep.kind, ErrorKind::Config);
}
