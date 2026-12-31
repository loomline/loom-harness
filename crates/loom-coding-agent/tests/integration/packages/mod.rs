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

struct PackageSourceSpec<'a> {
    name: &'a str,
    version: &'a str,
    requires: &'a [&'a str],
    skills: &'a [&'a str],
    prompts: &'a [&'a str],
    main_lua: &'a str,
}

fn write_package_source(dir: &Path, spec: PackageSourceSpec<'_>) {
    let PackageSourceSpec {
        name,
        version,
        requires,
        skills,
        prompts,
        main_lua,
    } = spec;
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
        permission_mode: Some("bypass".to_string()),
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
    let session = CodingSession::builder(workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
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

mod discovery;
mod lifecycle;
