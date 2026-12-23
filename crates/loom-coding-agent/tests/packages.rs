use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::prompt::build_system_prompt;
use loom_coding_agent::session::CodingSession;
use loom_packages::{
    Consent, InstallOptions, LinkOptions, LockedPackage, Lockfile, PackageConfig, PackageManager,
    PackageScope, package_tree_digest,
};
use loom_protocol::results::CommandKind;
use loom_resources::ResourceSource;
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn toml_list(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

#[allow(clippy::too_many_arguments)]
fn write_package_source(
    dir: &Path,
    name: &str,
    version: &str,
    requires: &[&str],
    skills: &[&str],
    prompts: &[&str],
    main_lua: &str,
) {
    let mut manifest = format!("name = \"{name}\"\nversion = \"{version}\"\n");
    manifest.push_str("description = \"Test package\"\n");
    if !requires.is_empty() {
        manifest.push_str(&format!("requires = {}\n", toml_list(requires)));
    }
    if !skills.is_empty() {
        manifest.push_str(&format!("skills = {}\n", toml_list(skills)));
    }
    if !prompts.is_empty() {
        manifest.push_str(&format!("prompts = {}\n", toml_list(prompts)));
    }
    write_file(&dir.join("manifest.toml"), &manifest);
    write_file(&dir.join("main.lua"), main_lua);
}

fn test_config(trust_project: bool) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project,
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn session_with(workspace: &Path, config: Config) -> (CodingSession, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::new_with_provider(workspace, config, provider.clone()).unwrap();
    (session, provider)
}

fn project_manager(workspace: &Path) -> PackageManager {
    let layout = loom_layout::WorkspaceLayout::new(workspace, ".loom")
        .with_config_dir(workspace.join("config"));
    let config = PackageConfig::from_layout(&layout)
        .unwrap()
        .with_project_trusted(true);
    PackageManager::new(config)
}

fn lock_project_package(workspace: &Path, dir: &Path, name: &str, version: &str) {
    let root = workspace.join(".loom/packages");
    let relative = dir
        .strip_prefix(&root)
        .expect("package dir must live under .loom/packages");
    let digest = package_tree_digest(dir).unwrap();
    let lock_path = workspace.join(".loom/packages.lock");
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

async fn install_project(workspace: &Path, source: &Path) {
    project_manager(workspace)
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

const PACKAGE_TOOL: &str = r#"
loom.register_tool{
  name = "pkg_tool",
  description = "Package tool",
  execute = function(args, ctx) return "from-package" end,
}
"#;

#[tokio::test]
async fn installed_package_loads_extension_and_bundled_resources() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/demo-pkg");
    write_package_source(
        &source,
        "demo-pkg",
        "1.0.0",
        &["tool:register"],
        &["skills/guide", "skills/inline.md"],
        &["prompts/review.md"],
        PACKAGE_TOOL,
    );
    write_file(
        &source.join("skills/guide/SKILL.md"),
        "---\nname: pkg-guide\ndescription: Package guide\n---\nUse the package guide.\n",
    );
    write_file(
        &source.join("skills/inline.md"),
        "---\nname: pkg-inline\ndescription: Inline skill\n---\nInline body.\n",
    );
    write_file(
        &source.join("prompts/review.md"),
        "---\ndescription: Package review\n---\nReview $1 carefully.\n",
    );

    // Disk resources are overridden by same-named bundled package entries.
    write_file(
        &workspace.join(".loom/skills/pkg-guide/SKILL.md"),
        "---\nname: pkg-guide\ndescription: Disk guide\n---\nDisk body.\n",
    );
    write_file(
        &workspace.join(".loom/prompts/review.md"),
        "---\ndescription: Disk review\n---\nDisk review body.\n",
    );

    install_project(&workspace, &source).await;
    assert!(
        workspace
            .join(".loom/packages/demo-pkg/1.0.0/manifest.toml")
            .is_file()
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    let guide = resources.skill("pkg-guide").expect("bundled dir skill");
    assert_eq!(guide.description, "Package guide");
    assert_eq!(guide.body, "Use the package guide.");
    let inline = resources.skill("pkg-inline").expect("bundled file skill");
    assert_eq!(inline.description, "Inline skill");
    let review = resources.template("review").expect("bundled prompt");
    assert_eq!(review.description.as_deref(), Some("Package review"));
    assert_eq!(review.render_args("diff"), "Review diff carefully.");

    let prompt = build_system_prompt(&workspace, &[], &resources);
    assert!(prompt.contains("- pkg-guide: Package guide"), "{prompt}");
    assert!(prompt.contains("- pkg-inline: Inline skill"), "{prompt}");

    let commands = session.command_infos();
    let by_name: Vec<(&str, CommandKind)> = commands
        .iter()
        .map(|info| (info.name.as_str(), info.kind))
        .collect();
    assert!(
        by_name.contains(&("skill:pkg-guide", CommandKind::Skill)),
        "{by_name:?}"
    );
    assert!(
        by_name.contains(&("skill:pkg-inline", CommandKind::Skill)),
        "{by_name:?}"
    );
    assert!(
        by_name.contains(&("review", CommandKind::Template)),
        "{by_name:?}"
    );

    let guide_output = session.run_command("pkg-guide", "").await.unwrap();
    assert!(guide_output.contains("Skill directory:"), "{guide_output}");
    assert!(guide_output.contains("skills/guide"), "{guide_output}");
    assert!(
        guide_output.contains("Use the package guide."),
        "{guide_output}"
    );
    assert_eq!(
        session.run_command("review", "src").await.unwrap(),
        "Review src carefully."
    );

    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"pkg_tool".to_string()), "{names:?}");
        let (_, extensions) = session.extension_infos();
        assert!(
            extensions.iter().any(|info| info.name == "demo-pkg"),
            "{extensions:?}"
        );
    }
    #[cfg(not(feature = "scripting"))]
    {
        assert!(!tool_names(&session).contains(&"pkg_tool".to_string()));
    }

    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn reload_picks_up_package_install_file_edits_and_remove() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/reload-pkg");
    write_package_source(
        &source,
        "reload-pkg",
        "1.0.0",
        &["tool:register"],
        &["skills/reload-skill.md"],
        &["prompts/reload-prompt.md"],
        r#"
loom.register_tool{
  name = "reload_tool",
  description = "Reload tool",
  execute = function(args, ctx) return "loaded" end,
}
"#,
    );
    write_file(
        &source.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v1.\n",
    );
    write_file(
        &source.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v1 $1.\n",
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert!(session.resources().skill("reload-skill").is_none());
    assert!(session.resources().template("reload-prompt").is_none());
    assert!(!session.reload_extensions());

    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        session.resources().skill("reload-skill").unwrap().body,
        "Skill v1."
    );
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v1 now."
    );
    #[cfg(feature = "scripting")]
    assert!(
        tool_names(&session).contains(&"reload_tool".to_string()),
        "{:?}",
        tool_names(&session)
    );
    assert!(!session.reload_extensions(), "reload is idempotent");

    write_file(
        &source.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v2 $1.\n",
    );
    write_file(
        &source.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v2.\n",
    );
    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v2 now."
    );
    assert_eq!(
        session.resources().skill("reload-skill").unwrap().body,
        "Skill v2."
    );
    assert!(!session.reload_extensions());

    let removed = project_manager(&workspace)
        .remove(PackageScope::Project, "reload-pkg")
        .unwrap();
    assert_eq!(removed.name, "reload-pkg");
    assert!(session.reload_extensions());
    assert!(session.resources().skill("reload-skill").is_none());
    assert!(session.resources().template("reload-prompt").is_none());
    #[cfg(feature = "scripting")]
    assert!(!tool_names(&session).contains(&"reload_tool".to_string()));
    assert!(!session.reload_extensions());
}

#[test]
fn untrusted_project_packages_are_not_discovered() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let package = workspace.join(".loom/packages/untrusted/1.0.0");
    write_file(
        &package.join("manifest.toml"),
        "name = \"untrusted\"\nversion = \"1.0.0\"\nskills = [\"s.md\"]\n",
    );
    write_file(&package.join("main.lua"), "");
    write_file(
        &package.join("s.md"),
        "---\nname: untrusted-skill\ndescription: Untrusted\n---\nBody.\n",
    );

    let (session, _provider) = session_with(&workspace, test_config(false));
    assert!(session.resources().skill("untrusted-skill").is_none());
}

#[test]
fn invalid_bundled_resources_and_escapes_are_reported_without_crashing() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let root = workspace.join(".loom/packages");

    let bad_resource = root.join("bad-resource/1.0.0");
    write_file(
        &bad_resource.join("manifest.toml"),
        "name = \"bad-resource\"\nversion = \"1.0.0\"\nskills = [\"skills/ok.md\", \"skills/missing.md\"]\n",
    );
    write_file(&bad_resource.join("main.lua"), "");
    write_file(
        &bad_resource.join("skills/ok.md"),
        "---\nname: ok-skill\ndescription: Ok\n---\nOk body.\n",
    );
    lock_project_package(&workspace, &bad_resource, "bad-resource", "1.0.0");

    let bad_prompt = root.join("bad-prompt/1.0.0");
    write_file(
        &bad_prompt.join("manifest.toml"),
        "name = \"bad-prompt\"\nversion = \"1.0.0\"\nprompts = [\"prompts/not-markdown.txt\"]\n",
    );
    write_file(&bad_prompt.join("main.lua"), "");
    write_file(&bad_prompt.join("prompts/not-markdown.txt"), "plain text");
    lock_project_package(&workspace, &bad_prompt, "bad-prompt", "1.0.0");

    // A manifest with a lexical traversal path is rejected by manifest parsing
    // and skipped during discovery.
    let traversal = root.join("escape-pkg/1.0.0");
    write_file(
        &traversal.join("manifest.toml"),
        "name = \"escape-pkg\"\nversion = \"1.0.0\"\nskills = [\"../outside.md\"]\n",
    );
    write_file(&traversal.join("main.lua"), "");
    lock_project_package(&workspace, &traversal, "escape-pkg", "1.0.0");

    let outside = dir.path().join("outside.md");
    write_file(
        &outside,
        "---\nname: escaped-skill\ndescription: Escaped\n---\nEscaped body.\n",
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = dir.path().join("linked-source");
        write_file(
            &real.join("manifest.toml"),
            "name = \"linked-pkg\"\nversion = \"1.0.0\"\nskills = [\"s.md\"]\n",
        );
        write_file(&real.join("main.lua"), "");
        write_file(
            &real.join("s.md"),
            "---\nname: linked-skill\ndescription: Linked\n---\nLinked body.\n",
        );
        symlink(&real, root.join("linked-pkg")).unwrap();

        let manifest_link = root.join("linked-manifest/1.0.0");
        write_file(&manifest_link.join("main.lua"), "");
        symlink(
            real.join("manifest.toml"),
            manifest_link.join("manifest.toml"),
        )
        .unwrap();
    }

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    assert!(
        resources.skill("ok-skill").is_none(),
        "a package with a broken declared resource is rejected whole"
    );
    assert!(resources.skill("escaped-skill").is_none());
    assert!(resources.skill("linked-skill").is_none());

    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(joined.contains("missing.md"), "{joined}");
    assert!(joined.contains("not-markdown.txt"), "{joined}");
    assert!(joined.contains("invalid package manifest"), "{joined}");
    assert!(joined.contains("unlocked"), "{joined}");
    #[cfg(unix)]
    assert!(
        joined.contains("unlocked package path is not a plain directory")
            || joined.contains("unlocked package version path is not a plain directory"),
        "{joined}"
    );
    assert!(
        !errors.iter().any(|error| error.contains("escaped-skill")),
        "escape-pkg manifest must be skipped: {joined}"
    );
    assert!(session.take_extension_errors().is_empty());
}

#[test]
fn packages_registry_is_user_layer_only() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    write_file(
        &user_path,
        "[packages]\nregistry = \"file:///tmp/user-index.json\"\n",
    );
    write_file(
        &project_path,
        "[packages]\nregistry = \"/tmp/project-index.json\"\n",
    );

    let both = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(
        both.packages.registry.as_deref(),
        Some("file:///tmp/user-index.json")
    );
    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert!(project_only.packages.registry.is_none());
}

#[test]
fn invalid_installed_packages_do_not_contribute_resources_or_capabilities() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let root = workspace.join(".loom/packages");

    let bad_api = root.join("bad-api/1.0.0");
    write_file(
        &bad_api.join("manifest.toml"),
        "name = \"bad-api\"\nversion = \"1.0.0\"\napi_version = \"2\"\nskills = [\"s.md\"]\n",
    );
    write_file(&bad_api.join("main.lua"), PACKAGE_TOOL);
    write_file(
        &bad_api.join("s.md"),
        "---\nname: bad-api-skill\ndescription: Bad API\n---\nBody.\n",
    );
    lock_project_package(&workspace, &bad_api, "bad-api", "1.0.0");

    let bad_requirement = root.join("bad-req/1.0.0");
    write_file(
        &bad_requirement.join("manifest.toml"),
        "name = \"bad-req\"\nversion = \"1.0.0\"\nrequires = [\"tool:missing\"]\nskills = [\"s.md\"]\n",
    );
    write_file(&bad_requirement.join("main.lua"), PACKAGE_TOOL);
    write_file(
        &bad_requirement.join("s.md"),
        "---\nname: bad-requirement-skill\ndescription: Bad requirement\n---\nBody.\n",
    );
    lock_project_package(&workspace, &bad_requirement, "bad-req", "1.0.0");

    let bad_entry = root.join("bad-entry/1.0.0");
    write_file(
        &bad_entry.join("manifest.toml"),
        "name = \"bad-entry\"\nversion = \"1.0.0\"\nentry = \"missing.lua\"\nskills = [\"s.md\"]\n",
    );
    write_file(
        &bad_entry.join("s.md"),
        "---\nname: bad-entry-skill\ndescription: Missing entry\n---\nBody.\n",
    );
    lock_project_package(&workspace, &bad_entry, "bad-entry", "1.0.0");

    let bad_sha = root.join("bad-sha/1.0.0");
    write_file(
        &bad_sha.join("manifest.toml"),
        &format!(
            "name = \"bad-sha\"\nversion = \"1.0.0\"\nentry = \"main.lua\"\nsha256 = \"{}\"\nskills = [\"s.md\"]\n",
            "0".repeat(64)
        ),
    );
    write_file(&bad_sha.join("main.lua"), PACKAGE_TOOL);
    write_file(
        &bad_sha.join("s.md"),
        "---\nname: bad-sha-skill\ndescription: Bad sha\n---\nBody.\n",
    );
    lock_project_package(&workspace, &bad_sha, "bad-sha", "1.0.0");

    // Invalid packages must not make their bundled skills available as host
    // capabilities to other packages either.
    let uses_shadow = root.join("uses-shadow/1.0.0");
    write_file(
        &uses_shadow.join("manifest.toml"),
        "name = \"uses-shadow\"\nversion = \"1.0.0\"\nrequires = [\"skill:bad-api-skill\"]\nskills = [\"s.md\"]\n",
    );
    write_file(&uses_shadow.join("main.lua"), PACKAGE_TOOL);
    write_file(
        &uses_shadow.join("s.md"),
        "---\nname: uses-shadow-skill\ndescription: Uses shadow\n---\nBody.\n",
    );
    lock_project_package(&workspace, &uses_shadow, "uses-shadow", "1.0.0");

    let good = root.join("good/1.0.0");
    write_file(
        &good.join("manifest.toml"),
        "name = \"good\"\nversion = \"1.0.0\"\nrequires = [\"mode:plan\", \"tool:register\"]\nskills = [\"s.md\"]\n",
    );
    write_file(
        &good.join("main.lua"),
        r#"
loom.register_tool{
  name = "good_pkg_tool",
  execute = function(args, ctx) return "good" end,
}
"#,
    );
    write_file(
        &good.join("s.md"),
        "---\nname: good-pkg-skill\ndescription: Good package\n---\nGood body.\n",
    );
    lock_project_package(&workspace, &good, "good", "1.0.0");

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    assert!(resources.skill("good-pkg-skill").is_some());
    for invalid in [
        "bad-api-skill",
        "bad-requirement-skill",
        "bad-entry-skill",
        "bad-sha-skill",
        "uses-shadow-skill",
    ] {
        assert!(
            resources.skill(invalid).is_none(),
            "invalid package contributed {invalid}: {:?}",
            resources.errors
        );
    }
    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(joined.contains("requires extension API"), "{joined}");
    assert!(
        joined.contains("missing requirement: tool:missing"),
        "{joined}"
    );
    assert!(
        joined.contains("missing requirement: skill:bad-api-skill"),
        "{joined}"
    );
    assert!(joined.contains("missing.lua"), "{joined}");
    assert!(joined.contains("sha256 mismatch"), "{joined}");
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"good_pkg_tool".to_string()), "{names:?}");
    }
}

#[tokio::test]
async fn installed_package_discovery_selects_one_active_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/versioned");
    write_package_source(
        &source,
        "versioned",
        "0.2.0",
        &["tool:register"],
        &["s.md"],
        &[],
        r#"
loom.register_tool{
  name = "versioned_tool",
  execute = function(args, ctx) return "old" end,
}
loom.register_tool{
  name = "stale_only_tool",
  execute = function(args, ctx) return "stale" end,
}
"#,
    );
    write_file(
        &source.join("s.md"),
        "---\nname: versioned-skill\ndescription: Old\n---\nOld body.\n",
    );
    install_project(&workspace, &source).await;

    write_package_source(
        &source,
        "versioned",
        "0.10.0",
        &["tool:register"],
        &["s.md"],
        &[],
        r#"
loom.register_tool{
  name = "versioned_tool",
  execute = function(args, ctx) return "new" end,
}
"#,
    );
    write_file(
        &source.join("s.md"),
        "---\nname: versioned-skill\ndescription: New\n---\nNew body.\n",
    );
    project_manager(&workspace)
        .update(PackageScope::Project, Some("versioned"), &Consent::new())
        .await
        .unwrap();
    assert!(
        workspace
            .join(".loom/packages/versioned/0.2.0/manifest.toml")
            .is_file(),
        "previous generation is retained on disk"
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let skill = session
        .resources()
        .skill("versioned-skill")
        .expect("active version skill");
    assert_eq!(skill.body, "New body.");
    let errors = session.take_extension_errors();
    assert!(
        errors.is_empty(),
        "retained previous generation must not be reported unlocked: {errors:?}"
    );
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"versioned_tool".to_string()), "{names:?}");
        assert!(!names.contains(&"stale_only_tool".to_string()), "{names:?}");
    }
}

#[tokio::test]
async fn lockfile_pins_active_installed_package_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/locked");
    write_package_source(
        &source,
        "locked",
        "1.0.0",
        &["tool:register"],
        &["s.md"],
        &[],
        "loom.register_tool{ name = \"locked_tool\", execute = function(args, ctx) return \"1.0.0\" end }\n",
    );
    write_file(
        &source.join("s.md"),
        "---\nname: locked-skill\ndescription: Locked\n---\nLocked body.\n",
    );
    install_project(&workspace, &source).await;

    // A newer version directory that is not in the lockfile is unlocked and
    // cannot win over the pinned installed version.
    let newer = workspace.join(".loom/packages/locked/2.0.0");
    write_package_source(
        &newer,
        "locked",
        "2.0.0",
        &["tool:register"],
        &["s.md"],
        &[],
        "loom.register_tool{ name = \"latest_only_tool\", execute = function(args, ctx) return \"2.0.0\" end }\n",
    );
    write_file(
        &newer.join("s.md"),
        "---\nname: locked-skill\ndescription: Latest\n---\nLatest body.\n",
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let skill = session
        .resources()
        .skill("locked-skill")
        .expect("locked version skill");
    assert_eq!(skill.body, "Locked body.");
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"locked_tool".to_string()), "{names:?}");
        assert!(
            !names.contains(&"latest_only_tool".to_string()),
            "{names:?}"
        );
    }
    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(joined.contains("unlocked"), "{joined}");
    assert!(joined.contains("2.0.0"), "{joined}");
}

#[tokio::test]
async fn tampered_installed_package_is_skipped_with_visible_diagnostic() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/tamper-pkg");
    write_package_source(
        &source,
        "tamper-pkg",
        "1.0.0",
        &["tool:register"],
        &["s.md"],
        &[],
        "-- tamper package\n",
    );
    write_file(
        &source.join("s.md"),
        "---\nname: tamper-skill\ndescription: Tamper\n---\nTamper body.\n",
    );
    install_project(&workspace, &source).await;

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert_eq!(
        session.resources().skill("tamper-skill").unwrap().body,
        "Tamper body."
    );

    let installed = workspace.join(".loom/packages/tamper-pkg/1.0.0");
    write_file(
        &installed.join("s.md"),
        "---\nname: tamper-skill\ndescription: Tamper\n---\nTampered body.\n",
    );
    assert!(session.reload_extensions());
    assert!(session.resources().skill("tamper-skill").is_none());
    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(joined.contains("digest mismatch"), "{joined}");
    assert!(joined.contains("tamper-pkg"), "{joined}");

    // Mutating commands fail on the inconsistent installed tree instead of
    // overwriting the lockfile.
    let error = project_manager(&workspace)
        .remove(PackageScope::Project, "tamper-pkg")
        .unwrap_err();
    assert!(error.to_string().contains("digest mismatch"), "{error}");
}

#[cfg(feature = "scripting")]
fn lifecycle_stages(session: &CodingSession) -> Vec<(String, Option<String>)> {
    session
        .load_session()
        .unwrap()
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            loom_session::EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace.starts_with("extension:") && namespace.ends_with(":lifecycle") => {
                let stage = data["stage"].as_str().unwrap_or("").to_string();
                let reason = data["reason"].as_str().map(str::to_string);
                Some((stage, reason))
            }
            _ => None,
        })
        .collect()
}

#[cfg(feature = "scripting")]
fn lifecycle_script(prefix: &str, tool: &str) -> String {
    format!(
        r#"
loom.append_entry{{ namespace = "lifecycle", data = {{ stage = "{prefix}_load" }} }}
loom.on("session_start", function(ev)
  loom.append_entry{{ namespace = "lifecycle", data = {{ stage = "{prefix}_start", reason = ev.reason }} }}
end)
loom.on("session_shutdown", function(ev)
  loom.append_entry{{ namespace = "lifecycle", data = {{ stage = "{prefix}_shutdown", reason = ev.reason }} }}
end)
loom.register_tool{{
  name = "{tool}",
  execute = function(args, ctx) return "{prefix}" end,
}}
"#
    )
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn package_add_and_remove_run_reload_lifecycle_in_order() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    write_file(
        &workspace.join(".loom/extensions/lifecycle.lua"),
        &lifecycle_script("ws", "ws_lifecycle_tool"),
    );
    let source = dir.path().join("source/life-pkg");
    write_file(
        &source.join("manifest.toml"),
        "name = \"life-pkg\"\nversion = \"1.0.0\"\nrequires = [\"session:write\", \"event:subscribe\", \"hook:register\", \"tool:register\"]\n",
    );
    write_file(
        &source.join("main.lua"),
        &lifecycle_script("pkg", "pkg_lifecycle_tool"),
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert_eq!(
        lifecycle_stages(&session),
        vec![
            ("ws_load".to_string(), None),
            ("ws_start".to_string(), Some("initial".to_string())),
        ]
    );

    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        lifecycle_stages(&session)[2..],
        [
            ("ws_shutdown".to_string(), Some("reload".to_string())),
            ("ws_load".to_string(), None),
            ("pkg_load".to_string(), None),
            ("ws_start".to_string(), Some("reload".to_string())),
            ("pkg_start".to_string(), Some("reload".to_string())),
        ]
    );
    let names = tool_names(&session);
    assert!(
        names.contains(&"ws_lifecycle_tool".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"pkg_lifecycle_tool".to_string()),
        "{names:?}"
    );

    project_manager(&workspace)
        .remove(PackageScope::Project, "life-pkg")
        .unwrap();
    assert!(session.reload_extensions());
    let stages = lifecycle_stages(&session);
    assert_eq!(
        stages[7..],
        [
            ("ws_shutdown".to_string(), Some("reload".to_string())),
            ("pkg_shutdown".to_string(), Some("reload".to_string())),
            ("ws_load".to_string(), None),
            ("ws_start".to_string(), Some("reload".to_string())),
        ]
    );
    let names = tool_names(&session);
    assert!(
        names.contains(&"ws_lifecycle_tool".to_string()),
        "{names:?}"
    );
    assert!(
        !names.contains(&"pkg_lifecycle_tool".to_string()),
        "{names:?}"
    );
}

#[tokio::test]
async fn package_manifest_themes_filters_and_subagent_definitions_load() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/feature-pkg");
    write_file(
        &source.join("manifest.toml"),
        r#"name = "feature-pkg"
version = "1.0.0"
description = "Feature package"
skills = ["skills/visible.md", "skills/hidden.md"]
prompts = ["prompts/shown.md", "prompts/dropped.md"]
themes = ["themes/neon.json"]
subagents = ["agents/reviewer.json", "agents/lint.toml"]
resource_filters = ["!skills/hidden*", "!prompts/dropped*"]
"#,
    );
    write_file(&source.join("main.lua"), "-- feature package\n");
    write_file(
        &source.join("skills/visible.md"),
        "---\nname: visible-skill\ndescription: Visible\n---\nVisible body.\n",
    );
    write_file(
        &source.join("skills/hidden.md"),
        "---\nname: hidden-skill\ndescription: Hidden\n---\nHidden body.\n",
    );
    write_file(
        &source.join("prompts/shown.md"),
        "---\ndescription: Shown prompt\n---\nShown $1.\n",
    );
    write_file(
        &source.join("prompts/dropped.md"),
        "---\ndescription: Dropped prompt\n---\nDropped $1.\n",
    );
    write_file(
        &source.join("themes/neon.json"),
        "{\"name\":\"neon\",\"description\":\"Neon theme\",\"colors\":{\"accent\":\"#ff00ff\"}}\n",
    );
    write_file(
        &source.join("agents/reviewer.json"),
        "{\"name\":\"reviewer\",\"description\":\"Reviews code from package\",\"prompt\":\"REVIEW PROMPT\",\"tools\":[\"read\"]}\n",
    );
    write_file(
        &source.join("agents/lint.toml"),
        "name = \"lint\"\ndescription = \"Lint from package\"\nprompt = \"LINT PROMPT\"\n",
    );
    install_project(&workspace, &source).await;

    // A package whose subagent definition is invalid is rejected as a whole
    // with a visible diagnostic.
    let bad_agent = workspace.join(".loom/packages/bad-agent/1.0.0");
    write_file(
        &bad_agent.join("manifest.toml"),
        "name = \"bad-agent\"\nversion = \"1.0.0\"\nsubagents = [\"agents/bad.json\"]\n",
    );
    write_file(&bad_agent.join("main.lua"), "-- bad agent\n");
    write_file(&bad_agent.join("agents/bad.json"), "{}\n");
    lock_project_package(&workspace, &bad_agent, "bad-agent", "1.0.0");

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    assert!(resources.skill("visible-skill").is_some());
    assert!(resources.skill("hidden-skill").is_none());
    assert!(resources.template("shown").is_some());
    assert!(resources.template("dropped").is_none());
    let theme = resources.theme("neon").expect("package theme");
    assert_eq!(theme.description.as_deref(), Some("Neon theme"));
    assert_eq!(theme.source, ResourceSource::Project);
    assert_eq!(theme.data["colors"]["accent"], "#ff00ff");

    let delegate = session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    let description = delegate.description();
    assert!(
        description
            .lines()
            .any(|line| line == "reviewer: Reviews code from package"),
        "{description}"
    );
    assert!(
        description
            .lines()
            .any(|line| line == "lint: Lint from package"),
        "{description}"
    );
    let errors = session.take_extension_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("invalid subagent definition")),
        "{errors:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn linked_package_is_discovered_in_place_and_reloads_source_edits() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/linked-dev");
    write_file(
        &source.join("manifest.toml"),
        "name = \"linked-dev\"\nversion = \"1.0.0\"\nskills = [\"skills/linked.md\"]\nthemes = [\"themes/linked-theme.json\"]\n",
    );
    write_file(&source.join("main.lua"), "-- linked\n");
    write_file(
        &source.join("skills/linked.md"),
        "---\nname: linked-skill\ndescription: Linked\n---\nLinked v1.\n",
    );
    write_file(
        &source.join("themes/linked-theme.json"),
        "{\"name\":\"linked-theme\"}\n",
    );

    project_manager(&workspace)
        .link_local(
            PackageScope::Project,
            "linked-dev",
            &source,
            &LinkOptions::new().with_developer_mode(true),
            &Consent::new(),
        )
        .unwrap();
    assert!(!workspace.join(".loom/packages/linked-dev").exists());

    let mut config = test_config(true);
    config.trust_project = true;
    let (mut session, _provider) = session_with(&workspace, config);
    assert_eq!(
        session.resources().skill("linked-skill").unwrap().body,
        "Linked v1."
    );
    assert!(session.resources().theme("linked-theme").is_some());
    assert!(session.take_extension_errors().is_empty());

    write_file(
        &source.join("skills/linked.md"),
        "---\nname: linked-skill\ndescription: Linked\n---\nLinked v2.\n",
    );
    assert!(session.reload_extensions());
    assert_eq!(
        session.resources().skill("linked-skill").unwrap().body,
        "Linked v2."
    );

    project_manager(&workspace)
        .unlink_local(PackageScope::Project, "linked-dev")
        .unwrap();
    assert!(session.reload_extensions());
    assert!(session.resources().skill("linked-skill").is_none());
}
