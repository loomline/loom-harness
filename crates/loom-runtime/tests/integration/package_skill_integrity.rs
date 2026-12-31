use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_core::{CancellationToken, Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_packages::{LockedPackage, Lockfile, PackageScope, package_tree_digest};
use loom_providers::ModelCatalog;
use loom_resources::{ResourceSnapshotHandle, SkillOriginScope, SkillTool};
use loom_runtime::catalog::{EnvKeys, resolve_model};
use loom_runtime::extensions::{PackageLayerOptions, discover_package_layer};
use loom_runtime::{
    RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    try_build_catalog_with_base,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn lock_installed(
    layout: &WorkspaceLayout,
    scope: PackageScope,
    dir: &Path,
    name: &str,
    version: &str,
) {
    let (root, lock_path) = match scope {
        PackageScope::User => (
            layout.user_packages_dir().unwrap().to_path_buf(),
            layout.user_packages_lockfile().unwrap().to_path_buf(),
        ),
        PackageScope::Project => (layout.packages_dir(), layout.packages_lockfile()),
    };
    let relative = dir
        .strip_prefix(&root)
        .expect("package dir must live under its scope root");
    let digest = package_tree_digest(dir).unwrap();
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut lockfile = Lockfile::load(&lock_path).unwrap();
    lockfile.upsert(LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        source: format!("local:{}", dir.display()),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some(relative.to_string_lossy().replace('\\', "/")),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&lock_path).unwrap();
}

fn lock_linked(
    layout: &WorkspaceLayout,
    scope: PackageScope,
    local_dir: &Path,
    name: &str,
    version: &str,
) {
    let lock_path = match scope {
        PackageScope::User => layout.user_packages_lockfile().unwrap().to_path_buf(),
        PackageScope::Project => layout.packages_lockfile(),
    };
    let canonical = fs::canonicalize(local_dir).unwrap();
    let local_str = canonical.to_string_lossy().into_owned();
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut lockfile = Lockfile::load(&lock_path).unwrap();
    lockfile.upsert(LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        source: format!("local:{local_str}"),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: None,
        digest: None,
        dependencies: Vec::new(),
        linked: true,
        local_path: Some(local_str),
        provenance: None,
        previous: None,
    });
    lockfile.save(&lock_path).unwrap();
}

fn tool_ctx() -> ToolContext {
    ToolContext::new("call-skill", "skill", CancellationToken::new())
}

fn tool_text(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_session(
    workspace: &Path,
    config_dir: &Path,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
) -> RuntimeSession {
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "BASE_URL"),
        "gpt-4o-mini",
        &|_| None,
    )
    .unwrap();
    RuntimeSession::new(
        SessionPaths::new(workspace, ".host-state").with_config_dir(config_dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap()
}

#[test]
fn pure_resource_package_is_excluded_from_extension_dirs_and_loads_without_extensions() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let pkg_dir = layout.user_packages_dir().unwrap().join("skill-pack/1.0.0");
    write_file(
        &pkg_dir.join("manifest.toml"),
        "name = \"skill-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/deploy\"]\n",
    );
    write_file(
        &pkg_dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Pure package deploy skill\n---\nRun deploy steps.\n",
    );
    lock_installed(&layout, PackageScope::User, &pkg_dir, "skill-pack", "1.0.0");

    // Resource-only packages must not be pushed into extension adapter `layer.dirs`.
    let layer = discover_package_layer(&layout, PackageLayerOptions::new(false));
    assert!(layer.diagnostics.is_empty(), "{:?}", layer.diagnostics);
    assert!(
        layer.dirs.is_empty(),
        "resource-only package must not enter extension dirs: {:?}",
        layer.dirs
    );
    assert!(layer.resources.skill("deploy").is_some());

    // Lockfile-verified package resources must still load when extensions are disabled.
    let config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let session = build_session(
        &workspace,
        &config_dir,
        config,
        options,
        RuntimeHooks::new(),
    );
    let skill = session
        .resources()
        .skill("deploy")
        .expect("verified package skill must load even with without_extensions()");
    assert_eq!(skill.origin.scope, SkillOriginScope::UserPackage);
    assert_eq!(skill.origin.provider_id.as_deref(), Some("skill-pack"));
    assert_eq!(skill.read_body_sync().unwrap(), "Run deploy steps.");
}

#[test]
fn skills_disabled_skips_package_skill_validation_and_emits_zero_skill_diagnostics() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let pkg_dir = layout
        .user_packages_dir()
        .unwrap()
        .join("broken-skills/1.0.0");
    write_file(
        &pkg_dir.join("manifest.toml"),
        "name = \"broken-skills\"\nversion = \"1.0.0\"\nskills = [\"skills/missing-dir\"]\nprompts = [\"prompts/hello.md\"]\n",
    );
    write_file(
        &pkg_dir.join("prompts/hello.md"),
        "---\ndescription: Greeting\n---\nHello $1.\n",
    );
    lock_installed(
        &layout,
        PackageScope::User,
        &pkg_dir,
        "broken-skills",
        "1.0.0",
    );

    let layer = discover_package_layer(
        &layout,
        PackageLayerOptions::new(false).with_skills_enabled(false),
    );
    assert!(
        layer.diagnostics.is_empty(),
        "skills_enabled=false must skip skill static validation with zero diagnostics: {:?}",
        layer.diagnostics
    );
    assert!(layer.resources.skills.is_empty());
    assert!(
        layer.resources.errors.is_empty(),
        "{:?}",
        layer.resources.errors
    );
    assert!(
        layer.resources.template("hello").is_some(),
        "non-skill package resources must still load when skills_enabled=false"
    );
}

#[tokio::test]
async fn verified_package_skill_fails_closed_when_skill_md_or_bundle_is_tampered_after_load() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let pkg_dir = layout
        .user_packages_dir()
        .unwrap()
        .join("verified-pack/1.0.0");
    write_file(
        &pkg_dir.join("manifest.toml"),
        "name = \"verified-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/deploy\"]\n",
    );
    let skill_md = pkg_dir.join("skills/deploy/SKILL.md");
    let guide_md = pkg_dir.join("skills/deploy/references/guide.md");
    write_file(
        &skill_md,
        "---\nname: deploy\ndescription: Verified deploy\n---\nOriginal body.\n",
    );
    write_file(&guide_md, "Original reference guide.\n");
    lock_installed(
        &layout,
        PackageScope::User,
        &pkg_dir,
        "verified-pack",
        "1.0.0",
    );

    let layer = discover_package_layer(&layout, PackageLayerOptions::new(false));
    assert!(layer.diagnostics.is_empty(), "{:?}", layer.diagnostics);
    let resources = Arc::new(layer.resources);
    let tool = SkillTool::from_snapshot_handle(ResourceSnapshotHandle::from_resource_set(
        Arc::clone(&resources),
    ));

    // Baseline read succeeds and includes bundle manifest.
    let ok = tool.execute(json!({ "name": "deploy" }), tool_ctx()).await;
    assert!(!ok.is_error, "{}", tool_text(&ok));
    let ok_text = tool_text(&ok);
    assert!(ok_text.contains("Original body."), "{ok_text}");
    assert!(ok_text.contains("references/guide.md"), "{ok_text}");

    // 1. Tampering with a bundle file under references/ fails closed on refresh (offset == 0).
    fs::write(&guide_md, "Tampered reference guide!\n").unwrap();
    let tampered_ref = tool
        .execute(json!({ "name": "deploy", "refresh": true }), tool_ctx())
        .await;
    assert!(
        tampered_ref.is_error,
        "tampering with references/guide.md must fail closed: {}",
        tool_text(&tampered_ref)
    );
    assert!(
        tool_text(&tampered_ref).contains("integrity check failed"),
        "{}",
        tool_text(&tampered_ref)
    );

    // Restore guide.md, then add an unexpected file under references/.
    fs::write(&guide_md, "Original reference guide.\n").unwrap();
    let extra_ref = pkg_dir.join("skills/deploy/references/injected.md");
    fs::write(&extra_ref, "Injected.\n").unwrap();
    let added_ref = tool
        .execute(json!({ "name": "deploy", "refresh": true }), tool_ctx())
        .await;
    assert!(
        added_ref.is_error,
        "adding unexpected file under references/ must fail closed: {}",
        tool_text(&added_ref)
    );
    assert!(
        tool_text(&added_ref).contains("integrity check failed"),
        "{}",
        tool_text(&added_ref)
    );
    fs::remove_file(&extra_ref).unwrap();

    // 2. Deleting a verified file under references/ fails closed.
    fs::remove_file(&guide_md).unwrap();
    let deleted_ref = tool
        .execute(json!({ "name": "deploy", "refresh": true }), tool_ctx())
        .await;
    assert!(
        deleted_ref.is_error,
        "deleting verified file under references/ must fail closed: {}",
        tool_text(&deleted_ref)
    );
    assert!(
        tool_text(&deleted_ref).contains("integrity check failed"),
        "{}",
        tool_text(&deleted_ref)
    );
    fs::write(&guide_md, "Original reference guide.\n").unwrap();

    // 3. Tampering with SKILL.md body (keeping frontmatter identical) fails closed.
    fs::write(
        &skill_md,
        "---\nname: deploy\ndescription: Verified deploy\n---\nTampered body!\n",
    )
    .unwrap();
    let tampered_body = tool.execute(json!({ "name": "deploy" }), tool_ctx()).await;
    assert!(
        tampered_body.is_error,
        "tampering with SKILL.md body must fail closed: {}",
        tool_text(&tampered_body)
    );
    assert!(
        tool_text(&tampered_body).contains("integrity check failed"),
        "{}",
        tool_text(&tampered_body)
    );
    let read_err = resources
        .skill("deploy")
        .unwrap()
        .read_body()
        .await
        .unwrap_err();
    assert!(
        read_err.to_string().contains("integrity check failed"),
        "{read_err}"
    );
}

#[tokio::test]
async fn linked_dev_package_skill_rereads_updated_body_without_reload() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let dev_pkg = dir.path().join("dev-skill-pack");
    write_file(
        &dev_pkg.join("manifest.toml"),
        "name = \"dev-skill-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/dev\"]\n",
    );
    let skill_md = dev_pkg.join("skills/dev/SKILL.md");
    write_file(
        &skill_md,
        "---\nname: dev\ndescription: Linked dev skill\n---\nInitial dev body.\n",
    );
    lock_linked(
        &layout,
        PackageScope::User,
        &dev_pkg,
        "dev-skill-pack",
        "1.0.0",
    );

    let layer = discover_package_layer(&layout, PackageLayerOptions::new(false));
    assert!(layer.diagnostics.is_empty(), "{:?}", layer.diagnostics);
    let skill = layer.resources.skill("dev").expect("linked package skill");
    assert_eq!(skill.read_body().await.unwrap(), "Initial dev body.");

    // Linked dev packages have no frozen per-file SHA-256: editing the body
    // (with unchanged frontmatter) is visible immediately without reload.
    fs::write(
        &skill_md,
        "---\nname: dev\ndescription: Linked dev skill\n---\nUpdated dev body.\n",
    )
    .unwrap();
    assert_eq!(skill.read_body().await.unwrap(), "Updated dev body.");
}

#[test]
fn config_extensions_disabled_loads_user_and_trusted_project_packages_only() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let user_pkg = layout.user_packages_dir().unwrap().join("user-pack/1.0.0");
    write_file(
        &user_pkg.join("manifest.toml"),
        "name = \"user-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/u\"]\n",
    );
    write_file(
        &user_pkg.join("skills/u/SKILL.md"),
        "---\nname: u\ndescription: User skill\n---\nUser body.\n",
    );
    lock_installed(&layout, PackageScope::User, &user_pkg, "user-pack", "1.0.0");

    let proj_pkg = layout.packages_dir().join("proj-pack/1.0.0");
    write_file(
        &proj_pkg.join("manifest.toml"),
        "name = \"proj-pack\"\nversion = \"1.0.0\"\nskills = [\"skills/p\"]\n",
    );
    write_file(
        &proj_pkg.join("skills/p/SKILL.md"),
        "---\nname: p\ndescription: Project skill\n---\nProject body.\n",
    );
    lock_installed(
        &layout,
        PackageScope::Project,
        &proj_pkg,
        "proj-pack",
        "1.0.0",
    );

    // Untrusted project + extensions disabled in config: user package loads, project package does not.
    let untrusted_config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        trust_project: false,
        extensions_enabled: Some(false),
        ..RuntimeConfig::default()
    };
    let untrusted_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()));
    let untrusted = build_session(
        &workspace,
        &config_dir,
        untrusted_config,
        untrusted_options,
        RuntimeHooks::new(),
    );
    assert!(untrusted.resources().skill("u").is_some());
    assert!(untrusted.resources().skill("p").is_none());

    // Trusted project + extensions disabled in config: both user and project packages load.
    let trusted_config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        trust_project: true,
        extensions_enabled: Some(false),
        ..RuntimeConfig::default()
    };
    let trusted_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()));
    let trusted = build_session(
        &workspace,
        &config_dir,
        trusted_config,
        trusted_options,
        RuntimeHooks::new(),
    );
    assert_eq!(
        trusted.resources().skill("u").unwrap().origin.scope,
        SkillOriginScope::UserPackage
    );
    assert_eq!(
        trusted.resources().skill("p").unwrap().origin.scope,
        SkillOriginScope::ProjectPackage
    );
}

#[test]
fn disabled_extensions_skips_code_only_packages_without_spurious_capability_errors() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".host-state").with_config_dir(&config_dir);

    // Code-only extension package requiring a custom capability not present when extensions are disabled.
    let code_pkg = layout.user_packages_dir().unwrap().join("code-only/1.0.0");
    write_file(
        &code_pkg.join("manifest.toml"),
        "name = \"code-only\"\nversion = \"1.0.0\"\nentry = \"main.lua\"\nrequires = [\"tool:nonexistent_host_ext_tool\"]\n",
    );
    write_file(&code_pkg.join("main.lua"), "-- code only\n");
    lock_installed(&layout, PackageScope::User, &code_pkg, "code-only", "1.0.0");

    // Co-installed pure skill package.
    let skill_pkg = layout.user_packages_dir().unwrap().join("pure-skill/1.0.0");
    write_file(
        &skill_pkg.join("manifest.toml"),
        "name = \"pure-skill\"\nversion = \"1.0.0\"\nskills = [\"skills/helper\"]\n",
    );
    write_file(
        &skill_pkg.join("skills/helper/SKILL.md"),
        "---\nname: helper\ndescription: Helper skill\n---\nHelper body.\n",
    );
    lock_installed(
        &layout,
        PackageScope::User,
        &skill_pkg,
        "pure-skill",
        "1.0.0",
    );

    let config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let session = build_session(
        &workspace,
        &config_dir,
        config,
        options,
        RuntimeHooks::new(),
    );

    assert!(
        session.resources().skill("helper").is_some(),
        "co-installed pure skill package must still load"
    );
    assert!(
        session.resources().errors.is_empty(),
        "disabled code-only extension package must not emit spurious resource errors: {:?}",
        session.resources().errors
    );
}
