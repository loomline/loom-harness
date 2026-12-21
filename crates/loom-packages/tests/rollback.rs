mod support;

use std::fs;

use loom_core::ErrorKind;
use loom_packages::{
    Consent, InstallOptions, LinkOptions, Lockfile, PackageError, PackageManager, PackageScope,
    package_tree_digest,
};
use tempfile::TempDir;

use support::{local_spec, test_config, write_package, write_package_with_dependencies};

fn manager(temp: &TempDir) -> PackageManager {
    PackageManager::new(test_config(temp.path()))
}

#[tokio::test]
async fn update_keeps_previous_and_rollback_toggles_generations() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    let first = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let first_digest = first.digest.clone().unwrap();
    assert_eq!(
        first_digest,
        package_tree_digest(&temp.path().join("config/packages/demo/1.0.0")).unwrap()
    );

    write_package(&source, "demo", "1.1.0", &["tool:register"]);
    let updated = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    let second_digest = updated[0].digest.clone().unwrap();
    assert_ne!(second_digest, first_digest);
    let previous = updated[0].previous.as_ref().expect("previous generation");
    assert_eq!(previous.version, "1.0.0");
    assert_eq!(previous.digest.as_deref(), Some(first_digest.as_str()));
    assert_eq!(previous.capabilities, vec!["tool:register"]);
    assert_eq!(previous.installed_path.as_deref(), Some("demo/1.0.0"));
    assert!(temp.path().join("config/packages/demo/1.0.0").is_dir());
    assert!(temp.path().join("config/packages/demo/1.1.0").is_dir());

    let lockfile = Lockfile::load(&temp.path().join("config/packages.lock")).unwrap();
    lockfile
        .verify_installed(manager.user_package_dir())
        .unwrap();

    let rolled = manager.rollback(PackageScope::User, "demo").unwrap();
    assert_eq!(rolled.version, "1.0.0");
    assert_eq!(rolled.digest.as_deref(), Some(first_digest.as_str()));
    assert_eq!(rolled.capabilities, vec!["tool:register"]);
    assert_eq!(rolled.installed_path.as_deref(), Some("demo/1.0.0"));
    let previous = rolled.previous.as_ref().expect("swapped previous");
    assert_eq!(previous.version, "1.1.0");
    assert_eq!(previous.digest.as_deref(), Some(second_digest.as_str()));
    assert_eq!(manager.list().unwrap()[0].version, "1.0.0");
    let lockfile = Lockfile::load(&temp.path().join("config/packages.lock")).unwrap();
    lockfile
        .verify_installed(manager.user_package_dir())
        .unwrap();

    let toggled = manager.rollback(PackageScope::User, "demo").unwrap();
    assert_eq!(toggled.version, "1.1.0");
    assert_eq!(toggled.digest.as_deref(), Some(second_digest.as_str()));
    assert_eq!(toggled.previous.as_ref().unwrap().version, "1.0.0");
    assert_eq!(
        manager
            .rollback(PackageScope::User, "demo")
            .unwrap()
            .version,
        "1.0.0"
    );
}

#[tokio::test]
async fn rollback_restores_capabilities_without_new_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    write_package(
        &source,
        "demo",
        "2.0.0",
        &["session:write", "tool:register"],
    );
    manager
        .update(
            PackageScope::User,
            Some("demo"),
            &Consent::new().approve(["session:write"]),
        )
        .await
        .unwrap();

    let rolled = manager.rollback(PackageScope::User, "demo").unwrap();
    assert_eq!(rolled.version, "1.0.0");
    assert_eq!(rolled.capabilities, vec!["tool:register"]);
    let again = manager.rollback(PackageScope::User, "demo").unwrap();
    assert_eq!(again.version, "2.0.0");
    assert_eq!(again.capabilities, vec!["session:write", "tool:register"]);
}

#[tokio::test]
async fn rollback_without_previous_or_with_damaged_generation_fails_closed() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &[]);
    let manager = manager(&temp);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let error = manager.rollback(PackageScope::User, "demo").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert!(
        error.to_string().contains("no previous generation"),
        "{error}"
    );

    write_package(&source, "demo", "1.1.0", &[]);
    manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();

    let old_dir = temp.path().join("config/packages/demo/1.0.0");
    fs::write(old_dir.join("main.lua"), "-- tampered\n").unwrap();
    let error = manager.rollback(PackageScope::User, "demo").unwrap_err();
    assert!(error.to_string().contains("digest mismatch"), "{error}");
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);

    fs::remove_dir_all(&old_dir).unwrap();
    let error = manager.rollback(PackageScope::User, "demo").unwrap_err();
    assert!(error.to_string().contains("1.0.0"), "{error}");
    assert_eq!(manager.list().unwrap()[0].version, "1.1.0");
}

#[tokio::test]
async fn rollback_unknown_and_linked_packages_fail_closed() {
    let temp = TempDir::new().unwrap();
    let manager = manager(&temp);
    let error = manager.rollback(PackageScope::User, "ghost").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);

    let package = temp.path().join("source/linked");
    write_package(&package, "linked", "1.0.0", &[]);
    manager
        .link_local(
            PackageScope::User,
            "linked",
            &package,
            &LinkOptions {
                developer_mode: true,
            },
            &Consent::new(),
        )
        .unwrap();
    let error = manager.rollback(PackageScope::User, "linked").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.to_string().contains("linked"), "{error}");
}

#[tokio::test]
async fn rollback_restores_dependencies_and_validates_graph() {
    let temp = TempDir::new().unwrap();
    let manager = manager(&temp);
    let base = temp.path().join("source/base");
    let app = temp.path().join("source/app");
    write_package(&base, "base", "1.0.0", &[]);
    write_package_with_dependencies(&app, "app", "1.0.0", &[], &["base"]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&base),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::User,
            &local_spec(&app),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package(&app, "app", "1.1.0", &[]);
    let updated = manager
        .update(PackageScope::User, Some("app"), &Consent::new())
        .await
        .unwrap();
    assert!(updated[0].dependencies.is_empty());
    assert_eq!(
        updated[0]
            .previous
            .as_ref()
            .unwrap()
            .dependencies
            .as_slice(),
        ["base"]
    );
    let rolled = manager.rollback(PackageScope::User, "app").unwrap();
    assert_eq!(rolled.version, "1.0.0");
    assert_eq!(rolled.dependencies, vec!["base"]);
    assert_eq!(
        rolled.previous.as_ref().unwrap().dependencies,
        Vec::<String>::new()
    );

    // Moving back to 1.1.0 (no dependency) allows removing base; rolling back
    // to the dependency-bearing generation must then fail without mutation.
    manager.rollback(PackageScope::User, "app").unwrap();
    manager.remove(PackageScope::User, "base").unwrap();
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();
    let error = manager.rollback(PackageScope::User, "app").unwrap_err();
    assert!(
        matches!(
            &error,
            PackageError::MissingDependency {
                package,
                dependency
            } if package == "app" && dependency == "base"
        ),
        "{error:?}"
    );
    assert_eq!(manager.list().unwrap()[0].version, "1.1.0");
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert!(temp.path().join("config/packages/app/1.1.0").is_dir());
}

#[tokio::test]
async fn rollback_validates_previous_capabilities_against_installed_manifest() {
    let temp = TempDir::new().unwrap();
    let manager = manager(&temp);
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    write_package(&source, "demo", "2.0.0", &["tool:register"]);
    manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();

    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();
    let mut document: serde_json::Value = serde_json::from_str(&old_lock).unwrap();
    let previous = document["packages"][0]["previous"].as_object_mut().unwrap();
    previous["capabilities"] = serde_json::json!(["session:write", "tool:register"]);
    fs::write(
        &lock_path,
        serde_json::to_string_pretty(&document).unwrap() + "\n",
    )
    .unwrap();

    let error = manager.rollback(PackageScope::User, "demo").unwrap_err();
    assert!(error.to_string().contains("capability mismatch"), "{error}");
    assert_eq!(manager.list().unwrap()[0].version, "2.0.0");
    assert_eq!(
        manager.list().unwrap()[0].capabilities,
        vec!["tool:register"]
    );
}

#[tokio::test]
async fn rollback_validates_previous_dependencies_against_installed_manifest() {
    let temp = TempDir::new().unwrap();
    let manager = manager(&temp);
    let source = temp.path().join("source/demo");
    let base = temp.path().join("source/base");
    write_package(&base, "base", "1.0.0", &[]);
    write_package_with_dependencies(&source, "demo", "1.0.0", &[], &["base"]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&base),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    write_package(&source, "demo", "2.0.0", &[]);
    manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();

    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();
    let mut document: serde_json::Value = serde_json::from_str(&old_lock).unwrap();
    let demo = document["packages"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|package| package["name"] == "demo")
        .unwrap();
    demo["previous"]
        .as_object_mut()
        .unwrap()
        .remove("dependencies");
    fs::write(
        &lock_path,
        serde_json::to_string_pretty(&document).unwrap() + "\n",
    )
    .unwrap();

    let error = manager.rollback(PackageScope::User, "demo").unwrap_err();
    assert!(error.to_string().contains("dependency mismatch"), "{error}");
    assert_eq!(
        manager
            .list()
            .unwrap()
            .iter()
            .find(|p| p.name == "demo")
            .unwrap()
            .version,
        "2.0.0"
    );
}
