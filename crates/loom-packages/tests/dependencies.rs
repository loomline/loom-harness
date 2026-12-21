mod support;

use std::fs;

use loom_core::ErrorKind;
use loom_packages::{
    Consent, InstallOptions, LinkOptions, LockedPackage, Lockfile, PackageError, PackageManager,
    PackageScope, ResolvedSource,
};
use tempfile::TempDir;

use support::{local_spec, test_config, write_package, write_package_with_dependencies};

fn package(
    name: &str,
    version: &str,
    version_segment: &str,
    dependencies: &[&str],
) -> LockedPackage {
    LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        source: format!("local:/tmp/{name}"),
        resolved: ResolvedSource::default(),
        capabilities: Vec::new(),
        installed_path: Some(format!("{name}/{version_segment}")),
        digest: Some(format!("sha256:{}", "b".repeat(64))),
        dependencies: dependencies.iter().map(|dep| dep.to_string()).collect(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    }
}

#[tokio::test]
async fn install_requires_declared_dependencies_across_scopes() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()).with_project_trusted(true));
    let app = temp.path().join("source/app");
    write_package_with_dependencies(&app, "app", "1.0.0", &[], &["base"]);

    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&app),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    match &error {
        PackageError::MissingDependency {
            package,
            dependency,
        } => {
            assert_eq!(package, "app");
            assert_eq!(dependency, "base");
        }
        other => panic!("expected MissingDependency, got {other:?}"),
    }
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(manager.list().unwrap().is_empty());
    assert!(!temp.path().join("config/packages.lock").exists());

    let base = temp.path().join("source/base");
    write_package(&base, "base", "1.0.0", &[]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&base),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&app),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.dependencies, vec!["base"]);

    // A project package may depend on a package from the user scope.
    let project_app = temp.path().join("source/project-app");
    write_package_with_dependencies(&project_app, "project-app", "1.0.0", &[], &["base"]);
    let locked = manager
        .install(
            PackageScope::Project,
            &local_spec(&project_app),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.dependencies, vec!["base"]);
}

#[tokio::test]
async fn update_adding_missing_dependency_fails_without_mutation() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &[]);
    let manager = PackageManager::new(test_config(temp.path()));
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();

    fs::remove_dir_all(&source).unwrap();
    write_package_with_dependencies(&source, "demo", "1.1.0", &[], &["missing"]);
    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    assert!(
        matches!(error, PackageError::MissingDependency { .. }),
        "{error:?}"
    );
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert!(!temp.path().join("config/packages/demo/1.1.0").exists());
}

#[test]
fn dependency_order_is_deterministic_and_missing_or_cycles_fail_closed() {
    let mut lockfile = Lockfile::new();
    lockfile.upsert(package("delta", "1.0.0", "1.0.0", &["charlie"]));
    lockfile.upsert(package("charlie", "1.0.0", "1.0.0", &["alpha", "bravo"]));
    lockfile.upsert(package("bravo", "1.0.0", "1.0.0", &[]));
    lockfile.upsert(package("alpha", "1.0.0", "1.0.0", &[]));
    lockfile.upsert(package("echo", "1.0.0", "1.0.0", &[]));
    let order = lockfile.resolve_dependency_order().unwrap();
    assert_eq!(order, vec!["alpha", "bravo", "charlie", "delta", "echo"]);
    assert_eq!(lockfile.resolve_dependency_order().unwrap(), order);
    lockfile.validate_dependencies().unwrap();

    let mut missing = Lockfile::new();
    missing.upsert(package("app", "1.0.0", "1.0.0", &["absent"]));
    let error = missing.validate_dependencies().unwrap_err();
    assert!(matches!(
        error,
        PackageError::MissingDependency {
            package,
            dependency
        } if package == "app" && dependency == "absent"
    ));
    assert!(matches!(
        missing.resolve_dependency_order().unwrap_err(),
        PackageError::MissingDependency { .. }
    ));

    let mut cycle = Lockfile::new();
    cycle.upsert(package("alpha", "1.0.0", "1.0.0", &["bravo"]));
    cycle.upsert(package("bravo", "1.0.0", "1.0.0", &["alpha"]));
    let error = cycle.resolve_dependency_order().unwrap_err();
    match error {
        PackageError::DependencyCycle { packages } => {
            assert_eq!(packages, vec!["alpha", "bravo"]);
        }
        other => panic!("expected DependencyCycle, got {other:?}"),
    }
    assert!(matches!(
        cycle.validate_dependencies().unwrap_err(),
        PackageError::DependencyCycle { .. }
    ));
    let error = Lockfile::parse(
        &serde_json::json!({
            "version": 1,
            "packages": [
                package("alpha", "1.0.0", "1.0.0", &["bravo"]),
                package("bravo", "1.0.0", "1.0.0", &["alpha"])
            ]
        })
        .to_string(),
    )
    .unwrap_err();
    assert!(matches!(error, PackageError::DependencyCycle { .. }));
}

#[tokio::test]
async fn cross_scope_dependency_cycle_is_rejected() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()).with_project_trusted(true));
    let user_source = temp.path().join("source/userpkg");
    let project_source = temp.path().join("source/projpkg");
    write_package(&user_source, "userpkg", "1.0.0", &[]);
    write_package(&project_source, "projpkg", "1.0.0", &[]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&user_source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::Project,
            &local_spec(&project_source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package_with_dependencies(&user_source, "userpkg", "1.1.0", &[], &["projpkg"]);
    manager
        .update(PackageScope::User, Some("userpkg"), &Consent::new())
        .await
        .unwrap();

    let project_lock_path = temp.path().join("workspace/.loom/packages.lock");
    let old_project_lock = fs::read_to_string(&project_lock_path).unwrap();
    write_package_with_dependencies(&project_source, "projpkg", "1.1.0", &[], &["userpkg"]);
    let error = manager
        .update(PackageScope::Project, Some("projpkg"), &Consent::new())
        .await
        .unwrap_err();
    assert!(
        matches!(error, PackageError::DependencyCycle { .. }),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(&project_lock_path).unwrap(),
        old_project_lock
    );
    assert!(
        !temp
            .path()
            .join("workspace/.loom/packages/projpkg/1.1.0")
            .exists()
    );
}

#[tokio::test]
async fn remove_validates_dependency_graph_before_mutating_scope() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()));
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
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();

    let error = manager.remove(PackageScope::User, "base").unwrap_err();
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
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert!(temp.path().join("config/packages/base/1.0.0").is_dir());
    assert_eq!(manager.list().unwrap().len(), 2);

    // Removing the dependent first leaves a valid graph.
    manager.remove(PackageScope::User, "app").unwrap();
    manager.remove(PackageScope::User, "base").unwrap();
    assert!(manager.list().unwrap().is_empty());
}

#[tokio::test]
async fn remove_rejects_breaking_cross_scope_dependencies() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()).with_project_trusted(true));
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
            PackageScope::Project,
            &local_spec(&app),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let user_lock = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&user_lock).unwrap();

    let error = manager.remove(PackageScope::User, "base").unwrap_err();
    assert!(matches!(error, PackageError::MissingDependency { .. }));
    assert_eq!(fs::read_to_string(&user_lock).unwrap(), old_lock);
    assert!(temp.path().join("config/packages/base/1.0.0").is_dir());
}

#[cfg(unix)]
#[tokio::test]
async fn unlink_validates_dependency_graph_before_saving() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()));
    let base = temp.path().join("source/base");
    let app = temp.path().join("source/app");
    write_package(&base, "base", "1.0.0", &[]);
    write_package_with_dependencies(&app, "app", "1.0.0", &[], &["base"]);
    manager
        .link_local(
            PackageScope::User,
            "base",
            &base,
            &LinkOptions::new().with_developer_mode(true),
            &Consent::new(),
        )
        .unwrap();
    manager
        .install(
            PackageScope::User,
            &local_spec(&app),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();

    let error = manager
        .unlink_local(PackageScope::User, "base")
        .unwrap_err();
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
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert!(manager.list().unwrap().iter().any(|p| p.name == "base"));

    manager.remove(PackageScope::User, "app").unwrap();
    assert!(manager.unlink_local(PackageScope::User, "base").unwrap());
    assert!(manager.list().unwrap().is_empty());
}
