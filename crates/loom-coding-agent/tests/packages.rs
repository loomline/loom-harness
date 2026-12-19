use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::prompt::build_system_prompt;
use loom_coding_agent::session::CodingSession;
use loom_packages::{
    Consent, InstallOptions, LinkOptions, LockedPackage, Lockfile, PackageConfig, PackageManager,
    PackageScope,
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
        by_name.contains(&("pkg-guide", CommandKind::Skill)),
        "{by_name:?}"
    );
    assert!(
        by_name.contains(&("pkg-inline", CommandKind::Skill)),
        "{by_name:?}"
    );
    assert!(
        by_name.contains(&("review", CommandKind::Template)),
        "{by_name:?}"
    );

    assert_eq!(
        session.run_command("pkg-guide", "").await.unwrap(),
        "Use the package guide."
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

    let installed = workspace.join(".loom/packages/reload-pkg/1.0.0");
    write_file(
        &installed.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v2 $1.\n",
    );
    assert!(session.reload_extensions());
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v2 now."
    );
    assert!(!session.reload_extensions());

    write_file(
        &installed.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v2.\n",
    );
    assert!(session.reload_extensions());
    assert_eq!(
        session.resources().skill("reload-skill").unwrap().body,
        "Skill v2."
    );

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

    // A valid manifest with one good and several broken bundled paths.
    let bad = workspace.join(".loom/packages/bad-pkg/1.0.0");
    write_file(
        &bad.join("manifest.toml"),
        "name = \"bad-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/ok.md\", \"skills/link.md\", \"skills/missing.md\"]\nprompts = [\"prompts/not-markdown.txt\"]\n",
    );
    write_file(&bad.join("main.lua"), "");
    write_file(
        &bad.join("skills/ok.md"),
        "---\nname: ok-skill\ndescription: Ok\n---\nOk body.\n",
    );
    let outside = dir.path().join("outside.md");
    write_file(
        &outside,
        "---\nname: escaped-skill\ndescription: Escaped\n---\nEscaped body.\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, bad.join("skills/link.md")).unwrap();
    write_file(&bad.join("prompts/not-markdown.txt"), "plain text");

    // A manifest with a lexical traversal path is rejected by manifest parsing
    // and skipped during discovery.
    let traversal = workspace.join(".loom/packages/escape-pkg/1.0.0");
    write_file(
        &traversal.join("manifest.toml"),
        "name = \"escape-pkg\"\nversion = \"1.0.0\"\nskills = [\"../outside.md\"]\n",
    );
    write_file(&traversal.join("main.lua"), "");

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
        symlink(&real, workspace.join(".loom/packages/linked-pkg")).unwrap();

        let manifest_link = workspace.join(".loom/packages/linked-manifest/1.0.0");
        write_file(&manifest_link.join("main.lua"), "");
        symlink(
            real.join("manifest.toml"),
            manifest_link.join("manifest.toml"),
        )
        .unwrap();
    }

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    assert!(resources.skill("ok-skill").is_some());
    assert!(resources.skill("escaped-skill").is_none());
    assert!(resources.skill("linked-skill").is_none());
    assert!(resources.skill("ok-skill").is_some());

    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(
        errors.iter().any(|error| error.contains("missing.md")),
        "{joined}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("bundled prompt must be a markdown file")),
        "{joined}"
    );
    #[cfg(unix)]
    assert!(
        errors
            .iter()
            .any(|error| error.contains("symbolic links are not allowed")),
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

    let bad_entry = root.join("bad-entry/1.0.0");
    write_file(
        &bad_entry.join("manifest.toml"),
        "name = \"bad-entry\"\nversion = \"1.0.0\"\nentry = \"missing.lua\"\nskills = [\"s.md\"]\n",
    );
    write_file(
        &bad_entry.join("s.md"),
        "---\nname: bad-entry-skill\ndescription: Missing entry\n---\nBody.\n",
    );

    let bad_sha = root.join("bad-sha/1.0.0");
    write_file(
        &bad_sha.join("manifest.toml"),
        &format!(
            "name = \"bad-sha\"\nversion = \"1.0.0\"\nsha256 = \"{}\"\nskills = [\"s.md\"]\n",
            "0".repeat(64)
        ),
    );
    write_file(&bad_sha.join("main.lua"), PACKAGE_TOOL);
    write_file(
        &bad_sha.join("s.md"),
        "---\nname: bad-sha-skill\ndescription: Bad sha\n---\nBody.\n",
    );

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
    assert!(joined.contains("missing entry script"), "{joined}");
    assert!(joined.contains("sha256 mismatch"), "{joined}");
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"good_pkg_tool".to_string()), "{names:?}");
    }
}

#[test]
fn installed_package_discovery_selects_one_active_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let root = workspace.join(".loom/packages");

    let old = root.join("versioned/0.2.0");
    write_file(
        &old.join("manifest.toml"),
        "name = \"versioned\"\nversion = \"0.2.0\"\nrequires = [\"tool:register\"]\nskills = [\"s.md\"]\n",
    );
    write_file(
        &old.join("main.lua"),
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
        &old.join("s.md"),
        "---\nname: versioned-skill\ndescription: Old\n---\nOld body.\n",
    );

    let new = root.join("versioned/0.10.0");
    write_file(
        &new.join("manifest.toml"),
        "name = \"versioned\"\nversion = \"0.10.0\"\nrequires = [\"tool:register\"]\nskills = [\"s.md\"]\n",
    );
    write_file(
        &new.join("main.lua"),
        r#"
loom.register_tool{
  name = "versioned_tool",
  execute = function(args, ctx) return "new" end,
}
"#,
    );
    write_file(
        &new.join("s.md"),
        "---\nname: versioned-skill\ndescription: New\n---\nNew body.\n",
    );

    let (session, _provider) = session_with(&workspace, test_config(true));
    let skill = session
        .resources()
        .skill("versioned-skill")
        .expect("active version skill");
    assert_eq!(skill.body, "New body.");
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"versioned_tool".to_string()), "{names:?}");
        assert!(!names.contains(&"stale_only_tool".to_string()), "{names:?}");
    }
}

#[test]
fn lockfile_pins_active_installed_package_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let root = workspace.join(".loom/packages");

    for (version, description, body, tool) in [
        ("1.0.0", "Locked", "Locked body.", "locked_tool"),
        ("2.0.0", "Latest", "Latest body.", "latest_only_tool"),
    ] {
        let pkg = root.join(format!("locked/{version}"));
        write_file(
            &pkg.join("manifest.toml"),
            &format!(
                "name = \"locked\"\nversion = \"{version}\"\nrequires = [\"tool:register\"]\nskills = [\"s.md\"]\n"
            ),
        );
        write_file(
            &pkg.join("main.lua"),
            &format!(
                "loom.register_tool{{ name = \"{tool}\", execute = function(args, ctx) return \"{version}\" end }}\n"
            ),
        );
        write_file(
            &pkg.join("s.md"),
            &format!("---\nname: locked-skill\ndescription: {description}\n---\n{body}\n"),
        );
    }

    let mut lockfile = Lockfile::new();
    lockfile.upsert(LockedPackage {
        name: "locked".to_string(),
        version: "1.0.0".to_string(),
        source: "local:/tmp/locked".to_string(),
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: None,
        digest: None,
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile
        .save(&workspace.join(".loom/packages.lock"))
        .unwrap();

    let (session, _provider) = session_with(&workspace, test_config(true));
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
subagents = ["agents/reviewer.json", "agents/lint.toml", "agents/bad.json"]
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
    write_file(&source.join("agents/bad.json"), "{}\n");

    install_project(&workspace, &source).await;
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
