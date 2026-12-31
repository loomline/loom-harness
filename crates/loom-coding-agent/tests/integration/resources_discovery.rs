use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::config::Config;
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_resources::{ResourceSource, SkillOriginScope};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn workspace_and_config_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    (dir, workspace, config_dir)
}

fn write_script(workspace: &Path, name: &str, contents: &str) {
    write_file(
        &workspace.join(".loom").join("extensions").join(name),
        contents,
    );
}

fn write_skill(root: &Path, dir_name: &str, name: &str, description: &str, body: &str) {
    write_file(
        &root.join("skills").join(dir_name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    );
}

fn write_prompt(root: &Path, file: &str, description: &str, body: &str) {
    write_file(
        &root.join("prompts").join(file),
        &format!("---\ndescription: {description}\n---\n{body}\n"),
    );
}

fn write_theme(root: &Path, file: &str, name: &str, accent: &str) {
    write_file(
        &root.join("themes").join(file),
        &format!("{{\"name\":\"{name}\",\"accent\":\"{accent}\"}}\n"),
    );
}

fn test_config(trust_project: bool, filters: Vec<&str>) -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project,
        resources: loom_coding_agent::config::ResourcesSettings {
            filters: filters.into_iter().map(str::to_string).collect(),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn session_with(workspace: &Path, config: Config, config_dir: &Path) -> CodingSession {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    CodingSession::builder(workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap()
}

#[tokio::test]
async fn lua_resource_discovery_contributes_extension_resources_and_overrides() {
    let (_dir, workspace, config_dir) = workspace_and_config_dir();
    write_skill(
        &config_dir,
        "shared-skill",
        "shared-skill",
        "Disk description",
        "DISK BODY",
    );
    write_skill(&config_dir, "disk-only", "disk-only", "Disk only", "KEEP");
    write_prompt(&config_dir, "shared.md", "Disk prompt", "DISK $1");
    write_theme(&config_dir, "shared.json", "shared-theme", "#000000");

    write_script(
        &workspace,
        "a.lua",
        r##"
loom.on("resource_discovery", function(ev)
  return {
    skills = {
      { name = "shared-skill", description = "From A", body = "A BODY" },
      { name = "only-a", description = "Only A", body = "A" },
    },
    prompts = {
      { name = "shared", description = "Prompt A", body = "A $1" },
    },
    themes = {
      { name = "shared-theme", description = "Theme A", data = { accent = "#111111", version = "a" } },
    },
  }
end)
"##,
    );
    write_script(
        &workspace,
        "b.lua",
        r##"
loom.on("resource_discovery", function(ev)
  return {
    skills = {
      { name = "shared-skill", description = "From B", body = "B BODY" },
    },
    prompts = {
      { name = "shared", description = "Prompt B", body = "B $1" },
    },
    themes = {
      { name = "shared-theme", description = "Theme B", data = { accent = "#222222", version = "b" } },
      { name = "ext-theme", description = "Extension theme", data = { accent = "#333333" } },
    },
  }
end)
"##,
    );

    let session = session_with(&workspace, test_config(true, vec![]), &config_dir);
    let resources = session.resources();
    assert!(
        session.resource_errors().is_empty(),
        "{:?}",
        session.resource_errors()
    );

    let shared = resources.skill("shared-skill").expect("shared skill");
    assert_eq!(shared.read_body_sync().unwrap(), "B BODY");
    assert_eq!(shared.description, "From B");
    assert_eq!(shared.source(), ResourceSource::Extension);
    assert_eq!(shared.origin.scope, SkillOriginScope::Extension);
    assert!(shared.filesystem_directory().is_none());
    assert_eq!(
        resources.skill("only-a").unwrap().source(),
        ResourceSource::Extension
    );
    let disk = resources.skill("disk-only").unwrap();
    assert_eq!(disk.source(), ResourceSource::User);
    assert_eq!(disk.read_body_sync().unwrap(), "KEEP");

    let prompt = resources.template("shared").expect("shared prompt");
    assert_eq!(prompt.body, "B $1");
    assert_eq!(prompt.source, ResourceSource::Extension);
    let theme = resources.theme("shared-theme").expect("shared theme");
    assert_eq!(theme.source, ResourceSource::Extension);
    assert_eq!(theme.description.as_deref(), Some("Theme B"));
    assert_eq!(theme.data["version"], "b");
    assert_eq!(theme.data["accent"], "#222222");
    let ext_theme = resources.theme("ext-theme").expect("ext theme");
    assert_eq!(ext_theme.source, ResourceSource::Extension);
    assert_eq!(ext_theme.data["accent"], "#333333");
}

#[tokio::test]
async fn lua_resource_discovery_receives_context() {
    let (_dir, workspace, config_dir) = workspace_and_config_dir();
    write_file(
        &config_dir.join("extensions").join("ctx.lua"),
        r##"
loom.on("resource_discovery", function(ev)
  return {
    skills = {
      {
        name = "ctx-skill",
        description = "Context",
        body = ev.workspace .. "|" .. ev.config_dir .. "|" .. tostring(ev.project_trusted),
      },
    },
  }
end)
"##,
    );
    let session = session_with(&workspace, test_config(true, vec![]), &config_dir);
    let body = session
        .resources()
        .skill("ctx-skill")
        .unwrap()
        .read_body_sync()
        .unwrap();
    assert_eq!(
        body,
        format!("{}|{}|true", workspace.display(), config_dir.display()),
        "discovery hooks receive the session workspace and config dir"
    );

    let untrusted = session_with(&workspace, test_config(false, vec![]), &config_dir);
    let body = untrusted
        .resources()
        .skill("ctx-skill")
        .unwrap()
        .read_body_sync()
        .unwrap();
    assert!(body.ends_with("|false"), "{body}");
}

#[tokio::test]
async fn malformed_discovery_contributions_are_recorded_and_valid_ones_kept() {
    let (_dir, workspace, config_dir) = workspace_and_config_dir();
    write_script(
        &workspace,
        "bad.lua",
        r##"
loom.on("resource_discovery", function()
  return {
    skills = {
      { name = "bad name", description = "Bad", body = "X" },
      { name = "empty-desc", description = "  ", body = "X" },
      { name = "good-one", description = "Good", body = "GOOD" },
      { name = "missing-desc", body = "X" },
    },
    themes = {
      { name = "bad theme!", data = { accent = "red" } },
      { name = "good-theme", data = { accent = "green" } },
    },
  }
end)
"##,
    );
    write_script(
        &workspace,
        "malformed-reply.lua",
        r##"
loom.on("resource_discovery", function()
  return { skills = "not-a-list" }
end)
"##,
    );
    let session = session_with(&workspace, test_config(true, vec![]), &config_dir);
    let resources = session.resources();
    assert_eq!(
        resources
            .skill("good-one")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "GOOD"
    );
    assert_eq!(
        resources.theme("good-theme").unwrap().data["accent"],
        "green"
    );
    assert!(resources.skill("bad name").is_none());
    assert!(resources.skill("empty-desc").is_none());
    assert!(resources.theme("bad theme!").is_none());
    let errors = session.resource_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("invalid skill contribution `bad name`")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.contains("empty-desc")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("invalid theme contribution `bad theme!`")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("resource discovery hook failed")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn config_filters_hide_user_and_extension_resources_and_survive_reload() {
    let (_dir, workspace, config_dir) = workspace_and_config_dir();
    write_skill(&config_dir, "keep-skill", "keep-skill", "Keep", "KEEP");
    write_skill(
        &config_dir,
        "hidden-skill",
        "hidden-skill",
        "Hidden",
        "HIDE",
    );
    write_prompt(&config_dir, "keep.md", "Keep", "KEEP");
    write_prompt(&config_dir, "secret.md", "Secret", "SECRET");
    write_theme(&config_dir, "keep.json", "keep-theme", "#111111");
    write_theme(&config_dir, "dark.json", "dark-theme", "#000000");

    write_script(
        &workspace,
        "discovery.lua",
        r##"
loom.on("resource_discovery", function()
  return {
    skills = {
      { name = "dynamic-skill", description = "Dynamic v1", body = "V1" },
      { name = "extension-hidden", description = "Hidden", body = "HIDE" },
    },
    prompts = {
      { name = "extension-secret", body = "SECRET" },
    },
    themes = {
      { name = "extension-dark", data = { accent = "black" } },
    },
  }
end)
"##,
    );
    let mut session = session_with(
        &workspace,
        test_config(
            true,
            vec![
                "!skills/hidden-skill",
                "!skills/extension-hidden",
                "!prompts/secret",
                "!prompts/extension-secret",
                "!themes/dark-theme",
                "!themes/extension-dark",
            ],
        ),
        &config_dir,
    );
    let resources = session.resources();
    assert!(resources.skill("keep-skill").is_some());
    assert!(resources.skill("hidden-skill").is_none());
    assert!(resources.template("keep").is_some());
    assert!(resources.template("secret").is_none());
    assert!(resources.theme("keep-theme").is_some());
    assert!(resources.theme("dark-theme").is_none());
    assert_eq!(
        resources
            .skill("dynamic-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "V1"
    );
    assert!(resources.skill("extension-hidden").is_none());
    assert!(resources.template("extension-secret").is_none());
    assert!(resources.theme("extension-dark").is_none());

    write_script(
        &workspace,
        "discovery.lua",
        r##"
loom.on("resource_discovery", function()
  return {
    skills = {
      { name = "dynamic-skill", description = "Dynamic v2", body = "V2" },
    },
  }
end)
"##,
    );
    assert!(session.reload_extensions());
    let resources = session.resources();
    assert_eq!(
        resources
            .skill("dynamic-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "V2"
    );
    assert!(resources.skill("hidden-skill").is_none());
    assert!(resources.template("secret").is_none());
    assert!(resources.theme("dark-theme").is_none());
}

#[tokio::test]
async fn project_filters_and_resources_require_trust() {
    let (_dir, workspace, config_dir) = workspace_and_config_dir();
    write_skill(&config_dir, "user-keep", "user-keep", "User", "USER");
    write_skill(&config_dir, "user-hidden", "user-hidden", "Hidden", "HIDE");
    // Project resources live under `.loom`, not the config directory layout.
    write_file(
        &workspace
            .join(".loom")
            .join("skills")
            .join("project-skill")
            .join("SKILL.md"),
        "---\nname: project-skill\ndescription: Project\n---\nPROJECT\n",
    );
    write_file(
        &workspace
            .join(".loom")
            .join("skills")
            .join("project-hidden")
            .join("SKILL.md"),
        "---\nname: project-hidden\ndescription: Hidden\n---\nHIDE\n",
    );

    let dir = tempdir().unwrap();
    let user_config = dir.path().join("user.toml");
    let project_config = workspace.join(".loom").join("config.toml");
    write_file(
        &user_config,
        r##"
trust_project = true

[resources]
filters = ["!skills/user-hidden", "!skills/project-hidden"]
"##,
    );
    write_file(
        &project_config,
        r##"
[resources]
filters = ["!skills/user-keep"]
"##,
    );
    let trusted = Config::load_paths(Some(&project_config), Some(&user_config)).unwrap();
    assert_eq!(
        trusted.resources.filters,
        vec![
            "!skills/user-hidden".to_string(),
            "!skills/project-hidden".to_string(),
            "!skills/user-keep".to_string()
        ]
    );
    let session = session_with(&workspace, trusted, &config_dir);
    let resources = session.resources();
    assert!(resources.skill("project-skill").is_some());
    assert!(resources.skill("project-hidden").is_none());
    assert!(resources.skill("user-hidden").is_none());
    assert!(
        resources.skill("user-keep").is_none(),
        "trusted project filters apply too"
    );

    let untrusted_user = dir.path().join("user-untrusted.toml");
    write_file(
        &untrusted_user,
        r##"
[resources]
filters = ["!skills/user-hidden"]
"##,
    );
    let untrusted_project = dir.path().join("project-untrusted.toml");
    write_file(
        &untrusted_project,
        r##"
trust_project = true
model = "claude-sonnet-4-5"

[resources]
filters = ["!skills/user-keep"]
"##,
    );
    let untrusted = Config::load_paths(Some(&untrusted_project), Some(&untrusted_user)).unwrap();
    assert!(!untrusted.trust_project);
    assert_eq!(
        untrusted.resources.filters,
        vec!["!skills/user-hidden".to_string()],
        "untrusted project filters and trust_project must be ignored"
    );
    let session = session_with(
        &workspace,
        Config {
            trust_project: false,
            model: Some("claude-sonnet-4-5".to_string()),
            provider: Some("anthropic".to_string()),
            resources: untrusted.resources,
            ..Config::default()
        },
        &config_dir,
    );
    let resources = session.resources();
    assert!(resources.skill("project-skill").is_none());
    assert!(resources.skill("user-keep").is_some());
    assert!(resources.skill("user-hidden").is_none());
}

#[tokio::test]
async fn untrusted_project_builtins_are_ignored_while_trusted_apply() {
    let (_dir, workspace, config_dir) = workspace_and_config_dir();
    write_skill(&config_dir, "user-keep", "user-keep", "User", "USER");

    let dir = tempdir().unwrap();
    let user_config = dir.path().join("user.toml");
    let project_config = workspace.join(".loom").join("config.toml");
    write_file(&user_config, "trust_project = false\n");
    write_file(
        &project_config,
        r##"
[builtins]
disabled = ["skill:user-keep", "tool:bash", "ui:theme"]
"##,
    );
    let untrusted = Config::load_paths(Some(&project_config), Some(&user_config)).unwrap();
    assert!(untrusted.builtins.disabled.is_empty());
    let session = session_with(
        &workspace,
        Config {
            trust_project: false,
            model: Some("claude-sonnet-4-5".to_string()),
            provider: Some("anthropic".to_string()),
            builtins: untrusted.builtins,
            ..Config::default()
        },
        &config_dir,
    );
    assert!(session.resources().skill("user-keep").is_some());
    assert!(session.tools().iter().any(|tool| tool.name() == "bash"));

    let trusted_user = dir.path().join("trusted-user.toml");
    write_file(&trusted_user, "trust_project = true\n");
    write_file(
        &project_config,
        r##"
[builtins]
disabled = ["skill:user-keep", "tool:bash"]
"##,
    );
    let trusted = Config::load_paths(Some(&project_config), Some(&trusted_user)).unwrap();
    let session = session_with(
        &workspace,
        Config {
            trust_project: true,
            model: Some("claude-sonnet-4-5".to_string()),
            provider: Some("anthropic".to_string()),
            builtins: trusted.builtins,
            ..Config::default()
        },
        &config_dir,
    );
    assert!(session.resources().skill("user-keep").is_none());
    assert!(!session.tools().iter().any(|tool| tool.name() == "bash"));
}
