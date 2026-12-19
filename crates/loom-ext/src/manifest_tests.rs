use super::*;
use loom_core::ErrorKind;

#[test]
fn parses_extended_manifest_fields_and_roundtrips() {
    let source = r#"
name = "ext"
version = "1.2.3"
description = "demo"
skills = ["skills/a"]
prompts = ["prompts/a.md"]
themes = ["themes/dark.json"]
subagents = ["agents/reviewer.json", "agents/planner.toml"]
resource_filters = ["!skills/secret", "+package:themes/*", "-all:prompts/legacy*"]
depends_on = ["base"]

[metadata]
homepage = "https://example.test/ext"
repository = "https://example.test/repo"
license = "MIT"
changelog = "CHANGELOG.md"

[host_compat]
min_host_version = "0.1.0"
max_host_version = "1.0.0"
max_api_version = "1"
"#;
    let manifest = parse_manifest_toml(source).unwrap();
    assert_eq!(manifest.themes, vec!["themes/dark.json"]);
    assert_eq!(manifest.subagents.len(), 2);
    assert_eq!(manifest.resource_filters.len(), 3);
    assert_eq!(manifest.metadata.license.as_deref(), Some("MIT"));
    let compat = manifest.host_compat.as_ref().unwrap();
    assert_eq!(compat.min_host_version.as_deref(), Some("0.1.0"));
    assert!(manifest.check_host_compatibility("0.5.0").is_ok());
    manifest.check_host_compatibility("0.1.0").unwrap();
    manifest.check_host_compatibility("1.0.0").unwrap();
    assert_eq!(
        manifest.check_host_compatibility("0.0.9").unwrap_err().kind,
        ErrorKind::Config
    );
    assert_eq!(
        manifest.check_host_compatibility("1.0.1").unwrap_err().kind,
        ErrorKind::Config
    );
    assert!(manifest.check_host_compatibility("bogus").is_err());

    let serialized = toml::to_string(&manifest).unwrap();
    let again: ExtensionManifest = toml::from_str(&serialized).unwrap();
    assert_eq!(again, manifest);
}

#[test]
fn host_compatibility_fails_closed_on_invalid_bounds_and_api() {
    let invalid = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"9.0.0\"",
    )
    .unwrap_err();
    assert_eq!(invalid.kind, ErrorKind::Config);

    let max_too_low = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmax_host_version = \"0.0.1\"",
    )
    .unwrap_err();
    assert_eq!(max_too_low.kind, ErrorKind::Config);

    let bad_version = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"v1\"",
    )
    .unwrap_err();
    assert_eq!(bad_version.kind, ErrorKind::Config);

    parse_manifest_toml(
            "name = \"ext\"\nversion = \"1.0.0\"\n[host_compat]\nmin_host_version = \"0.1.0\"\nmax_host_version = \"0.1.0\"",
        )
        .unwrap();
}

#[test]
fn extended_lists_reject_bad_paths_duplicates_and_invalid_rules() {
    for source in [
        "name = \"ext\"\nversion = \"1.0.0\"\nthemes = [\"../x\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nthemes = [\"/abs.json\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nthemes = [\"a.json\", \"a.json\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nsubagents = [\"a.txt\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nsubagents = [\"a.json\", \"a.json\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"skills/a\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"+weird:skills/*\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!foo/bar\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!skills/\"]",
        "name = \"ext\"\nversion = \"1.0.0\"\nresource_filters = [\"!a\", \"!a\"]",
    ] {
        assert!(parse_manifest_toml(source).is_err(), "{source}");
    }
}

#[test]
fn metadata_is_bounded_and_rejects_control_characters() {
    let long = "a".repeat(4097);
    let source = format!("name = \"ext\"\nversion = \"1.0.0\"\n[metadata]\nhomepage = \"{long}\"");
    assert!(parse_manifest_toml(&source).is_err());

    let control = parse_manifest_toml(
        "name = \"ext\"\nversion = \"1.0.0\"\n[metadata]\nlicense = \"MIT\\n\"",
    );
    assert!(control.is_err());

    let empty =
        parse_manifest_toml("name = \"ext\"\nversion = \"1.0.0\"\n[metadata]\nrepository = \"\"");
    assert!(empty.is_err());
}
