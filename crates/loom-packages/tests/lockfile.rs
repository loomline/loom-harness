mod support;

use std::fs;

use loom_core::ErrorKind;
use loom_packages::{
    InstallOptions, LOCKFILE_VERSION, LockedPackage, Lockfile, PackageManager, PackageScope,
    ResolvedSource,
};
use tempfile::TempDir;

use support::{dir_entries, local_spec, test_config, write_package};

fn entry(name: &str, version: &str, capabilities: &[&str]) -> LockedPackage {
    LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        source: format!("local:/tmp/{name}"),
        source_origin: None,
        resolved: ResolvedSource::default(),
        capabilities: capabilities.iter().map(|cap| cap.to_string()).collect(),
        installed_path: Some(format!("{name}/{version}")),
        digest: Some(format!("sha256:{}", "a".repeat(64))),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    }
}

#[test]
fn lockfile_is_deterministic_and_sorted() {
    let mut first = Lockfile::new();
    first.upsert(entry(
        "zeta",
        "1.0.0",
        &["tool:register", "command:register"],
    ));
    first.upsert(entry("alpha", "2.0.0", &["session:write"]));
    let text_first = first.to_json_string().unwrap();

    let mut second = Lockfile::new();
    second.upsert(entry("alpha", "2.0.0", &["session:write"]));
    second.upsert(entry(
        "zeta",
        "1.0.0",
        &["command:register", "tool:register"],
    ));
    let text_second = second.to_json_string().unwrap();
    assert_eq!(text_first, text_second);

    let parsed: serde_json::Value = serde_json::from_str(&text_first).unwrap();
    assert_eq!(parsed["version"], LOCKFILE_VERSION);
    let names: Vec<&str> = parsed["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["alpha", "zeta"]);
    let zeta = parsed["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "zeta")
        .unwrap();
    let capabilities: Vec<&str> = zeta["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cap| cap.as_str().unwrap())
        .collect();
    assert_eq!(capabilities, vec!["command:register", "tool:register"]);

    // Re-parsing and re-serializing is byte-identical.
    let reparsed = Lockfile::parse(&text_first).unwrap();
    assert_eq!(reparsed.to_json_string().unwrap(), text_first);
    assert_eq!(reparsed.packages().len(), 2);
    assert_eq!(reparsed.get("alpha").unwrap().version, "2.0.0");
}

#[tokio::test]
async fn lockfile_save_is_atomic_and_leaves_no_temp_files() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("lock");
    let path = dir.join("packages.lock");
    let mut lockfile = Lockfile::new();
    lockfile.upsert(entry("beta", "1.0.0", &["tool:register"]));
    lockfile.save(&path).unwrap();
    let first = fs::read_to_string(&path).unwrap();
    lockfile.upsert(entry("alpha", "1.0.0", &["tool:register"]));
    lockfile.save(&path).unwrap();
    let second = fs::read_to_string(&path).unwrap();
    assert_ne!(first, second);
    assert_eq!(dir_entries(&dir), vec!["packages.lock"]);
    assert_eq!(Lockfile::load(&path).unwrap().packages().len(), 2);

    // End-to-end: installs keep lockfile sorted regardless of install order
    // and remove drops the entry.
    let temp2 = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp2.path()));
    for (name, requires) in [
        ("zeta", vec!["tool:register"]),
        ("alpha", vec!["session:write", "tool:register"]),
    ] {
        let source = temp2.path().join("source").join(name);
        write_package(&source, name, "1.0.0", &requires);
        manager
            .install(
                PackageScope::User,
                &local_spec(&source),
                &InstallOptions::new(),
            )
            .await
            .unwrap();
    }
    let text = fs::read_to_string(temp2.path().join("config/packages.lock")).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    let names: Vec<&str> = parsed["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["alpha", "zeta"]);
    let alpha = parsed["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "alpha")
        .unwrap();
    assert_eq!(
        alpha["capabilities"],
        serde_json::json!(["session:write", "tool:register"])
    );
    assert_eq!(alpha["installed_path"], "alpha/1.0.0");
    assert_eq!(
        alpha["resolved"],
        serde_json::json!({}),
        "local packages have empty resolution evidence"
    );
}

#[test]
fn lockfile_load_tolerates_missing_and_rejects_malformed_entries() {
    let temp = TempDir::new().unwrap();
    let missing = temp.path().join("absent.lock");
    assert!(Lockfile::load(&missing).unwrap().packages().is_empty());

    let error = Lockfile::parse("{ broken").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.to_string().contains("invalid package lockfile"));

    let unsupported = serde_json::json!({ "version": 99, "packages": [] }).to_string();
    let error = Lockfile::parse(&unsupported).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported package lockfile version")
    );

    let bad_name = serde_json::json!({
        "version": 1,
        "packages": [entry("../escape", "1.0.0", &[])]
    })
    .to_string();
    let error = Lockfile::parse(&bad_name).unwrap_err();
    assert!(error.to_string().contains("invalid package name"));

    let bad_version = serde_json::json!({
        "version": 1,
        "packages": [entry("ok", "../escape", &[])]
    })
    .to_string();
    let error = Lockfile::parse(&bad_version).unwrap_err();
    assert!(error.to_string().contains("invalid package version"));

    let bad_capability = serde_json::json!({
        "version": 1,
        "packages": [entry("ok", "1.0.0", &["not-a-token"])]
    })
    .to_string();
    let error = Lockfile::parse(&bad_capability).unwrap_err();
    assert!(error.to_string().contains("invalid capability"));

    let mut bad_path = entry("ok", "1.0.0", &[]);
    bad_path.installed_path = Some("../ok/1.0.0".to_string());
    let error = Lockfile::parse(
        &serde_json::json!({
            "version": 1,
            "packages": [bad_path]
        })
        .to_string(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("invalid installed_path"));

    let mut mismatched = entry("ok", "1.0.0", &[]);
    mismatched.installed_path = Some("ok/2.0.0".to_string());
    let error = Lockfile::parse(
        &serde_json::json!({
            "version": 1,
            "packages": [mismatched]
        })
        .to_string(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("invalid installed_path"));

    let duplicate = serde_json::json!({
        "version": 1,
        "packages": [
            entry("ok", "1.0.0", &[]),
            entry("ok", "2.0.0", &[])
        ]
    })
    .to_string();
    let error = Lockfile::parse(&duplicate).unwrap_err();
    assert!(error.to_string().contains("duplicate package"));

    // A malformed file on disk surfaces through load with path context.
    let path = temp.path().join("malformed.lock");
    fs::write(&path, "not json").unwrap();
    let error = Lockfile::load(&path).unwrap_err();
    assert!(error.to_string().contains("malformed.lock"));
    assert_eq!(error.kind(), ErrorKind::Config);
}

#[test]
fn lockfile_upsert_replaces_by_name_and_remove_returns_entry() {
    let mut lockfile = Lockfile::new();
    lockfile.upsert(entry("demo", "1.0.0", &["tool:register"]));
    lockfile.upsert(entry("demo", "2.0.0", &["session:write"]));
    assert_eq!(lockfile.packages().len(), 1);
    assert_eq!(lockfile.get("demo").unwrap().version, "2.0.0");
    assert_eq!(
        lockfile.get("demo").unwrap().capabilities,
        vec!["session:write"]
    );
    let removed = lockfile.remove("demo").unwrap();
    assert_eq!(removed.version, "2.0.0");
    assert!(lockfile.packages().is_empty());
    assert!(lockfile.remove("demo").is_none());
}
