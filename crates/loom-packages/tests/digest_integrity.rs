mod support;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use loom_packages::{
    Consent, InstallOptions, LockedPackage, Lockfile, PackageGeneration, PackageManager,
    PackageScope, ResolvedSource, package_tree_digest,
};
use tempfile::TempDir;

use support::{local_spec, test_config, write_package};

fn write_tree(root: &std::path::Path, files: &[(&str, &str)]) {
    for (relative, content) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

#[test]
fn tree_digest_is_deterministic_and_sensitive_to_path_and_content() {
    let temp = TempDir::new().unwrap();
    let first = temp.path().join("first");
    write_tree(
        &first,
        &[
            ("z.txt", "zeta"),
            ("a.txt", "alpha"),
            ("sub/nested.txt", "n"),
        ],
    );
    let second = temp.path().join("second");
    write_tree(
        &second,
        &[
            ("sub/nested.txt", "n"),
            ("a.txt", "alpha"),
            ("z.txt", "zeta"),
        ],
    );
    let digest = package_tree_digest(&first).unwrap();
    assert!(digest.starts_with("sha256:"), "{digest}");
    assert_eq!(digest.len(), "sha256:".len() + 64);
    assert!(
        digest["sha256:".len()..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    );
    assert_eq!(package_tree_digest(&second).unwrap(), digest);

    let changed_content = temp.path().join("changed-content");
    write_tree(
        &changed_content,
        &[
            ("z.txt", "zeta!"),
            ("a.txt", "alpha"),
            ("sub/nested.txt", "n"),
        ],
    );
    assert_ne!(package_tree_digest(&changed_content).unwrap(), digest);

    let changed_path = temp.path().join("changed-path");
    write_tree(
        &changed_path,
        &[
            ("z.txt", "zeta"),
            ("a.txt", "alpha"),
            ("sub/renamed.txt", "n"),
        ],
    );
    assert_ne!(package_tree_digest(&changed_path).unwrap(), digest);
}

#[cfg(unix)]
#[test]
fn tree_digest_rejects_symlinks_and_non_directories() {
    let temp = TempDir::new().unwrap();
    let with_link = temp.path().join("with-link");
    write_tree(&with_link, &[("a.txt", "alpha")]);
    symlink(temp.path().join("missing.txt"), with_link.join("link.txt")).unwrap();
    let error = package_tree_digest(&with_link).unwrap_err();
    assert!(error.to_string().contains("symlink"), "{error}");

    let file = temp.path().join("file.txt");
    fs::write(&file, "x").unwrap();
    let error = package_tree_digest(&file).unwrap_err();
    assert!(error.to_string().contains("plain directory"), "{error}");

    let root_link = temp.path().join("root-link");
    symlink(&with_link, &root_link).unwrap();
    assert!(package_tree_digest(&root_link).is_err());
}

#[tokio::test]
async fn install_records_digest_and_verify_installed_detects_tampering() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = PackageManager::new(test_config(temp.path()));
    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let installed = temp.path().join("config/packages/demo/1.0.0");
    let expected = package_tree_digest(&installed).unwrap();
    assert_eq!(locked.digest.as_deref(), Some(expected.as_str()));
    assert!(locked.dependencies.is_empty());
    assert!(!locked.linked);
    assert!(locked.local_path.is_none());
    assert!(locked.provenance.is_none());
    assert!(locked.previous.is_none());

    let lockfile = Lockfile::load(&temp.path().join("config/packages.lock")).unwrap();
    lockfile
        .verify_installed(manager.user_package_dir())
        .unwrap();

    fs::write(installed.join("main.lua"), "-- tampered\n").unwrap();
    let error = lockfile
        .verify_installed(manager.user_package_dir())
        .unwrap_err();
    assert!(error.to_string().contains("digest mismatch"), "{error}");
}

#[tokio::test]
async fn mutating_operations_fail_on_tampered_installed_tree() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = PackageManager::new(test_config(temp.path()));
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    write_package(&source, "demo", "1.1.0", &["tool:register"]);
    manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();
    let installed = temp.path().join("config/packages/demo/1.1.0");
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();
    fs::write(installed.join("main.lua"), "-- tampered\n").unwrap();

    let other = temp.path().join("source/other");
    write_package(&other, "other", "1.0.0", &["tool:register"]);
    let install_error = manager
        .install(
            PackageScope::User,
            &local_spec(&other),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(
        install_error.to_string().contains("digest mismatch"),
        "{install_error}"
    );
    let update_error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    assert!(
        update_error.to_string().contains("digest mismatch"),
        "{update_error}"
    );
    let remove_error = manager.remove(PackageScope::User, "demo").unwrap_err();
    assert!(
        remove_error.to_string().contains("digest mismatch"),
        "{remove_error}"
    );
    let rollback_error = manager.rollback(PackageScope::User, "demo").unwrap_err();
    assert!(
        rollback_error.to_string().contains("digest mismatch"),
        "{rollback_error}"
    );
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert!(installed.is_dir());
    assert!(!temp.path().join("config/packages/other").exists());
}

#[test]
fn lockfile_rejects_malformed_and_missing_digests_and_malformed_links() {
    let entry = |digest: Option<&str>| LockedPackage {
        name: "demo".to_string(),
        version: "1.0.0".to_string(),
        source: "local:/tmp/demo".to_string(),
        source_origin: None,
        resolved: ResolvedSource::default(),
        capabilities: Vec::new(),
        installed_path: Some("demo/1.0.0".to_string()),
        digest: digest.map(str::to_string),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    };
    let parse = |package: &LockedPackage| {
        Lockfile::parse(&serde_json::json!({ "version": 1, "packages": [package] }).to_string())
    };

    parse(&entry(Some(&format!("sha256:{}", "a".repeat(64))))).unwrap();
    let error = parse(&entry(Some("md5:abc"))).unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    let error = parse(&entry(Some(&format!("sha256:{}", "z".repeat(64))))).unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    let error = parse(&entry(None)).unwrap_err();
    assert!(error.to_string().contains("missing digest"), "{error}");

    let mut missing_path = entry(Some(&format!("sha256:{}", "a".repeat(64))));
    missing_path.installed_path = None;
    let error = parse(&missing_path).unwrap_err();
    assert!(
        error.to_string().contains("missing installed_path"),
        "{error}"
    );
    let mut missing_both = missing_path;
    missing_both.digest = None;
    let error = parse(&missing_both).unwrap_err();
    assert!(
        error.to_string().contains("missing installed_path")
            || error.to_string().contains("missing digest"),
        "{error}"
    );

    let generation_entry = |previous: PackageGeneration| {
        let mut package = entry(Some(&format!("sha256:{}", "a".repeat(64))));
        package.previous = Some(Box::new(previous));
        parse(&package)
    };
    let generation = || PackageGeneration {
        version: "0.9.0".to_string(),
        source: "local:/tmp/demo".to_string(),
        source_origin: None,
        resolved: ResolvedSource::default(),
        capabilities: Vec::new(),
        digest: Some(format!("sha256:{}", "b".repeat(64))),
        installed_path: Some("demo/0.9.0".to_string()),
        dependencies: Vec::new(),
        provenance: None,
    };
    generation_entry(generation()).unwrap();
    let mut missing_generation_digest = generation();
    missing_generation_digest.digest = None;
    let error = generation_entry(missing_generation_digest).unwrap_err();
    assert!(
        error.to_string().contains("previous generation")
            && error.to_string().contains("missing digest"),
        "{error}"
    );
    let mut missing_generation_path = generation();
    missing_generation_path.installed_path = None;
    let error = generation_entry(missing_generation_path).unwrap_err();
    assert!(
        error.to_string().contains("previous generation")
            && error.to_string().contains("missing installed_path"),
        "{error}"
    );

    let linked = |mutate: &dyn Fn(&mut LockedPackage)| {
        let mut package = LockedPackage {
            name: "linked".to_string(),
            version: "1.0.0".to_string(),
            source: "local:/tmp/linked".to_string(),
            source_origin: None,
            resolved: ResolvedSource::default(),
            capabilities: Vec::new(),
            installed_path: None,
            digest: None,
            dependencies: Vec::new(),
            linked: true,
            local_path: Some("/tmp/linked".to_string()),
            provenance: None,
            previous: None,
        };
        mutate(&mut package);
        parse(&package)
    };
    linked(&|_| {}).unwrap();
    let error = linked(&|p| p.local_path = None).unwrap_err();
    assert!(error.to_string().contains("local_path"), "{error}");
    let error = linked(&|p| p.local_path = Some("relative/path".to_string())).unwrap_err();
    assert!(error.to_string().contains("local_path"), "{error}");
    let error = linked(&|p| p.installed_path = Some("linked/1.0.0".to_string())).unwrap_err();
    assert!(error.to_string().contains("installed_path"), "{error}");
    let error = linked(&|p| p.digest = Some(format!("sha256:{}", "a".repeat(64)))).unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    let error = linked(&|p| p.source = "local:/tmp/other".to_string()).unwrap_err();
    assert!(error.to_string().contains("source"), "{error}");

    let mut non_linked_with_local = entry(Some(&format!("sha256:{}", "a".repeat(64))));
    non_linked_with_local.local_path = Some("/tmp/demo".to_string());
    let error = parse(&non_linked_with_local).unwrap_err();
    assert!(error.to_string().contains("local_path"), "{error}");
}
