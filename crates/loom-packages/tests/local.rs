mod support;

use std::fs;
use std::os::unix::fs::symlink;

use loom_core::ErrorKind;
use loom_ext::abi::HostCapabilities;
use loom_layout::WorkspaceLayout;
use loom_packages::{
    InstallOptions, Lockfile, PackageConfig, PackageManager, PackageScope, SourceSpec,
};
use tempfile::TempDir;

use support::{
    dir_entries, local_spec, sha256_hex, test_config, write_package, write_package_with,
};

fn manager(temp: &TempDir) -> PackageManager {
    PackageManager::new(test_config(temp.path()))
}

#[tokio::test]
async fn local_install_lockfile_roundtrip_list_remove() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(
        &source,
        "demo",
        "1.0.0",
        &["tool:register", "session:write"],
    );
    let manager = manager(&temp);

    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "demo");
    assert_eq!(locked.version, "1.0.0");
    assert_eq!(locked.source, local_spec(&source));
    assert!(locked.resolved.is_empty());
    assert_eq!(locked.capabilities, vec!["session:write", "tool:register"]);
    assert_eq!(locked.installed_path.as_deref(), Some("demo/1.0.0"));

    let installed = manager.user_package_dir().join("demo").join("1.0.0");
    assert!(installed.join("manifest.toml").is_file());
    assert!(installed.join("main.lua").is_file());
    assert_eq!(
        fs::read_to_string(installed.join("main.lua")).unwrap(),
        "-- demo 1.0.0\n"
    );

    let lock_path = temp.path().join("config/packages.lock");
    assert!(lock_path.is_file());
    let lockfile = Lockfile::load(&lock_path).unwrap();
    assert_eq!(lockfile.packages(), std::slice::from_ref(&locked));

    let listed = manager.list().unwrap();
    assert_eq!(listed, vec![locked.clone()]);
    assert_eq!(manager.list_scope(PackageScope::User).unwrap(), listed);
    assert_eq!(
        manager.installed_dirs(PackageScope::User).unwrap(),
        vec![installed.clone()]
    );

    // Plain path source also works.
    let plain_dir = temp.path().join("source/plain");
    write_package(&plain_dir, "plain", "0.1.0", &[]);
    let plain = manager
        .install(
            PackageScope::User,
            plain_dir.to_str().unwrap(),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(plain.name, "plain");
    assert_eq!(plain.source, local_spec(&plain_dir));
    assert_eq!(manager.list().unwrap().len(), 2);

    let removed = manager.remove(PackageScope::User, "demo").unwrap();
    assert_eq!(removed.name, "demo");
    assert!(!temp.path().join("config/packages/demo").exists());
    let listed = manager.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "plain");

    let error = manager.remove(PackageScope::User, "demo").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

#[tokio::test]
async fn reinstall_replaces_atomically_and_failed_install_leaves_old_state() {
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
    let installed = temp.path().join("config/packages/demo/1.0.0");
    let lock_path = temp.path().join("config/packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();

    // A broken source package with the same name/version must not clobber the
    // existing install or lockfile.
    fs::write(
        source.join("manifest.toml"),
        "name = \"demo\"\nversion = \"1.0.0\"\napi_version = \"99\"\n",
    )
    .unwrap();
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("extension API"));
    assert_eq!(
        fs::read_to_string(installed.join("main.lua")).unwrap(),
        "-- demo 1.0.0\n"
    );
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert_eq!(
        dir_entries(&temp.path().join("config/packages"))
            .into_iter()
            .filter(|name| name != ".packages.lock.flock")
            .collect::<Vec<_>>(),
        vec!["demo"]
    );

    // Reinstalling the same version from changed source replaces the
    // installed tree and records the new digest.
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    fs::write(source.join("main.lua"), "-- fresh\n").unwrap();
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(installed.join("main.lua")).unwrap(),
        "-- fresh\n"
    );
    assert_eq!(manager.list().unwrap().len(), 1);
    assert_eq!(
        dir_entries(&temp.path().join("config/packages/demo")),
        vec!["1.0.0"]
    );
}

#[tokio::test]
async fn rejects_symlinks_and_missing_manifest_in_local_package() {
    let temp = TempDir::new().unwrap();
    let manager = manager(&temp);

    let source = temp.path().join("source/symlinked");
    write_package(&source, "symlinked", "1.0.0", &[]);
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, "secret").unwrap();
    symlink(&outside, source.join("link.txt")).unwrap();
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("symlink"));
    assert!(!temp.path().join("config/packages.lock").exists());
    assert!(manager.list().unwrap().is_empty());

    let missing = temp.path().join("source/missing");
    fs::create_dir_all(&missing).unwrap();
    fs::write(missing.join("main.lua"), "-- no manifest\n").unwrap();
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&missing),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("manifest.toml"));

    let link_source = temp.path().join("source/link-source");
    symlink(&missing, &link_source).unwrap();
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&link_source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("symlink"));
}

#[tokio::test]
async fn rejects_api_version_entry_sha_and_missing_host_capability() {
    let temp = TempDir::new().unwrap();
    let manager = manager(&temp);

    let bad_api = temp.path().join("source/bad-api");
    write_package_with(
        &bad_api,
        "bad-api",
        "1.0.0",
        &[],
        Some("2"),
        None,
        "main.lua",
    );
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&bad_api),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("requires extension API"));

    let bad_sha = temp.path().join("source/bad-sha");
    write_package_with(
        &bad_sha,
        "bad-sha",
        "1.0.0",
        &[],
        None,
        Some(&"0".repeat(64)),
        "main.lua",
    );
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&bad_sha),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("sha256 mismatch"));

    let good_sha = temp.path().join("source/good-sha");
    let entry_bytes = b"-- good-sha 1.0.0\n";
    write_package_with(
        &good_sha,
        "good-sha",
        "1.0.0",
        &[],
        None,
        Some(&sha256_hex(entry_bytes)),
        "main.lua",
    );
    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&good_sha),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "good-sha");

    let needs_cap = temp.path().join("source/needs-cap");
    write_package(&needs_cap, "needs-cap", "1.0.0", &["tool:custom"]);
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&needs_cap),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing requirement: tool:custom")
    );

    // A host that advertises the non-standard capability requires explicit
    // consent on first install and accepts the package once consented.
    let host = HostCapabilities::new().with_tools(["custom"]);
    let manager = PackageManager::new(test_config(temp.path()).with_host_capabilities(host));
    let consent_err = manager
        .install(
            PackageScope::User,
            &local_spec(&needs_cap),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            consent_err,
            loom_packages::PackageError::ConsentRequired { ref added } if added == &vec!["tool:custom".to_string()]
        ),
        "expected ConsentRequired for tool:custom, got {consent_err:?}"
    );
    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&needs_cap),
            &InstallOptions::new().approve_added_capabilities(["tool:custom"]),
        )
        .await
        .unwrap();
    assert_eq!(locked.capabilities, vec!["tool:custom"]);
}

#[tokio::test]
async fn project_scope_fails_closed_without_trust() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/proj");
    write_package(&source, "proj", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);

    let error = manager
        .install(
            PackageScope::Project,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Permission);
    assert!(error.to_string().contains("trusted project"));
    assert!(manager.project_package_dir().is_err());
    assert!(manager.list_scope(PackageScope::Project).is_err());
    assert!(
        manager
            .update(PackageScope::Project, None, &Default::default())
            .await
            .is_err()
    );
    assert!(manager.remove(PackageScope::Project, "proj").is_err());
    assert!(!temp.path().join("workspace/.loom").exists());
    // list() ignores the untrusted project scope for read-only listing.
    assert!(manager.list().unwrap().is_empty());

    let trusted = PackageManager::new(test_config(temp.path()).with_project_trusted(true));
    let locked = trusted
        .install(
            PackageScope::Project,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "proj");
    let project_dir = temp.path().join("workspace/.loom/packages");
    assert_eq!(trusted.project_package_dir().unwrap(), project_dir);
    assert!(project_dir.join("proj/1.0.0/manifest.toml").is_file());
    assert!(temp.path().join("workspace/.loom/packages.lock").is_file());
    assert_eq!(trusted.list().unwrap().len(), 1);
}

#[tokio::test]
async fn custom_state_dir_name_is_used_for_project_packages_and_lockfile() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/proj");
    write_package(&source, "proj", "1.0.0", &["tool:register"]);
    let layout = WorkspaceLayout::new(temp.path().join("workspace"), ".custom")
        .with_config_dir(temp.path().join("config"));
    let manager = PackageManager::new(
        PackageConfig::from_layout(&layout)
            .unwrap()
            .with_project_trusted(true),
    );
    let locked = manager
        .install(
            PackageScope::Project,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "proj");
    let project_root = temp.path().join("workspace/.custom/packages");
    assert_eq!(manager.project_package_dir().unwrap(), project_root);
    assert!(project_root.join("proj/1.0.0/manifest.toml").is_file());
    assert!(
        temp.path()
            .join("workspace/.custom/packages.lock")
            .is_file()
    );
    assert!(!temp.path().join("workspace/.loom").exists());
}

#[test]
fn from_layout_allows_project_only_when_user_config_dir_absent() {
    let layout = WorkspaceLayout::new("/tmp/loom-pkg-ws", ".custom");
    let config = PackageConfig::from_layout(&layout)
        .unwrap()
        .with_project_trusted(true);
    let manager = PackageManager::new(config);
    assert_eq!(
        manager.project_package_dir().unwrap(),
        std::path::Path::new("/tmp/loom-pkg-ws/.custom/packages")
    );
    let error = manager.try_user_package_dir().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.to_string().contains("user config directory"));
}

#[tokio::test]
async fn local_source_containing_project_package_root_is_rejected() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    write_package(&workspace, "workspace-pkg", "1.0.0", &[]);
    let manager = PackageManager::new(test_config(temp.path()).with_project_trusted(true));

    let error = manager
        .install(
            PackageScope::Project,
            &local_spec(&workspace),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
    assert!(error.to_string().contains("staging"), "{error:?}");
    assert!(manager.list().unwrap().is_empty());
    let root = workspace.join(".loom/packages");
    if root.exists() {
        assert!(
            dir_entries(&root).is_empty(),
            "staging residue: {:?}",
            dir_entries(&root)
        );
    }
    assert!(!workspace.join(".loom/packages.lock").exists());
}

#[test]
fn source_spec_parsing_and_validation() {
    let local = SourceSpec::parse("local:/tmp/pkg").unwrap();
    assert_eq!(local.canonical_string(), "local:/tmp/pkg");
    assert_eq!(
        SourceSpec::parse("/tmp/plain").unwrap(),
        local_with_path("/tmp/plain")
    );

    let git = SourceSpec::parse("git+https://example.invalid/repo.git#main").unwrap();
    assert_eq!(
        git.canonical_string(),
        "git+https://example.invalid/repo.git#main"
    );
    assert!(matches!(
        git,
        SourceSpec::Git {
            reference: Some(_),
            ..
        }
    ));

    let archive_bytes = b"archive";
    let sha = sha256_hex(archive_bytes);
    let http =
        SourceSpec::parse(&format!("https://example.invalid/pkg.tar.gz#sha256={sha}")).unwrap();
    match http {
        SourceSpec::Http { url, sha256 } => {
            assert_eq!(url, "https://example.invalid/pkg.tar.gz");
            assert_eq!(sha256.as_deref(), Some(sha.as_str()));
        }
        other => panic!("expected http spec, got {other:?}"),
    }

    assert!(SourceSpec::parse("").is_err());
    assert!(SourceSpec::parse("git+").is_err());
    assert!(SourceSpec::parse("git+https://example.invalid/repo#-oops").is_err());
    assert!(SourceSpec::parse("git+https://example.invalid/repo#a b").is_err());
    // URLs must not be usable as git options.
    assert!(SourceSpec::parse("git+--separate-git-dir=/tmp/evil").is_err());
    assert!(SourceSpec::parse("git+--upload-pack=evil#main").is_err());
    assert!(SourceSpec::parse("git+https://example.invalid/repo\n#main").is_err());
    assert!(SourceSpec::parse("git+https://example.invalid/repo\u{0}").is_err());
    assert!(SourceSpec::parse("https://example.invalid/pkg.tar.gz#other").is_err());
    assert!(SourceSpec::parse("https://example.invalid/pkg.tar.gz#sha256=xyz").is_err());
}

fn local_with_path(path: &str) -> SourceSpec {
    match SourceSpec::parse(path).unwrap() {
        spec @ SourceSpec::Local { .. } => spec,
        other => panic!("expected local path, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn failed_lockfile_save_restores_removed_package_directory() {
    use std::os::unix::fs::PermissionsExt;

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
    let config_dir = temp.path().join("config");
    let installed = config_dir.join("packages/demo/1.0.0");
    let lock_path = config_dir.join("packages.lock");
    let old_lock = fs::read_to_string(&lock_path).unwrap();

    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let result = manager.remove(PackageScope::User, "demo");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        result.is_err(),
        "lockfile save must fail in a read-only directory"
    );
    assert!(installed.join("manifest.toml").is_file());
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), old_lock);
    assert_eq!(manager.list().unwrap().len(), 1);
}

#[test]
fn manager_reports_malformed_lockfile_before_mutation() {
    let temp = TempDir::new().unwrap();
    let config_dir = temp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("packages.lock"), "{ not json").unwrap();
    let manager = manager(&temp);
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &[]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let error = runtime
        .block_on(manager.install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        ))
        .unwrap_err();
    assert!(error.to_string().contains("invalid package lockfile"));
    assert_eq!(
        fs::read_to_string(config_dir.join("packages.lock")).unwrap(),
        "{ not json"
    );
    assert!(!config_dir.join("packages").exists());
}

#[tokio::test]
async fn install_over_non_semver_directories_selects_deterministic_previous() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "2.0.0", &["tool:register"]);
    let root = temp.path().join("config/packages/demo");
    for name in ["alpha", "zeta"] {
        write_package(&root.join(name), "demo", "1.0.0", &["tool:register"]);
    }

    let manager = manager(&temp);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let lockfile = Lockfile::load(&temp.path().join("config/packages.lock")).unwrap();
    let entry = lockfile.get("demo").unwrap();
    assert_eq!(entry.version, "2.0.0");
    let previous = entry.previous.as_ref().expect("previous generation");
    assert_eq!(
        previous.version, "zeta",
        "non-semver directory fallback must not depend on read_dir order"
    );
}
