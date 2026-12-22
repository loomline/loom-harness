mod support;

use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::write::GzEncoder;
use loom_core::{ErrorKind, LoomError};
use loom_ext::abi::HostCapabilities;
use loom_ext_host::ExtensionSource;
use loom_layout::WorkspaceLayout;
use loom_packages::{
    Consent, ConsentSummary, InstallOptions, LinkOptions, LockedPackage, Lockfile, PackageConfig,
    PackageError, PackageExtensionSource, PackageManager, PackageOperation, PackageProvenance,
    PackageReport, PackageScope, PackageWorkflow, ProvenanceVerifier, SourceOrigin,
    inspect_package, materialize_bundled_package, verify_and_intersect_capabilities,
};
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use support::{
    local_spec, sha256_hex, test_config, write_package, write_package_with_dependencies,
};

fn developer() -> LinkOptions {
    LinkOptions::new().with_developer_mode(true)
}

#[tokio::test]
async fn rpc_runtime_package_without_main_lua_installs_inspects_links_and_discovers() {
    let temp = TempDir::new().unwrap();
    let rpc_src = temp.path().join("source/rpc-ext");
    fs::create_dir_all(rpc_src.join("skills/helper")).unwrap();
    fs::write(rpc_src.join("skills/helper/SKILL.md"), "# Helper\n").unwrap();
    fs::write(
        rpc_src.join("manifest.toml"),
        r#"name = "rpc-ext"
version = "1.0.0"
requires = ["tool:register"]
skills = ["skills/helper"]

[runtime]
kind = "rpc"
command = ["bin/server", "--stdio"]
"#,
    )
    .unwrap();

    // Structural inspection succeeds without any default script entry file.
    let inspection = inspect_package(&rpc_src, &HostCapabilities::new()).unwrap();
    assert_eq!(inspection.name, "rpc-ext");
    assert_eq!(inspection.manifest.runtime.as_deref(), Some("rpc"));

    let manager = Arc::new(PackageManager::new(test_config(temp.path())));
    let installed = manager
        .install(
            PackageScope::User,
            &local_spec(&rpc_src),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(installed.source_origin, Some(SourceOrigin::LocalPath));

    let source = PackageExtensionSource::new(manager.clone());
    let report = source.discover_report().unwrap();
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    assert_eq!(report.packages.len(), 1);
    let pkg = &report.packages[0];
    assert_eq!(pkg.spec.id, "rpc-ext");
    assert_eq!(pkg.spec.manifest.runtime.as_deref(), Some("rpc"));
    assert_eq!(pkg.spec.manifest.entry, None);
    assert_eq!(
        pkg.spec.manifest.runtime_config,
        json!({ "command": ["bin/server", "--stdio"] })
    );
    assert_eq!(
        pkg.spec
            .consented_capabilities
            .as_ref()
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["tool:register"]
    );
    assert_eq!(report.skills().len(), 1);

    let specs = source.discover().await.unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].id, "rpc-ext");

    // Also link an RPC package directly without copying.
    let temp2 = TempDir::new().unwrap();
    let link_manager = Arc::new(PackageManager::new(test_config(temp2.path())));
    let linked = link_manager
        .link_local(
            PackageScope::User,
            "rpc-ext",
            &rpc_src,
            &developer(),
            &Consent::new(),
        )
        .unwrap();
    assert!(linked.linked);
    let link_report = PackageExtensionSource::new(link_manager)
        .discover_report()
        .unwrap();
    assert!(
        link_report.diagnostics.is_empty(),
        "{:?}",
        link_report.diagnostics
    );
    assert_eq!(link_report.packages.len(), 1);
}

#[tokio::test]
async fn registry_hijacking_is_blocked_when_updating_local_package() {
    let temp = TempDir::new().unwrap();
    let local_pkg = temp.path().join("source/local-shared");
    write_package(&local_pkg, "shared", "1.0.0", &["tool:register"]);

    let registry_pkg = temp.path().join("source/registry-shared");
    write_package(
        &registry_pkg,
        "shared",
        "9.9.9",
        &["tool:register", "session:write"],
    );
    let index_path = temp.path().join("index.json");
    fs::write(
        &index_path,
        json!({
            "packages": [{
                "name": "shared",
                "versions": [{
                    "version": "9.9.9",
                    "source": local_spec(&registry_pkg)
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let manager = PackageManager::new(test_config(temp.path()).with_registry_path(&index_path));
    let installed = manager
        .install(
            PackageScope::User,
            &local_spec(&local_pkg),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(installed.source_origin, Some(SourceOrigin::LocalPath));

    write_package(&local_pkg, "shared", "1.1.0", &["tool:register"]);
    let updated = manager
        .update(PackageScope::User, Some("shared"), &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    assert_eq!(updated[0].source_origin, Some(SourceOrigin::LocalPath));
    assert!(
        !temp.path().join("config/packages/shared/9.9.9").exists(),
        "registry package must never hijack a local-origin update"
    );

    // Legacy lockfile entries without `source_origin` also stay pinned to their
    // inferred source kind instead of being hijacked by the registry.
    let lock_path = temp.path().join("config/packages.lock");
    let mut doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&lock_path).unwrap()).unwrap();
    doc["packages"][0]
        .as_object_mut()
        .unwrap()
        .remove("source_origin");
    fs::write(&lock_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

    write_package(&local_pkg, "shared", "1.2.0", &["tool:register"]);
    let updated = manager
        .update(PackageScope::User, Some("shared"), &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated[0].version, "1.2.0");
}

#[tokio::test]
async fn in_place_edited_linked_package_triggers_consent_and_fails_closed() {
    let temp = TempDir::new().unwrap();
    let pkg_dir = temp.path().join("source/devpkg");
    write_package(&pkg_dir, "devpkg", "1.0.0", &["tool:register"]);
    let manager = Arc::new(PackageManager::new(test_config(temp.path())));
    let locked = manager
        .link_local(
            PackageScope::User,
            "devpkg",
            &pkg_dir,
            &developer(),
            &Consent::new(),
        )
        .unwrap();
    assert_eq!(locked.capabilities, vec!["tool:register"]);

    // Edit the linked directory in place to add `session:control`.
    write_package(
        &pkg_dir,
        "devpkg",
        "1.0.0",
        &["tool:register", "session:control"],
    );

    // Direct capability intersection fails closed.
    let edited_manifest = loom_ext::abi::parse_abi_manifest_toml(
        &fs::read_to_string(pkg_dir.join("manifest.toml")).unwrap(),
    )
    .unwrap();
    let intersect_err = verify_and_intersect_capabilities(&locked, &edited_manifest).unwrap_err();
    assert_eq!(intersect_err.kind, ErrorKind::Permission);
    assert!(
        intersect_err.message.contains("session:control"),
        "{intersect_err}"
    );

    // Discovery skips the edited linked package and emits a diagnostic.
    let report = PackageExtensionSource::new(manager.clone())
        .discover_report()
        .unwrap();
    assert!(report.packages.is_empty());
    assert_eq!(report.diagnostics.len(), 1);
    assert!(
        report.diagnostics[0].message.contains("session:control"),
        "{:?}",
        report.diagnostics
    );

    // Re-linking without consent must fail closed using the locked baseline.
    let err = manager
        .link_local(
            PackageScope::User,
            "devpkg",
            &pkg_dir,
            &developer(),
            &Consent::new(),
        )
        .unwrap_err();
    match err {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, vec!["session:control".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }

    // Re-linking with explicit consent updates the locked baseline.
    let relinked = manager
        .link_local(
            PackageScope::User,
            "devpkg",
            &pkg_dir,
            &developer(),
            &Consent::new().approve(["session:control"]),
        )
        .unwrap();
    assert_eq!(
        relinked.capabilities,
        vec!["session:control", "tool:register"]
    );
}

#[cfg(unix)]
#[test]
fn inspect_rejects_symlinked_manifest_without_following_it() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let outside = temp.path().join("secret-manifest.toml");
    fs::write(&outside, "name = \"secret\"\nversion = \"1.0.0\"\n").unwrap();
    let pkg = temp.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("main.lua"), "-- ok\n").unwrap();
    symlink(&outside, pkg.join("manifest.toml")).unwrap();

    let error = inspect_package(&pkg, &HostCapabilities::new()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error}");
    assert!(
        error.to_string().contains("regular file") || error.to_string().contains("symlink"),
        "{error}"
    );
}

#[tokio::test]
async fn extension_source_discovers_packages_in_topological_order() {
    let temp = TempDir::new().unwrap();
    let zeta = temp.path().join("source/zeta");
    let alpha = temp.path().join("source/alpha");
    write_package(&zeta, "zeta", "1.0.0", &[]);
    write_package_with_dependencies(&alpha, "alpha", "1.0.0", &[], &["zeta"]);

    let manager = Arc::new(PackageManager::new(test_config(temp.path())));
    manager
        .install(
            PackageScope::User,
            &local_spec(&zeta),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::User,
            &local_spec(&alpha),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    let specs = PackageExtensionSource::new(manager)
        .discover()
        .await
        .unwrap();
    let ids: Vec<&str> = specs.iter().map(|spec| spec.id.as_str()).collect();
    assert_eq!(ids, vec!["zeta", "alpha"]);
}

#[tokio::test]
async fn user_scope_cannot_depend_on_project_and_batch_update_skips_linked() {
    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()).with_project_trusted(true));

    let proj = temp.path().join("source/proj");
    let user = temp.path().join("source/user");
    write_package(&proj, "proj", "1.0.0", &[]);
    write_package_with_dependencies(&user, "user", "1.0.0", &[], &["proj"]);

    manager
        .install(
            PackageScope::Project,
            &local_spec(&proj),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&user),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config, "{error}");
    assert!(error.to_string().contains("user-scope package"), "{error}");

    // Same-name package in user and project scopes do not collide on remove.
    let user_shared = temp.path().join("source/user-shared");
    let proj_shared = temp.path().join("source/proj-shared");
    let proj_app = temp.path().join("source/proj-app");
    write_package(&user_shared, "shared", "1.0.0", &[]);
    write_package(&proj_shared, "shared", "2.0.0", &[]);
    write_package_with_dependencies(&proj_app, "proj-app", "1.0.0", &[], &["shared"]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&user_shared),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::Project,
            &local_spec(&proj_shared),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::Project,
            &local_spec(&proj_app),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    // Removing User `shared` succeeds because Project `proj-app` resolves to Project `shared`.
    manager.remove(PackageScope::User, "shared").unwrap();

    // Batch update skips linked packages and allows flipped dependency directions.
    let linked_dev = temp.path().join("source/linked-dev");
    write_package(&linked_dev, "linked-dev", "1.0.0", &[]);
    manager
        .link_local(
            PackageScope::User,
            "linked-dev",
            &linked_dev,
            &developer(),
            &Consent::new(),
        )
        .unwrap();

    let a_src = temp.path().join("source/a");
    let b_src = temp.path().join("source/b");
    write_package(&b_src, "b", "1.0.0", &[]);
    write_package_with_dependencies(&a_src, "a", "1.0.0", &[], &["b"]);
    manager
        .install(
            PackageScope::User,
            &local_spec(&b_src),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    manager
        .install(
            PackageScope::User,
            &local_spec(&a_src),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    // Flip dependency direction across the batch: now b -> a, and a has no deps.
    write_package(&a_src, "a", "2.0.0", &[]);
    write_package_with_dependencies(&b_src, "b", "2.0.0", &[], &["a"]);
    let updated = manager
        .update(PackageScope::User, None, &Consent::new())
        .await
        .unwrap();
    let updated_names: Vec<&str> = updated.iter().map(|pkg| pkg.name.as_str()).collect();
    assert_eq!(updated_names, vec!["a", "b"]);
    assert_eq!(updated[0].version, "2.0.0");
    assert_eq!(updated[1].version, "2.0.0");
}

#[tokio::test]
async fn package_config_from_layout_supports_none_config_dir() {
    let temp = TempDir::new().unwrap();
    let layout = WorkspaceLayout::new(temp.path().join("workspace"), ".state");
    let config = PackageConfig::from_layout(&layout)
        .unwrap()
        .with_project_trusted(true);
    let manager = PackageManager::new(config);

    let proj = temp.path().join("source/proj");
    write_package(&proj, "proj", "1.0.0", &[]);
    let locked = manager
        .install(
            PackageScope::Project,
            &local_spec(&proj),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "proj");
    assert_eq!(manager.list().unwrap().len(), 1);

    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&proj),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config, "{error}");
}

#[test]
fn materialize_bundled_package_is_atomic_idempotent_and_rejects_symlinks() {
    let temp = TempDir::new().unwrap();
    let parent = temp.path().join("bundled");
    let files: &[(&str, &[u8])] = &[
        ("manifest.toml", b"name = \"demo\"\nversion = \"1.0.0\"\n"),
        ("nested/config.json", b"{\"ok\":true}\n"),
    ];
    let dir = materialize_bundled_package(&parent, "demo", "1.0.0", files).unwrap();
    assert_eq!(dir, parent.join("demo/1.0.0"));
    assert_eq!(
        fs::read_to_string(dir.join("nested/config.json")).unwrap(),
        "{\"ok\":true}\n"
    );

    // Calling again is idempotent.
    let dir_again = materialize_bundled_package(&parent, "demo", "1.0.0", files).unwrap();
    assert_eq!(dir_again, dir);

    // Overwrite tampered content automatically.
    fs::write(dir.join("nested/config.json"), "tampered").unwrap();
    materialize_bundled_package(&parent, "demo", "1.0.0", files).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("nested/config.json")).unwrap(),
        "{\"ok\":true}\n"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let sym_parent = temp.path().join("sym-bundled");
        symlink(&outside, &sym_parent).unwrap();
        let err = materialize_bundled_package(&sym_parent, "demo", "1.0.0", files).unwrap_err();
        assert!(err.message.contains("symbolic link"), "{err}");

        let target_dir = parent.join("sympkg/1.0.0");
        fs::create_dir_all(target_dir.parent().unwrap()).unwrap();
        symlink(&outside, &target_dir).unwrap();
        let err = materialize_bundled_package(&parent, "sympkg", "1.0.0", files).unwrap_err();
        assert!(err.message.contains("symbolic link"), "{err}");
    }
}

struct RejectingProvenanceVerifier {
    calls: Arc<AtomicUsize>,
}

impl ProvenanceVerifier for RejectingProvenanceVerifier {
    fn verify(
        &self,
        package: &LockedPackage,
        _digest: Option<&str>,
        _provenance: &PackageProvenance,
    ) -> Result<(), LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(LoomError::new(
            ErrorKind::Permission,
            format!("untrusted publisher for `{}`", package.name),
        ))
    }
}

#[tokio::test]
async fn custom_provenance_verifier_is_invoked_for_installed_and_linked_packages() {
    let temp = TempDir::new().unwrap();
    let pkg = temp.path().join("source/signed");
    write_package(&pkg, "signed", "1.0.0", &[]);
    let plain = PackageManager::new(test_config(temp.path()));
    plain
        .link_local(
            PackageScope::User,
            "signed",
            &pkg,
            &developer(),
            &Consent::new(),
        )
        .unwrap();

    // Attach provenance to the linked lockfile entry.
    let lock_path = temp.path().join("config/packages.lock");
    let mut lockfile = Lockfile::load(&lock_path).unwrap();
    let mut entry = lockfile.get("signed").unwrap().clone();
    entry.provenance = Some(PackageProvenance {
        publisher: Some("untrusted-pub".to_string()),
        signatures: Vec::new(),
        attestations: Vec::new(),
    });
    lockfile.upsert(entry);
    lockfile.save(&lock_path).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let guarded = Arc::new(
        PackageManager::new(test_config(temp.path())).with_provenance_verifier(Arc::new(
            RejectingProvenanceVerifier {
                calls: calls.clone(),
            },
        )),
    );

    let err = guarded.remove(PackageScope::User, "signed").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Permission, "{err}");
    assert!(err.to_string().contains("untrusted publisher"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let report = PackageExtensionSource::new(guarded)
        .discover_report()
        .unwrap();
    assert!(report.packages.is_empty());
    assert_eq!(report.diagnostics.len(), 1);
    assert!(
        report.diagnostics[0]
            .message
            .contains("untrusted publisher"),
        "{:?}",
        report.diagnostics
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn single_wrapper_tarball_strips_wrapper_and_preserves_exec_mode() {
    let server = MockServer::start().await;
    let mut builder = tar::Builder::new(Vec::new());
    let manifest = b"name = \"wrapped\"\nversion = \"1.0.0\"\nruntime = \"rpc\"\n";
    let mut mh = tar::Header::new_gnu();
    mh.set_size(manifest.len() as u64);
    mh.set_mode(0o644);
    mh.set_entry_type(tar::EntryType::Regular);
    mh.set_path("wrapped-1.0.0/manifest.toml").unwrap();
    mh.set_cksum();
    builder.append(&mh, &manifest[..]).unwrap();

    let bin = b"#!/bin/sh\necho ok\n";
    let mut bh = tar::Header::new_gnu();
    bh.set_size(bin.len() as u64);
    bh.set_mode(0o755);
    bh.set_entry_type(tar::EntryType::Regular);
    bh.set_path("wrapped-1.0.0/bin/server").unwrap();
    bh.set_cksum();
    builder.append(&bh, &bin[..]).unwrap();

    let tar_bytes = builder.into_inner().unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tar_bytes).unwrap();
    let archive = encoder.finish().unwrap();
    let sha = sha256_hex(&archive);

    Mock::given(method("GET"))
        .and(path("/wrapped-1.0.0.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let manager = PackageManager::new(test_config(temp.path()));
    let url = format!("{}/wrapped-1.0.0.tar.gz", server.uri());
    let locked = manager
        .install(
            PackageScope::User,
            &url,
            &InstallOptions::new().with_archive_sha256(sha),
        )
        .await
        .unwrap();
    assert_eq!(locked.name, "wrapped");
    assert_eq!(locked.source_origin, Some(SourceOrigin::HttpArchive));

    let installed_dir = temp.path().join("config/packages/wrapped/1.0.0");
    assert!(installed_dir.join("manifest.toml").is_file());
    let bin_path = installed_dir.join("bin/server");
    assert!(bin_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&bin_path).unwrap().permissions().mode();
        assert_ne!(
            mode & 0o111,
            0,
            "expected executable bit, got mode {mode:o}"
        );
    }
}

#[tokio::test]
async fn workflow_handles_consent_prompts_and_reports() {
    let temp = TempDir::new().unwrap();
    let src = temp.path().join("source/wf");
    write_package(&src, "wf", "1.0.0", &["tool:register"]);
    let manager = Arc::new(PackageManager::new(test_config(temp.path())));
    let wf = PackageWorkflow::new(manager.clone());

    let report = wf
        .execute(PackageOperation::Install {
            scope: PackageScope::User,
            source: local_spec(&src),
            options: InstallOptions::new(),
        })
        .await
        .unwrap();
    assert!(matches!(report, PackageReport::Installed { .. }));

    write_package(&src, "wf", "1.1.0", &["tool:register", "session:write"]);
    let report = wf
        .execute(PackageOperation::Update {
            scope: PackageScope::User,
            name: Some("wf".to_string()),
            consent: Consent::new(),
        })
        .await
        .unwrap();
    match report {
        PackageReport::ConsentRequired { summary } => {
            assert_eq!(summary.operation, "update");
            assert_eq!(summary.added_capabilities, vec!["session:write"]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }

    let prompted = Arc::new(AtomicUsize::new(0));
    let prompted_clone = prompted.clone();
    let wf_auto =
        PackageWorkflow::new(manager).with_consent_handler(move |summary: &ConsentSummary| {
            prompted_clone.fetch_add(1, Ordering::SeqCst);
            Consent::new().approve(&summary.added_capabilities)
        });
    let report = wf_auto
        .execute(PackageOperation::Update {
            scope: PackageScope::User,
            name: Some("wf".to_string()),
            consent: Consent::new(),
        })
        .await
        .unwrap();
    assert!(matches!(report, PackageReport::Updated { .. }));
    assert_eq!(prompted.load(Ordering::SeqCst), 1);
}
