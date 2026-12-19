mod support;

use std::fs;

use loom_core::ErrorKind;
use loom_packages::{
    Consent, InstallOptions, LinkOptions, Lockfile, PackageError, PackageManager, PackageScope,
};
use tempfile::TempDir;

use support::{local_spec, test_config, write_package, write_package_with_dependencies};

fn developer() -> LinkOptions {
    LinkOptions {
        developer_mode: true,
    }
}

#[test]
fn link_local_requires_developer_mode_and_project_trust() {
    let temp = TempDir::new().unwrap();
    let package = temp.path().join("source/demo");
    write_package(&package, "demo", "1.0.0", &["tool:register"]);
    let manager = PackageManager::new(test_config(temp.path()));

    let error = manager
        .link_local(
            PackageScope::User,
            "demo",
            &package,
            &LinkOptions::default(),
            &Consent::new(),
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Permission);
    assert!(error.to_string().contains("developer mode"), "{error}");
    assert!(!temp.path().join("config/packages.lock").exists());

    let error = manager
        .link_local(
            PackageScope::Project,
            "demo",
            &package,
            &developer(),
            &Consent::new(),
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Permission);
    assert!(error.to_string().contains("trusted project"), "{error}");
    assert!(!temp.path().join("workspace/.loom").exists());
}

#[test]
fn link_local_records_link_without_copying_files() {
    let temp = TempDir::new().unwrap();
    let package = temp.path().join("source/demo");
    write_package(&package, "demo", "1.0.0", &["tool:register"]);
    fs::write(package.join("extra.txt"), "live").unwrap();
    let canonical = fs::canonicalize(&package).unwrap();
    let manager = PackageManager::new(test_config(temp.path()));

    let locked = manager
        .link_local(
            PackageScope::User,
            "demo",
            &package,
            &developer(),
            &Consent::new(),
        )
        .unwrap();
    assert_eq!(locked.name, "demo");
    assert_eq!(locked.version, "1.0.0");
    assert!(locked.linked);
    assert_eq!(locked.local_path.as_deref(), canonical.to_str());
    assert_eq!(locked.source, format!("local:{}", canonical.display()));
    assert!(locked.installed_path.is_none());
    assert!(locked.digest.is_none());
    assert!(locked.dependencies.is_empty());
    assert_eq!(locked.capabilities, vec!["tool:register"]);
    assert!(!temp.path().join("config/packages/demo").exists());
    assert_eq!(
        manager.installed_dir_for(&locked, manager.user_package_dir()),
        canonical
    );
    assert_eq!(
        manager.installed_dirs(PackageScope::User).unwrap(),
        vec![canonical.clone()]
    );

    let lockfile = Lockfile::load(&temp.path().join("config/packages.lock")).unwrap();
    assert_eq!(lockfile.packages(), std::slice::from_ref(&locked));
    lockfile
        .verify_installed(manager.user_package_dir())
        .unwrap();

    // Editing the linked directory is immediately visible (no copy).
    fs::write(package.join("main.lua"), "-- edited in place\n").unwrap();
    assert_eq!(
        fs::read_to_string(canonical.join("main.lua")).unwrap(),
        "-- edited in place\n"
    );
    // Missing local path fails installed verification.
    fs::remove_dir_all(&package).unwrap();
    let error = lockfile
        .verify_installed(manager.user_package_dir())
        .unwrap_err();
    assert!(error.to_string().contains("does not exist"), "{error}");
}

#[tokio::test]
async fn linked_package_consent_update_rejection_and_unlink() {
    let temp = TempDir::new().unwrap();
    let package = temp.path().join("source/demo");
    write_package(&package, "demo", "1.0.0", &["tool:register"]);
    let manager = PackageManager::new(test_config(temp.path()));
    manager
        .link_local(
            PackageScope::User,
            "demo",
            &package,
            &developer(),
            &Consent::new(),
        )
        .unwrap();

    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.to_string().contains("linked"), "{error}");

    write_package(&package, "demo", "1.0.0", &["tool:register"]);
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&package),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.to_string().contains("linked"), "{error}");

    // Linking over an existing linked package with a new capability requires
    // exact consent. The previous installed package is still the old linked
    // directory, so a new source path with extra capabilities triggers it.
    let upgraded = temp.path().join("source/demo-upgraded");
    write_package(
        &upgraded,
        "demo",
        "1.0.0",
        &["tool:register", "session:write"],
    );
    let error = manager
        .link_local(
            PackageScope::User,
            "demo",
            &upgraded,
            &developer(),
            &Consent::new(),
        )
        .unwrap_err();
    match error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    let relinked = manager
        .link_local(
            PackageScope::User,
            "demo",
            &upgraded,
            &developer(),
            &Consent::new().approve(["session:write"]),
        )
        .unwrap();
    assert_eq!(
        relinked.capabilities,
        vec!["session:write", "tool:register"]
    );

    assert!(manager.unlink_local(PackageScope::User, "demo").unwrap());
    assert!(manager.list().unwrap().is_empty());
    assert!(package.join("manifest.toml").is_file());
    assert!(upgraded.join("manifest.toml").is_file());
    assert!(!manager.unlink_local(PackageScope::User, "demo").unwrap());
    assert!(!manager.unlink_local(PackageScope::User, "other").unwrap());
}

#[test]
fn linked_package_validates_dependencies_and_malformed_entries() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()));
    let app = temp.path().join("source/app");
    write_package_with_dependencies(&app, "app", "1.0.0", &[], &["missing"]);
    let error = manager
        .link_local(
            PackageScope::User,
            "app",
            &app,
            &developer(),
            &Consent::new(),
        )
        .unwrap_err();
    assert!(matches!(error, PackageError::MissingDependency { .. }));

    let base = temp.path().join("source/base");
    write_package(&base, "base", "1.0.0", &[]);
    manager
        .link_local(
            PackageScope::User,
            "base",
            &base,
            &developer(),
            &Consent::new(),
        )
        .unwrap();
    write_package_with_dependencies(&app, "app", "1.0.0", &[], &["base"]);
    let linked = manager
        .link_local(
            PackageScope::User,
            "app",
            &app,
            &developer(),
            &Consent::new(),
        )
        .unwrap();
    assert_eq!(linked.dependencies, vec!["base"]);

    // Name mismatch is rejected unless the argument names the same path.
    let mismatched = manager
        .link_local(
            PackageScope::User,
            "wrong",
            &base,
            &developer(),
            &Consent::new(),
        )
        .unwrap_err();
    assert!(
        mismatched.to_string().contains("expected package"),
        "{mismatched}"
    );
    manager
        .link_local(
            PackageScope::User,
            base.to_str().unwrap(),
            &base,
            &developer(),
            &Consent::new(),
        )
        .unwrap();

    let lockfile = Lockfile::load(&temp.path().join("config/packages.lock")).unwrap();
    let mut malformed = lockfile.clone();
    let entry = malformed.get_mut_for_test("app");
    entry.local_path = Some("relative".to_string());
    let error = malformed.to_json_string().unwrap_err();
    assert!(error.to_string().contains("local_path"), "{error}");
}

trait LockfileTestExt {
    fn get_mut_for_test(&mut self, name: &str) -> &mut loom_packages::LockedPackage;
}

impl LockfileTestExt for Lockfile {
    fn get_mut_for_test(&mut self, name: &str) -> &mut loom_packages::LockedPackage {
        self.packages
            .iter_mut()
            .find(|package| package.name == name)
            .unwrap()
    }
}
