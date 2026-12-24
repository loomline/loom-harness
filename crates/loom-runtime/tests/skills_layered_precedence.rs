use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_ext::abi::{
    ExtensionContribution, ExtensionContributionSet, ExtensionOrigin, ResourceContribution,
    ResourceKind,
};
use loom_layout::WorkspaceLayout;
use loom_packages::{LockedPackage, Lockfile, PackageScope, package_tree_digest};
use loom_providers::ModelCatalog;
use loom_resources::{
    ResourceDiagnosticCode, ResourceFilterSet, ResourceScope, ResourceSet, Skill, SkillOrigin,
    SkillOriginScope,
};
use loom_runtime::extensions::{
    PackageLayerOptions, ResourceMergeOptions, discover_package_layer, merge_resources,
};
use loom_runtime::{
    EnvKeys, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    resolve_model, try_build_catalog_with_base,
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

fn lock_package(
    layout: &WorkspaceLayout,
    scope: PackageScope,
    package_dir: &Path,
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
    let relative = package_dir
        .strip_prefix(&root)
        .expect("package dir must live under its scope root");
    let digest = package_tree_digest(package_dir).unwrap();
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut lockfile = Lockfile::load(&lock_path).unwrap();
    lockfile.upsert(LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        source: format!("local:{}", package_dir.display()),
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

fn inline_skill(name: &str, description: &str, scope: SkillOriginScope, label: &str) -> Skill {
    let mut origin = SkillOrigin::inline(scope, label);
    if matches!(
        scope,
        SkillOriginScope::UserPackage
            | SkillOriginScope::ProjectPackage
            | SkillOriginScope::Extension
    ) {
        origin = origin.with_provider_id(label);
    }
    Skill::inline(name, description, format!("{description} body"), origin)
}

#[tokio::test]
async fn extension_skill_contributions_route_through_skill_builder_without_fake_paths() {
    let mut contribution =
        ExtensionContribution::new("ext-alpha", ExtensionOrigin::extension("ext-alpha"));
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Skill,
        name: "valid-ext".to_string(),
        path: Some("/fake/host/dir/SKILL.md".into()),
        content: Some("Extension skill body.".to_string()),
        metadata: json!({
            "description": "Valid extension skill",
            "license": "MIT",
            "compatibility": "Any host",
            "disable-slash-command": true,
            "metadata": { "version": 2.0, "experimental": true },
            "extra_key": "kept"
        }),
    });
    // Invalid name, missing description, and bad bool must all be rejected with diagnostics.
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Skill,
        name: "Bad Name".to_string(),
        path: None,
        content: Some("body".to_string()),
        metadata: json!({ "description": "Valid desc" }),
    });
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Skill,
        name: "missing-desc".to_string(),
        path: None,
        content: Some("body".to_string()),
        metadata: json!({}),
    });
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Skill,
        name: "bad-bool".to_string(),
        path: None,
        content: Some("body".to_string()),
        metadata: json!({
            "description": "Bad bool",
            "disable-model-invocation": "yes"
        }),
    });

    let mut set = ExtensionContributionSet::new();
    set.push(contribution);

    let merged = merge_resources(Some(&set), ResourceMergeOptions::default()).await;

    assert_eq!(merged.skills.len(), 1, "{:?}", merged.skills);
    let skill = merged.skill("valid-ext").expect("valid extension skill");
    assert_eq!(skill.origin.scope, SkillOriginScope::Extension);
    assert_eq!(skill.origin.provider_id.as_deref(), Some("ext-alpha"));
    assert_eq!(skill.filesystem_directory(), None);
    assert_eq!(skill.path(), Path::new(""));
    assert_eq!(skill.license.as_deref(), Some("MIT"));
    assert_eq!(skill.compatibility.as_deref(), Some("Any host"));
    assert!(skill.disable_slash_command);
    assert_eq!(
        skill.metadata.get("version").map(String::as_str),
        Some("2.0")
    );
    assert_eq!(
        skill.metadata.get("experimental").map(String::as_str),
        Some("true")
    );
    assert_eq!(skill.extra.get("extra_key"), Some(&json!("kept")));
    assert_eq!(skill.read_body_sync().unwrap(), "Extension skill body.");
    assert_eq!(skill.expand(""), "Extension skill body.");

    assert!(merged.skill("Bad Name").is_none());
    assert!(merged.skill("missing-desc").is_none());
    assert!(merged.skill("bad-bool").is_none());
    assert_eq!(merged.errors.len(), 3, "{:?}", merged.errors);
    let parse_diags: Vec<_> = merged
        .diagnostics
        .iter()
        .filter(|d| d.code == ResourceDiagnosticCode::ParseError)
        .collect();
    assert_eq!(parse_diags.len(), 3, "{parse_diags:?}");
}

#[tokio::test]
async fn layered_precedence_and_filter_before_override_respect_all_scopes() {
    // 1. Trusted project local skill overrides same-name UserPackage skill.
    let base = ResourceSet {
        skills: vec![
            inline_skill("shared", "from-user-local", SkillOriginScope::User, "user"),
            inline_skill(
                "shared",
                "from-project-local",
                SkillOriginScope::Project,
                "project",
            ),
            inline_skill("user-only", "user-only", SkillOriginScope::User, "user"),
        ],
        ..ResourceSet::default()
    };
    let user_pkg = ResourceSet {
        skills: vec![
            inline_skill(
                "shared",
                "from-user-pkg",
                SkillOriginScope::UserPackage,
                "user-pkg",
            ),
            inline_skill(
                "pkg-only",
                "from-user-pkg",
                SkillOriginScope::UserPackage,
                "user-pkg",
            ),
        ],
        ..ResourceSet::default()
    };
    let merged = merge_resources(
        None,
        ResourceMergeOptions::new(base.clone()).with_package_resources(user_pkg.clone()),
    )
    .await;
    let shared = merged.skill("shared").unwrap();
    assert_eq!(shared.origin.scope, SkillOriginScope::Project);
    assert_eq!(shared.description, "from-project-local");

    // 2. ProjectPackage overrides project local skill.
    let mut both_pkgs = user_pkg.clone();
    both_pkgs.skills.push(inline_skill(
        "shared",
        "from-project-pkg",
        SkillOriginScope::ProjectPackage,
        "proj-pkg",
    ));
    let merged_proj_pkg = merge_resources(
        None,
        ResourceMergeOptions::new(base.clone()).with_package_resources(both_pkgs.clone()),
    )
    .await;
    let winner = merged_proj_pkg.skill("shared").unwrap();
    assert_eq!(winner.origin.scope, SkillOriginScope::ProjectPackage);
    assert_eq!(winner.description, "from-project-pkg");

    // 3. `-package:*` filters out UserPackage and ProjectPackage without affecting
    // user/project local skills (project local wins `shared`, `user-only` survives,
    // `pkg-only` is filtered out).
    let no_packages = ResourceFilterSet::parse(["-package:*"]).unwrap();
    let merged_no_pkg = merge_resources(
        None,
        ResourceMergeOptions::new(base.clone())
            .with_package_resources(both_pkgs.clone())
            .with_filters(no_packages),
    )
    .await;
    assert_eq!(
        merged_no_pkg.skill("shared").unwrap().origin.scope,
        SkillOriginScope::Project
    );
    assert!(merged_no_pkg.skill("user-only").is_some());
    assert!(merged_no_pkg.skill("pkg-only").is_none());

    // 4. Filtering out project and package skills falls back to user local skill.
    let drop_project_and_pkg = ResourceFilterSet::parse(["-project:*", "-package:*"]).unwrap();
    let fallback = merge_resources(
        None,
        ResourceMergeOptions::new(base)
            .with_package_resources(both_pkgs)
            .with_filters(drop_project_and_pkg),
    )
    .await;
    let survived = fallback.skill("shared").expect(
        "user skill must fall back when higher-precedence project/package skills are filtered",
    );
    assert_eq!(survived.origin.scope, SkillOriginScope::User);
    assert_eq!(survived.description, "from-user-local");
}

#[test]
fn discover_package_layer_stamps_user_and_project_package_origins_with_provider_id() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    let user_pkg_dir = layout.user_packages_dir().unwrap().join("user-pkg/1.0.0");
    write_file(
        &user_pkg_dir.join("manifest.toml"),
        "name = \"user-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/u.md\"]\n",
    );
    write_file(&user_pkg_dir.join("main.lua"), "-- user pkg\n");
    write_file(
        &user_pkg_dir.join("skills/u.md"),
        "---\nname: user-pkg-skill\ndescription: User pkg skill\n---\nuser pkg body\n",
    );
    lock_package(
        &layout,
        PackageScope::User,
        &user_pkg_dir,
        "user-pkg",
        "1.0.0",
    );

    let proj_pkg_dir = layout.packages_dir().join("proj-pkg/1.0.0");
    write_file(
        &proj_pkg_dir.join("manifest.toml"),
        "name = \"proj-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/p.md\"]\n",
    );
    write_file(&proj_pkg_dir.join("main.lua"), "-- proj pkg\n");
    write_file(
        &proj_pkg_dir.join("skills/p.md"),
        "---\nname: proj-pkg-skill\ndescription: Proj pkg skill\n---\nproj pkg body\n",
    );
    lock_package(
        &layout,
        PackageScope::Project,
        &proj_pkg_dir,
        "proj-pkg",
        "1.0.0",
    );

    let layer = discover_package_layer(&layout, PackageLayerOptions::new(true));
    assert!(layer.diagnostics.is_empty(), "{:?}", layer.diagnostics);

    let u_skill = layer
        .resources
        .skill("user-pkg-skill")
        .expect("user package skill");
    assert_eq!(u_skill.origin.scope, SkillOriginScope::UserPackage);
    assert_eq!(u_skill.origin.provider_id.as_deref(), Some("user-pkg"));
    assert_eq!(u_skill.origin.filter_scope(), ResourceScope::Package);

    let p_skill = layer
        .resources
        .skill("proj-pkg-skill")
        .expect("project package skill");
    assert_eq!(p_skill.origin.scope, SkillOriginScope::ProjectPackage);
    assert_eq!(p_skill.origin.provider_id.as_deref(), Some("proj-pkg"));
    assert_eq!(p_skill.origin.filter_scope(), ResourceScope::Package);

    // `-package:*` filters both package skills cleanly.
    let filtered = discover_package_layer(
        &layout,
        PackageLayerOptions::new(true)
            .with_filters(ResourceFilterSet::parse(["-package:*"]).unwrap()),
    );
    assert!(
        filtered.resources.skills.is_empty(),
        "{:?}",
        filtered.resources.skills
    );
}

#[test]
fn runtime_session_filter_before_override_falls_back_to_user_skill() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/shared/SKILL.md"),
        "---\ndescription: from-user\n---\nuser body\n",
    );
    write_file(
        &workspace.join(".host/skills/shared/SKILL.md"),
        "---\ndescription: from-project\n---\nproject body\n",
    );

    let config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        trust_project: true,
        ..RuntimeConfig::default()
    };
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "BASE_URL"),
        "gpt-4o-mini",
        &|_| None,
    )
    .unwrap();

    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let hooks = RuntimeHooks::new()
        .with_resource_filters(ResourceFilterSet::parse(["-project:skills/shared"]).unwrap());

    let session = RuntimeSession::new(
        SessionPaths::new(&workspace, ".host").with_config_dir(&config_dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap();

    let shared = session
        .resources()
        .skill("shared")
        .expect("user skill must survive when project override is filtered in RuntimeSession");
    assert_eq!(shared.origin.scope, SkillOriginScope::User);
    assert_eq!(shared.description, "from-user");
    assert_eq!(shared.read_body_sync().unwrap(), "user body");
}
