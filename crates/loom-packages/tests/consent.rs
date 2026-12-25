mod support;

use std::fs;
use std::time::Duration;

use loom_layout::WorkspaceLayout;
use loom_packages::{
    Consent, InstallOptions, PackageConfig, PackageError, PackageManager, PackageScope,
};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use support::{TarEntry, local_spec, sha256_hex, tar_gz, test_config, write_package};

fn manager(temp: &TempDir) -> PackageManager {
    let layout = WorkspaceLayout::new(temp.path().join("workspace"), ".loom")
        .with_config_dir(temp.path().join("config"));
    PackageManager::new(PackageConfig::from_layout(&layout).unwrap())
}

fn package_dir(temp: &TempDir, name: &str, version: &str) -> std::path::PathBuf {
    temp.path().join("config/packages").join(name).join(version)
}

fn lock_text(temp: &TempDir) -> String {
    fs::read_to_string(temp.path().join("config/packages.lock")).unwrap()
}

#[tokio::test]
async fn update_adding_capability_requires_consent_and_succeeds_with_it() {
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

    // Publish a new version that also requests `session:write`.
    write_package(
        &source,
        "demo",
        "1.1.0",
        &["tool:register", "session:write"],
    );

    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    match &error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, &vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert_eq!(error.kind(), loom_core::ErrorKind::Permission);

    // Existing install and lockfile are untouched.
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.1.0").exists());
    let listed = manager.list().unwrap();
    assert_eq!(listed[0].version, "1.0.0");
    assert_eq!(listed[0].capabilities, vec!["tool:register"]);
    let old_lock = lock_text(&temp);

    // Partial approval (wrong token) still fails closed.
    let error = manager
        .update(
            PackageScope::User,
            Some("demo"),
            &Consent::new().approve(["other:capability"]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, PackageError::ConsentRequired { .. }));
    assert_eq!(lock_text(&temp), old_lock);

    // Approving the added token succeeds and records the new grant.
    let updated = manager
        .update(
            PackageScope::User,
            Some("demo"),
            &Consent::new().approve(["session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    assert_eq!(
        updated[0].capabilities,
        vec!["session:write", "tool:register"]
    );
    assert!(package_dir(&temp, "demo", "1.1.0").is_dir());
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    let lock = fs::read_to_string(temp.path().join("config/packages.lock")).unwrap();
    assert!(lock.contains("\"1.1.0\""));
    assert!(lock.contains("session:write"));
}

#[tokio::test]
async fn update_without_new_capabilities_succeeds_without_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(
        &source,
        "demo",
        "1.0.0",
        &["tool:register", "session:write"],
    );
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
        "1.1.0",
        &["session:write", "tool:register"],
    );
    let updated = manager
        .update(PackageScope::User, None, &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    assert!(package_dir(&temp, "demo", "1.1.0").is_dir());
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());

    // Removing a capability also needs no consent and shrinks the grant.
    write_package(&source, "demo", "1.2.0", &["tool:register"]);
    let updated = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated[0].capabilities, vec!["tool:register"]);
    assert!(package_dir(&temp, "demo", "1.2.0").is_dir());
    assert!(package_dir(&temp, "demo", "1.1.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.0.0").exists());
}

#[tokio::test]
async fn install_over_existing_lock_entry_requires_consent_for_added_caps() {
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
        &["tool:register", "command:register", "session:write"],
    );
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    match error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(
                added,
                vec!["command:register".to_string(), "session:write".to_string()]
            );
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "2.0.0").exists());

    // Approving only one of the two added tokens still fails closed.
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new().approve_added_capabilities(["session:write"]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, PackageError::ConsentRequired { .. }));

    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new()
                .approve_added_capabilities(["command:register", "session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "2.0.0");
    assert_eq!(
        locked.capabilities,
        vec!["command:register", "session:write", "tool:register"]
    );
    assert!(package_dir(&temp, "demo", "2.0.0").is_dir());
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert_eq!(manager.list().unwrap().len(), 1);
}

#[tokio::test]
async fn lockfile_capabilities_are_not_trusted_as_consent_baseline() {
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

    // Tamper with the lockfile to claim a wider grant than the installed
    // manifest actually requested.
    let lockfile_path = temp.path().join("config/packages.lock");
    let text = fs::read_to_string(&lockfile_path).unwrap();
    assert!(text.contains("tool:register"));
    fs::write(
        &lockfile_path,
        text.replace("tool:register", "session:write\",\"tool:register"),
    )
    .unwrap();
    write_package(
        &source,
        "demo",
        "1.1.0",
        &["tool:register", "session:write"],
    );

    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    match error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.1.0").exists());
}

#[tokio::test]
async fn missing_installed_directory_fails_update_before_mutation() {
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
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();
    fs::remove_dir_all(package_dir(&temp, "demo", "1.0.0")).unwrap();
    write_package(&source, "demo", "1.1.0", &["tool:register"]);

    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), loom_core::ErrorKind::Config);
    assert!(error.to_string().contains("does not exist"), "{error}");
    assert!(!package_dir(&temp, "demo", "1.1.0").exists());
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
}

#[tokio::test]
async fn concurrent_install_revalidates_consent_at_commit() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let archive = tar_gz(&[
        TarEntry::File(
            "manifest.toml",
            b"name = \"demo\"\nversion = \"2.0.0\"\nrequires = [\"session:write\", \"tool:register\"]\n",
        ),
        TarEntry::File("main.lua", b"-- demo 2.0.0\n"),
    ]);
    let archive_sha = sha256_hex(&archive);
    Mock::given(method("GET"))
        .and(path("/demo-2.0.0.tar.gz"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(300))
                .set_body_bytes(archive),
        )
        .mount(&server)
        .await;

    // Start the slow HTTP install; its prepared baseline sees no prior install.
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager_config = test_config(temp.path());
    let slow_manager = PackageManager::new(manager_config.clone());
    let fast_manager = PackageManager::new(manager_config);

    // Install 1.0.0 while the 2.0.0 HTTP download is in flight.
    let slow_url = format!("{}/demo-2.0.0.tar.gz", server.uri());
    let slow_spec = format!("{slow_url}#sha256={archive_sha}");
    let slow_install = tokio::spawn(async move {
        slow_manager
            .install(PackageScope::User, &slow_spec, &InstallOptions::new())
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let fast = fast_manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(fast.name, "demo");
    assert_eq!(fast.version, "1.0.0");

    let result = slow_install.await.unwrap();
    let error = result.expect_err("2.0.0 adds session:write before 1.0.0 was granted");
    match error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "2.0.0").exists());
    let listed = manager(&temp).list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].version, "1.0.0");
}

#[tokio::test]
async fn fresh_install_auto_grants_without_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/fresh");
    write_package(&source, "fresh", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new().with_consent(Consent::new()),
        )
        .await
        .unwrap();
    assert_eq!(locked.capabilities, vec!["tool:register"]);
}

#[tokio::test]
async fn multi_package_update_is_atomic_and_consents_to_the_union() {
    let temp = TempDir::new().unwrap();
    let source_a = temp.path().join("source/alpha");
    let source_b = temp.path().join("source/beta");
    write_package(&source_a, "alpha", "1.0.0", &["tool:register"]);
    write_package(&source_b, "beta", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    for source in [&source_a, &source_b] {
        manager
            .install(
                PackageScope::User,
                &local_spec(source),
                &InstallOptions::new(),
            )
            .await
            .unwrap();
    }
    write_package(
        &source_a,
        "alpha",
        "1.1.0",
        &["command:register", "tool:register"],
    );
    write_package(
        &source_b,
        "beta",
        "1.1.0",
        &["session:write", "tool:register"],
    );
    let old_lock = lock_text(&temp);

    // Neither package is committed before the union of added capabilities is
    // approved.
    let error = manager
        .update(PackageScope::User, None, &Consent::new())
        .await
        .unwrap_err();
    match error {
        PackageError::ConsentRequired { added } => assert_eq!(
            added,
            vec!["command:register".to_string(), "session:write".to_string()]
        ),
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    for name in ["alpha", "beta"] {
        assert!(package_dir(&temp, name, "1.0.0").is_dir());
        assert!(!package_dir(&temp, name, "1.1.0").exists());
    }
    assert_eq!(lock_text(&temp), old_lock);

    // Approving only one package's added token still fails without changing
    // either package.
    let error = manager
        .update(
            PackageScope::User,
            None,
            &Consent::new().approve(["session:write"]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, PackageError::ConsentRequired { .. }));
    assert_eq!(lock_text(&temp), old_lock);
    assert!(!package_dir(&temp, "alpha", "1.1.0").exists());

    let updated = manager
        .update(
            PackageScope::User,
            None,
            &Consent::new().approve(["command:register", "session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(updated.len(), 2);
    assert_eq!(updated[0].name, "alpha");
    assert_eq!(updated[0].version, "1.1.0");
    assert_eq!(updated[1].name, "beta");
    assert_eq!(updated[1].version, "1.1.0");
    for name in ["alpha", "beta"] {
        assert!(package_dir(&temp, name, "1.1.0").is_dir());
        assert!(package_dir(&temp, name, "1.0.0").is_dir());
    }
}

#[tokio::test]
async fn multi_package_update_failure_leaves_all_packages_unchanged() {
    let temp = TempDir::new().unwrap();
    let source_a = temp.path().join("source/alpha");
    let source_b = temp.path().join("source/beta");
    write_package(&source_a, "alpha", "1.0.0", &["tool:register"]);
    write_package(&source_b, "beta", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    for source in [&source_a, &source_b] {
        manager
            .install(
                PackageScope::User,
                &local_spec(source),
                &InstallOptions::new(),
            )
            .await
            .unwrap();
    }
    write_package(&source_a, "alpha", "1.1.0", &["tool:register"]);
    fs::write(
        source_b.join("manifest.toml"),
        "name = \"beta\"\nversion = \"1.1.0\"\napi_version = \"99\"\n",
    )
    .unwrap();
    let old_lock = lock_text(&temp);

    let error = manager
        .update(PackageScope::User, None, &Consent::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("extension API"), "{error}");
    assert!(package_dir(&temp, "alpha", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "alpha", "1.1.0").exists());
    assert!(package_dir(&temp, "beta", "1.0.0").is_dir());
    assert_eq!(lock_text(&temp), old_lock);
}

#[cfg(unix)]
#[tokio::test]
async fn multi_package_update_lockfile_failure_rolls_back_directory_swaps() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let source_a = temp.path().join("source/alpha");
    let source_b = temp.path().join("source/beta");
    write_package(&source_a, "alpha", "1.0.0", &["tool:register"]);
    write_package(&source_b, "beta", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    for source in [&source_a, &source_b] {
        manager
            .install(
                PackageScope::User,
                &local_spec(source),
                &InstallOptions::new(),
            )
            .await
            .unwrap();
    }
    write_package(&source_a, "alpha", "1.1.0", &["tool:register"]);
    write_package(&source_b, "beta", "1.1.0", &["tool:register"]);
    let config_dir = temp.path().join("config");
    let old_lock = lock_text(&temp);

    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let result = manager
        .update(PackageScope::User, None, &Consent::new())
        .await;
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        result.is_err(),
        "lockfile save must fail in a read-only directory"
    );
    for name in ["alpha", "beta"] {
        assert!(package_dir(&temp, name, "1.0.0").is_dir(), "{name}");
        assert!(!package_dir(&temp, name, "1.1.0").exists(), "{name}");
    }
    assert_eq!(lock_text(&temp), old_lock);
    let listed = manager.list().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|package| package.version == "1.0.0"));
}

#[tokio::test]
async fn install_over_existing_directory_without_lockfile_requires_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(
        &source,
        "demo",
        "1.0.0",
        &["tool:register", "session:write"],
    );
    let existing = package_dir(&temp, "demo", "1.0.0");
    write_package(&existing, "demo", "1.0.0", &["tool:register"]);
    assert!(!temp.path().join("config/packages.lock").exists());

    let manager = manager(&temp);
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    match &error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, &vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    let manifest = fs::read_to_string(existing.join("manifest.toml")).unwrap();
    assert!(!manifest.contains("session:write"));
    assert!(!temp.path().join("config/packages.lock").exists());
}

#[tokio::test]
async fn install_over_older_directory_without_lockfile_requires_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(
        &source,
        "demo",
        "2.0.0",
        &["tool:register", "session:write"],
    );
    let older = package_dir(&temp, "demo", "1.0.0");
    write_package(&older, "demo", "1.0.0", &["tool:register"]);
    assert!(!temp.path().join("config/packages.lock").exists());

    let manager = manager(&temp);
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    match &error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, &vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert!(older.is_dir());

    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new().with_consent(Consent::new().approve(["session:write"])),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "2.0.0");
    assert!(package_dir(&temp, "demo", "2.0.0").is_dir());
    assert!(
        older.exists(),
        "the superseded version directory is kept for rollback"
    );
}

#[tokio::test]
async fn update_adding_mcp_register_requires_explicit_host_support_and_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/mcp_pkg");
    write_package(&source, "mcp_pkg", "1.0.0", &["tool:register"]);
    let layout = WorkspaceLayout::new(temp.path().join("workspace"), ".loom")
        .with_config_dir(temp.path().join("config"));
    let mut config = PackageConfig::from_layout(&layout).unwrap();
    let default_manager = PackageManager::new(config.clone());
    default_manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    // Upgrading to require `mcp:register` fails closed on default host capabilities.
    write_package(
        &source,
        "mcp_pkg",
        "1.1.0",
        &["tool:register", loom_ext::abi::MCP_REGISTER],
    );
    let unsupported = default_manager
        .update(PackageScope::User, Some("mcp_pkg"), &Consent::accept_all())
        .await
        .unwrap_err();
    assert!(
        unsupported
            .to_string()
            .contains(loom_ext::abi::MCP_REGISTER),
        "{unsupported}"
    );

    // Even when the host opts in to `mcp:register`, upgrading requires explicit consent.
    config.host_capabilities = config
        .host_capabilities
        .with_capability(loom_ext::abi::MCP_REGISTER);
    let opt_in_manager = PackageManager::new(config);
    let consent_err = opt_in_manager
        .update(PackageScope::User, Some("mcp_pkg"), &Consent::new())
        .await
        .unwrap_err();
    match consent_err {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, vec![loom_ext::abi::MCP_REGISTER.to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }

    let updated = opt_in_manager
        .update(
            PackageScope::User,
            Some("mcp_pkg"),
            &Consent::new().approve([loom_ext::abi::MCP_REGISTER]),
        )
        .await
        .unwrap();
    assert_eq!(updated[0].version, "1.1.0");
    assert!(
        updated[0]
            .capabilities
            .contains(&loom_ext::abi::MCP_REGISTER.to_string())
    );
}
