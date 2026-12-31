use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_ext::abi::{
    ExtensionOrigin, HostCapabilities, MCP_REGISTER, MODEL_REQUEST, SESSION_HANDOFF,
};
use loom_ext_host::ExtensionSource;
use loom_layout::WorkspaceLayout;
use loom_packages::{
    Consent, InstallOptions, LinkOptions, PackageConfig, PackageError, PackageExtensionSource,
    PackageManager, PackageScope,
};
use tempfile::TempDir;

fn local_spec(path: &Path) -> String {
    format!("local:{}", path.display())
}

fn write_manifest_pkg(dir: &Path, manifest: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("manifest.toml"), manifest).unwrap();
    fs::write(dir.join("main.lua"), "-- fixture\n").unwrap();
}

fn manager_with_caps(
    temp: &TempDir,
    host_capabilities: HostCapabilities,
    trusted: bool,
) -> PackageManager {
    let layout = WorkspaceLayout::new(temp.path().join("workspace"), ".loom")
        .with_config_dir(temp.path().join("config"));
    let config = PackageConfig::from_layout(&layout)
        .unwrap()
        .with_host_capabilities(host_capabilities)
        .with_project_trusted(trusted);
    PackageManager::new(config)
}

#[tokio::test]
async fn first_install_requires_consent_for_privileged_capabilities() {
    for cap in [MCP_REGISTER, MODEL_REQUEST, SESSION_HANDOFF] {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        write_manifest_pkg(
            &src,
            &format!(
                "name = \"priv-pkg\"\nversion = \"1.0.0\"\nrequires = [\"tool:register\", \"{cap}\"]\n"
            ),
        );
        let host_caps = HostCapabilities::standard()
            .with_capability(MCP_REGISTER)
            .with_capability(MODEL_REQUEST);
        let mgr = manager_with_caps(&temp, host_caps, false);

        let err = mgr
            .install(
                PackageScope::User,
                &local_spec(&src),
                &InstallOptions::new(),
            )
            .await
            .expect_err("first install of privileged capability must require consent");
        match err {
            PackageError::ConsentRequired { added } => {
                assert_eq!(added, vec![cap.to_string()]);
            }
            other => panic!("expected ConsentRequired for {cap}, got {other:?}"),
        }

        let locked = mgr
            .install(
                PackageScope::User,
                &local_spec(&src),
                &InstallOptions::new().approve_added_capabilities([cap]),
            )
            .await
            .expect("install should succeed once privileged capability is consented");
        assert!(locked.capabilities.contains(&cap.to_string()));
    }
}

#[tokio::test]
async fn consented_optional_requires_are_persisted_and_discovered_for_installed_and_linked_packages()
 {
    let temp = TempDir::new().unwrap();
    let installed_src = temp.path().join("src-installed");
    write_manifest_pkg(
        &installed_src,
        "name = \"opt-installed\"\nversion = \"1.0.0\"\nruntime = \"lua\"\nentry = \"main.lua\"\nrequires = [\"tool:register\"]\noptional_requires = [\"session:read\", \"mcp:register\"]\n",
    );
    let linked_src = temp.path().join("src-linked");
    write_manifest_pkg(
        &linked_src,
        "name = \"opt-linked\"\nversion = \"1.0.0\"\nruntime = \"lua\"\nentry = \"main.lua\"\nrequires = [\"tool:register\"]\noptional_requires = [\"cache:read\"]\n",
    );
    let host_caps = HostCapabilities::standard().with_capability(MCP_REGISTER);
    let mgr = Arc::new(manager_with_caps(&temp, host_caps, false));

    let err = mgr
        .install(
            PackageScope::User,
            &local_spec(&installed_src),
            &InstallOptions::new(),
        )
        .await
        .expect_err("privileged optional_requires must trigger consent when supported by host");
    match err {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, vec![MCP_REGISTER.to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }

    let locked = mgr
        .install(
            PackageScope::User,
            &local_spec(&installed_src),
            &InstallOptions::new().approve_added_capabilities([MCP_REGISTER]),
        )
        .await
        .unwrap();
    assert_eq!(
        locked.capabilities,
        vec![
            MCP_REGISTER.to_string(),
            "session:read".to_string(),
            "tool:register".to_string(),
        ]
    );

    let linked = mgr
        .link_local(
            PackageScope::User,
            "opt-linked",
            &linked_src,
            &LinkOptions::new().with_developer_mode(true),
            &Consent::new(),
        )
        .unwrap();
    assert_eq!(
        linked.capabilities,
        vec!["cache:read".to_string(), "tool:register".to_string()]
    );

    let source = PackageExtensionSource::new(mgr);
    let specs = source.discover().await.unwrap();
    let installed_spec = specs.iter().find(|s| s.id == "opt-installed").unwrap();
    assert_eq!(
        installed_spec.consented_capabilities.as_ref().unwrap(),
        &BTreeSet::from([
            MCP_REGISTER.to_string(),
            "session:read".to_string(),
            "tool:register".to_string(),
        ])
    );
    let linked_spec = specs.iter().find(|s| s.id == "opt-linked").unwrap();
    assert_eq!(
        linked_spec.consented_capabilities.as_ref().unwrap(),
        &BTreeSet::from(["cache:read".to_string(), "tool:register".to_string()])
    );
}

#[tokio::test]
async fn project_scope_package_uses_project_origin_and_manifest_id() {
    let temp = TempDir::new().unwrap();
    let src = temp.path().join("src-proj");
    write_manifest_pkg(
        &src,
        "id = \"custom.ext.id\"\nname = \"proj-pkg\"\nversion = \"1.0.0\"\nruntime = \"lua\"\nentry = \"main.lua\"\nrequires = [\"tool:register\"]\n",
    );
    let mgr = Arc::new(manager_with_caps(&temp, HostCapabilities::standard(), true));
    mgr.install(
        PackageScope::Project,
        &local_spec(&src),
        &InstallOptions::new(),
    )
    .await
    .unwrap();

    let source = PackageExtensionSource::new(mgr);
    let specs = source.discover().await.unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].id, "custom.ext.id");
    assert_eq!(
        specs[0].origin,
        ExtensionOrigin::project_package("custom.ext.id")
    );
}
