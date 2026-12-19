mod support;

use std::fs;
use std::path::PathBuf;

use loom_core::ErrorKind;
use loom_packages::{InstallOptions, PackageManager, PackageScope, RegistryIndex, RegistrySource};
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use support::{
    TarEntry, local_spec, package_tar_gz, sha256_hex, tar_gz, test_config, write_package,
};

fn registry_json(server: &MockServer, remote_v10: &[u8], remote_v11: &[u8]) -> String {
    let sha10 = sha256_hex(remote_v10);
    let sha11 = sha256_hex(remote_v11);
    json!({
        "packages": [
            {
                "name": "remote",
                "description": "Remote extension package",
                "versions": [
                    {
                        "version": "1.0.0",
                        "source": format!("{}/remote-1.0.0.tar.gz", server.uri()),
                        "sha256": sha10,
                        "description": "first release"
                    },
                    {
                        "version": "1.1.0",
                        "source": format!("{}/remote-1.1.0.tar.gz", server.uri()),
                        "sha256": sha11
                    }
                ]
            },
            {
                "name": "helper",
                "description": "HELPER utilities",
                "versions": [
                    {
                        "version": "0.2.0",
                        "source": format!("{}/helper-0.2.0.tar.gz", server.uri()),
                        "sha256": "0".repeat(64)
                    }
                ]
            }
        ]
    })
    .to_string()
}

#[tokio::test]
async fn registry_http_search_resolve_install_and_update() {
    let server = MockServer::start().await;
    let remote_v10 = package_tar_gz("remote", "1.0.0", &["tool:register"], &[]);
    let remote_v11 = package_tar_gz("remote", "1.1.0", &["tool:register", "session:write"], &[]);
    let index = registry_json(&server, &remote_v10, &remote_v11);

    Mock::given(method("GET"))
        .and(path("/registry.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(index))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/remote-1.0.0.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(remote_v10.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/remote-1.1.0.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(remote_v11.clone()))
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(
        test_config(temp.path()).with_registry_url(format!("{}/registry.json", server.uri())),
    );

    let index = manager.refresh_index().await.unwrap();
    assert_eq!(index.packages.len(), 2);
    let fetched = manager.fetch_registry().await.unwrap();
    assert_eq!(fetched.packages.len(), 2);

    let matches = manager.search("REMOTE").await.unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name, "remote");
    let matches = manager.search("helper").await.unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name, "helper");
    let matches = manager.search("first release").await.unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name, "remote");
    assert!(manager.search("nothing-matches").await.unwrap().is_empty());

    // Exact version from the registry.
    let locked = manager
        .install(PackageScope::User, "remote@1.0.0", &InstallOptions::new())
        .await
        .unwrap();
    assert_eq!(locked.name, "remote");
    assert_eq!(locked.version, "1.0.0");
    assert_eq!(
        locked.source,
        format!("{}/remote-1.0.0.tar.gz", server.uri())
    );
    assert_eq!(
        locked.resolved.archive_sha256.as_deref(),
        Some(sha256_hex(&remote_v10).as_str())
    );
    assert!(
        temp.path()
            .join("config/packages/remote/1.0.0/manifest.toml")
            .is_file()
    );

    // Update resolves the highest semver version from the registry index and
    // requires consent because 1.1.0 adds `session:write`.
    let error = manager
        .update(
            PackageScope::User,
            Some("remote"),
            &loom_packages::Consent::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        loom_packages::PackageError::ConsentRequired { .. }
    ));
    let updated = manager
        .update(
            PackageScope::User,
            Some("remote"),
            &loom_packages::Consent::new().approve(["session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(updated[0].version, "1.1.0");
    assert_eq!(
        updated[0].resolved.archive_sha256.as_deref(),
        Some(sha256_hex(&remote_v11).as_str())
    );
    assert!(
        temp.path()
            .join("config/packages/remote/1.1.0/manifest.toml")
            .is_file()
    );
    assert!(temp.path().join("config/packages/remote/1.0.0").is_dir());

    // Bare name without a version resolves the highest version on a fresh
    // install.
    let temp2 = TempDir::new().unwrap();
    let manager2 = PackageManager::new(
        test_config(temp2.path()).with_registry_url(format!("{}/registry.json", server.uri())),
    );
    let locked = manager2
        .install(PackageScope::User, "remote", &InstallOptions::new())
        .await
        .unwrap();
    assert_eq!(locked.version, "1.1.0");
    let locked = manager2
        .install(
            PackageScope::User,
            "registry:remote@1.0.0",
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "1.0.0");

    // Unknown package/version are NotFound errors.
    let error = manager
        .install(PackageScope::User, "missing", &InstallOptions::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    let error = manager
        .install(PackageScope::User, "remote@9.9.9", &InstallOptions::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

#[tokio::test]
async fn direct_http_archive_install_requires_and_verifies_sha256() {
    let server = MockServer::start().await;
    let archive = package_tar_gz("direct", "1.0.0", &[], &[]);
    let sha = sha256_hex(&archive);
    Mock::given(method("GET"))
        .and(path("/direct.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(archive.clone()))
        .mount(&server)
        .await;
    let url = format!("{}/direct.tar.gz", server.uri());
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()));

    // No sha256 supplied: fail closed without mutation.
    let error = manager
        .install(PackageScope::User, &url, &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("sha256"));
    assert!(manager.list().unwrap().is_empty());

    // Wrong archive digest: rejected.
    let error = manager
        .install(
            PackageScope::User,
            &url,
            &InstallOptions::new().with_archive_sha256("f".repeat(64)),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest);
    assert!(error.to_string().contains("sha256 mismatch"));
    assert!(manager.list().unwrap().is_empty());

    // Correct digest through install options.
    let locked = manager
        .install(
            PackageScope::User,
            &url,
            &InstallOptions::new().with_archive_sha256(sha.clone()),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "direct");
    assert_eq!(
        locked.resolved.archive_sha256.as_deref(),
        Some(sha.as_str())
    );

    // Correct digest embedded in the source spec, in a fresh scope.
    let temp2 = TempDir::new().unwrap();
    let manager2 = PackageManager::new(test_config(temp2.path()));
    let locked = manager2
        .install(
            PackageScope::User,
            &format!("{url}#sha256={sha}"),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "direct");

    // Conflicting source and option digests are rejected.
    let temp3 = TempDir::new().unwrap();
    let manager3 = PackageManager::new(test_config(temp3.path()));
    let error = manager3
        .install(
            PackageScope::User,
            &format!("{url}#sha256={sha}"),
            &InstallOptions::new().with_archive_sha256("e".repeat(64)),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn tampered_registry_sha_and_unsafe_archives_are_rejected_without_mutation() {
    let server = MockServer::start().await;
    let good = package_tar_gz("good", "1.0.0", &[], &[]);
    let traversal = tar_gz(&[
        TarEntry::File("manifest.toml", b"name = \"evil\"\nversion = \"1.0.0\"\n"),
        TarEntry::File("main.lua", b"-- evil\n"),
        TarEntry::File("../escaped.txt", b"escape"),
    ]);
    let absolute = tar_gz(&[
        TarEntry::File(
            "manifest.toml",
            b"name = \"absevil\"\nversion = \"1.0.0\"\n",
        ),
        TarEntry::File("main.lua", b"-- evil\n"),
        TarEntry::File("/tmp/loom-packages-escape.txt", b"escape"),
    ]);
    let symlinked = tar_gz(&[
        TarEntry::File(
            "manifest.toml",
            b"name = \"symevil\"\nversion = \"1.0.0\"\n",
        ),
        TarEntry::Symlink("main.lua", "../../etc/passwd"),
    ]);
    let hardlinked = tar_gz(&[
        TarEntry::File(
            "manifest.toml",
            b"name = \"hardevil\"\nversion = \"1.0.0\"\n",
        ),
        TarEntry::File("main.lua", b"-- fine\n"),
        TarEntry::Hardlink("hard.txt", "../outside.txt"),
    ]);

    let index = json!({
        "packages": [
            {
                "name": "tampered",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/good.tar.gz", server.uri()),
                    "sha256": "1".repeat(64)
                }]
            },
            {
                "name": "nosha",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/good.tar.gz", server.uri())
                }]
            },
            {
                "name": "evil",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/traversal.tar.gz", server.uri()),
                    "sha256": sha256_hex(&traversal)
                }]
            },
            {
                "name": "absevil",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/absolute.tar.gz", server.uri()),
                    "sha256": sha256_hex(&absolute)
                }]
            },
            {
                "name": "symevil",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/symlink.tar.gz", server.uri()),
                    "sha256": sha256_hex(&symlinked)
                }]
            },
            {
                "name": "hardevil",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/hardlink.tar.gz", server.uri()),
                    "sha256": sha256_hex(&hardlinked)
                }]
            }
        ]
    })
    .to_string();

    Mock::given(method("GET"))
        .and(path("/registry.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(index))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/good.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(good))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/traversal.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(traversal))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/absolute.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(absolute))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/symlink.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(symlinked))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/hardlink.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(hardlinked))
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(
        test_config(temp.path()).with_registry_url(format!("{}/registry.json", server.uri())),
    );

    let error = manager
        .install(PackageScope::User, "tampered", &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("sha256 mismatch"));

    let error = manager
        .install(PackageScope::User, "nosha", &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("sha256"));

    let error = manager
        .install(PackageScope::User, "evil", &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains(".."));
    let error = manager
        .install(PackageScope::User, "absevil", &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("absolute"));
    let error = manager
        .install(PackageScope::User, "symevil", &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("symlink"));
    let error = manager
        .install(PackageScope::User, "hardevil", &InstallOptions::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("hardlink"));

    assert!(manager.list().unwrap().is_empty());
    assert!(!temp.path().join("config/packages.lock").exists());
    assert!(!temp.path().join("config/escaped.txt").exists());
    assert!(!temp.path().join("escaped.txt").exists());
    assert!(!std::path::Path::new("/tmp/loom-packages-escape.txt").exists());
}

#[tokio::test]
async fn malformed_registry_and_http_failures_are_structured_without_mutation() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bad.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{ not json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/missing.json"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/broken.json"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(
        test_config(temp.path()).with_registry_url(format!("{}/bad.json", server.uri())),
    );
    let error = manager.search("x").await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest);
    assert!(error.to_string().contains("invalid package registry index"));
    assert!(manager.list().unwrap().is_empty());

    let manager = PackageManager::new(
        test_config(temp.path()).with_registry_url(format!("{}/missing.json", server.uri())),
    );
    let error = manager.refresh_index().await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);

    let manager = PackageManager::new(
        test_config(temp.path()).with_registry_url(format!("{}/broken.json", server.uri())),
    );
    let error = manager.refresh_index().await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Upstream);

    // Archive HTTP failure during install leaves state untouched.
    let index = json!({
        "packages": [
            {
                "name": "gone",
                "versions": [{
                    "version": "1.0.0",
                    "source": format!("{}/gone.tar.gz", server.uri()),
                    "sha256": "0".repeat(64)
                }]
            }
        ]
    })
    .to_string();
    Mock::given(method("GET"))
        .and(path("/gone-index.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(index))
        .mount(&server)
        .await;
    let temp2 = TempDir::new().unwrap();
    let manager = PackageManager::new(
        test_config(temp2.path()).with_registry_url(format!("{}/gone-index.json", server.uri())),
    );
    let error = manager
        .install(PackageScope::User, "gone", &InstallOptions::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert!(manager.list().unwrap().is_empty());
    assert!(!temp2.path().join("config/packages.lock").exists());

    // Registry operations without a configured registry fail closed.
    let temp3 = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp3.path()));
    let error = manager.search("x").await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    let error = manager
        .install(PackageScope::User, "name-only", &InstallOptions::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
}

#[tokio::test]
async fn bare_name_resolves_registry_instead_of_cwd_directory() {
    let temp = TempDir::new().unwrap();
    let cwd_package = temp.path().join("demo");
    write_package(&cwd_package, "demo", "0.0.1", &[]);
    let registry_package = temp.path().join("registry-source/demo");
    write_package(&registry_package, "demo", "2.0.0", &["tool:register"]);
    let index_path = temp.path().join("index.json");
    let index = json!({
        "packages": [
            {
                "name": "demo",
                "versions": [{
                    "version": "2.0.0",
                    "source": local_spec(&registry_package)
                }]
            }
        ]
    })
    .to_string();
    fs::write(&index_path, index).unwrap();

    let original_dir = std::env::current_dir().unwrap();
    std::env::set_current_dir(temp.path()).unwrap();
    let manager = PackageManager::new(test_config(temp.path()).with_registry_path(&index_path));
    let registry_result = manager
        .install(PackageScope::User, "demo", &InstallOptions::new())
        .await;
    let local_result = manager
        .install(PackageScope::User, "local:demo", &InstallOptions::new())
        .await;
    std::env::set_current_dir(&original_dir).unwrap();

    let from_registry = registry_result.unwrap();
    assert_eq!(from_registry.version, "2.0.0");
    assert_eq!(from_registry.source, local_spec(&registry_package));

    let from_local = local_result.unwrap();
    assert_eq!(from_local.version, "0.0.1");
    let expected_local = format!(
        "local:{}",
        fs::canonicalize(&cwd_package).unwrap().display()
    );
    assert_eq!(from_local.source, expected_local);
}

#[tokio::test]
async fn file_url_registry_locator_parses_and_loads() {
    let temp = TempDir::new().unwrap();
    let package_dir = temp.path().join("source/filepkg");
    write_package(&package_dir, "filepkg", "1.0.0", &[]);
    let index_path = temp.path().join("index.json");
    let index = json!({
        "packages": [
            {
                "name": "filepkg",
                "versions": [{
                    "version": "1.0.0",
                    "source": local_spec(&package_dir)
                }]
            }
        ]
    })
    .to_string();
    fs::write(&index_path, index).unwrap();

    assert_eq!(
        RegistrySource::parse("file:///tmp/index.json").unwrap(),
        RegistrySource::Path(PathBuf::from("/tmp/index.json"))
    );
    assert_eq!(
        RegistrySource::parse("file://relative/index.json").unwrap(),
        RegistrySource::Path(PathBuf::from("relative/index.json"))
    );
    assert_eq!(
        RegistrySource::parse("file://").unwrap_err().kind(),
        ErrorKind::Config
    );
    assert_eq!(
        RegistrySource::parse("local:").unwrap_err().kind(),
        ErrorKind::Config
    );

    let locator = format!("file://{}", index_path.display());
    let source = RegistrySource::parse(&locator).unwrap();
    let manager = PackageManager::new(test_config(temp.path()).with_registry(source));
    let locked = manager
        .install(PackageScope::User, "filepkg", &InstallOptions::new())
        .await
        .unwrap();
    assert_eq!(locked.name, "filepkg");
    assert_eq!(locked.version, "1.0.0");
}

#[tokio::test]
async fn local_file_registry_supports_offline_installs() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/localpkg");
    write_package(&source, "localpkg", "2.0.0", &["tool:register"]);
    let index_path = temp.path().join("index.json");
    let index = json!({
        "packages": [
            {
                "name": "localpkg",
                "description": "Local source package",
                "versions": [{
                    "version": "2.0.0",
                    "source": local_spec(&source)
                }]
            }
        ]
    })
    .to_string();
    fs::write(&index_path, index).unwrap();

    let manager = PackageManager::new(test_config(temp.path()).with_registry_path(&index_path));
    let matches = manager.search("local").await.unwrap();
    assert_eq!(matches.len(), 1);
    let locked = manager
        .install(PackageScope::User, "localpkg", &InstallOptions::new())
        .await
        .unwrap();
    assert_eq!(locked.name, "localpkg");
    assert_eq!(locked.version, "2.0.0");
    assert_eq!(locked.source, local_spec(&source));
    assert!(locked.resolved.is_empty());

    // RegistrySource::parse distinguishes URLs from file paths.
    assert_eq!(
        RegistrySource::parse("https://example.invalid/index.json").unwrap(),
        RegistrySource::Url("https://example.invalid/index.json".to_string())
    );
    assert!(matches!(
        RegistrySource::parse("local:/tmp/index.json").unwrap(),
        RegistrySource::Path(_)
    ));

    // Malformed inline index parse error.
    let error = RegistryIndex::parse("{\"packages\": 42}").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn malformed_bare_registry_references_are_rejected_as_invalid_references() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()));
    for input in ["name@", "a@b@c"] {
        let error = manager
            .install(PackageScope::User, input, &InstallOptions::new())
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::InvalidRequest,
            "{input}: {error:?}"
        );
        assert!(
            error.to_string().contains("invalid registry reference"),
            "{input}: {error}"
        );
        assert!(error.to_string().contains(input), "{input}: {error}");
    }

    // Valid local path forms still resolve as local sources.
    let missing = temp.path().join("missing-dir");
    let error = manager
        .install(
            PackageScope::User,
            missing.to_str().unwrap(),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound, "{error:?}");
    assert!(
        error.to_string().contains("local package source"),
        "{error:?}"
    );
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&missing),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound, "{error:?}");
    assert!(
        error.to_string().contains("local package source"),
        "{error:?}"
    );
}

#[test]
fn registry_resolve_skips_invalid_semver_versions() {
    let index = RegistryIndex::parse(
        r#"{"packages":[{"name":"demo","versions":[
            {"version":"1.0.0","source":"local:/x"},
            {"version":"not-semver","source":"local:/y"},
            {"version":"1.2.0","source":"local:/z"}
        ]}]}"#,
    )
    .unwrap();
    let version = index.resolve("demo", None).unwrap();
    assert_eq!(version.version, "1.2.0");
}
