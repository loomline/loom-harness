use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ResourcesSettings};
use loom_coding_agent::frontend::repl::{CommandAction, handle_command};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[tokio::test]
async fn config_extra_dirs_agents_skills_and_disable_model_invocation_tool_gating() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let extra_user = dir.path().join("extra-user");
    let extra_project = workspace.join("project-skills");

    write_file(
        &extra_user.join("manual/SKILL.md"),
        "---\nname: manual\ndescription: Manual only\ndisable-model-invocation: true\n---\nMANUAL BODY\n",
    );
    write_file(
        &workspace.join(".agents/skills/proj-agent/SKILL.md"),
        "---\nname: proj-agent\ndescription: Project agent skill\ndisable-model-invocation: true\n---\nAGENT BODY\n",
    );
    write_file(
        &extra_project.join("proj-extra/SKILL.md"),
        "---\nname: proj-extra\ndescription: Project extra skill\n---\nEXTRA BODY\n",
    );

    let user_toml = config_dir.join("config.toml");
    let project_toml = workspace.join(".loom/config.toml");
    write_file(
        &user_toml,
        &format!(
            "trust_project = false\n[resources]\nextra_skill_dirs = [\"{}\"]\n",
            extra_user.display()
        ),
    );
    write_file(
        &project_toml,
        "[resources]\nextra_skill_dirs = [\"project-skills\"]\nskills_metadata_max_bytes = 512\n",
    );

    // Untrusted project: only user extra dir loads; only disable-model-invocation skill exists,
    // so SkillTool is omitted.
    let mut untrusted = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    untrusted.model = Some("claude-sonnet-4-5".to_string());
    untrusted.provider = Some("anthropic".to_string());
    assert!(untrusted.resources.project_extra_skill_dirs.is_empty());

    let mut session = CodingSession::new_with_options(
        &workspace,
        untrusted,
        Arc::new(ScriptedProvider::new(vec![])),
        SessionOptions::new()
            .with_config_dir(&config_dir)
            .without_extensions(),
    )
    .unwrap();
    assert!(session.resources().skill("manual").is_some());
    assert!(session.resources().skill("proj-agent").is_none());
    assert!(session.resources().skill("proj-extra").is_none());
    assert!(
        !session.tools().iter().any(|t| t.name() == "skill"),
        "SkillTool must be omitted when no model-invocable skills exist"
    );

    // /skill:manual still runs via run_command and REPL even with disable-model-invocation.
    let expanded = session.run_command("skill:manual", "").await.unwrap();
    assert!(expanded.contains("MANUAL BODY"));
    match handle_command(&mut session, "/skill:manual").await.unwrap() {
        CommandAction::Input(text) => assert!(text.contains("MANUAL BODY")),
        other => panic!("expected Input action, got {other:?}"),
    }

    // Trusted project: loads .agents/skills and project extra skill dir; SkillTool is registered.
    write_file(
        &user_toml,
        &format!(
            "trust_project = true\n[resources]\nextra_skill_dirs = [\"{}\"]\n",
            extra_user.display()
        ),
    );
    let mut trusted = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    trusted.model = Some("claude-sonnet-4-5".to_string());
    trusted.provider = Some("anthropic".to_string());
    assert_eq!(trusted.resolved_skills_metadata_max_bytes(), Some(512));

    let session = CodingSession::new_with_options(
        &workspace,
        trusted,
        Arc::new(ScriptedProvider::new(vec![])),
        SessionOptions::new()
            .with_config_dir(&config_dir)
            .without_extensions(),
    )
    .unwrap();
    assert!(session.resources().skill("proj-agent").is_some());
    assert!(session.resources().skill("proj-extra").is_some());
    assert!(session.tools().iter().any(|t| t.name() == "skill"));
    let skill_tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .unwrap();
    assert!(
        !skill_tool.description().contains("Project extra skill"),
        "SkillTool description must not duplicate metadata"
    );

    // include_agents_skills = false disables .agents/skills discovery.
    let disabled_agents = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            skills_metadata_max_bytes: Some(0),
            ..Default::default()
        },
        ..Config::default()
    };
    assert_eq!(disabled_agents.resolved_skills_metadata_max_bytes(), None);
    let session = CodingSession::new_with_options(
        &workspace,
        disabled_agents,
        Arc::new(ScriptedProvider::new(vec![])),
        SessionOptions::new()
            .with_config_dir(&config_dir)
            .without_extensions(),
    )
    .unwrap();
    assert!(session.resources().skill("proj-agent").is_none());
}

#[tokio::test]
async fn skill_prefix_bypasses_shadowing_and_bare_fallback_stays_intact() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    write_file(
        &config_dir.join("skills/mode/SKILL.md"),
        "---\nname: mode\ndescription: Skill named mode\n---\nMODE SKILL BODY\n",
    );
    write_file(
        &config_dir.join("skills/solo/SKILL.md"),
        "---\nname: solo\ndescription: Unshadowed skill\n---\nSOLO SKILL BODY\n",
    );
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let mut session = CodingSession::new_with_options(
        &workspace,
        config,
        Arc::new(ScriptedProvider::new(vec![])),
        SessionOptions::new()
            .with_config_dir(&config_dir)
            .without_extensions(),
    )
    .unwrap();

    // Bare /mode hits builtin; /skill:mode bypasses builtin and returns the skill.
    let mode_output = session.run_command("mode", "").await.unwrap();
    assert!(mode_output.contains("permission mode:"), "{mode_output}");
    let skill_output = session.run_command("skill:mode", "").await.unwrap();
    assert!(skill_output.contains("MODE SKILL BODY"), "{skill_output}");
    match handle_command(&mut session, "/skill:mode").await.unwrap() {
        CommandAction::Input(text) => assert!(text.contains("MODE SKILL BODY")),
        other => panic!("expected Input action, got {other:?}"),
    }

    // Unshadowed bare /solo still works.
    let solo_output = session.run_command("solo", "").await.unwrap();
    assert!(solo_output.contains("SOLO SKILL BODY"), "{solo_output}");
}
