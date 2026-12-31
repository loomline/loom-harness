use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{BuiltinsSettings, Config, ResourcesSettings};
use loom_coding_agent::frontend::repl::{CommandAction, handle_command};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::ErrorKind;
use loom_subagent::SubagentDefinition;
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

    let mut session = CodingSession::builder(&workspace)
        .config(untrusted)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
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

    let session = CodingSession::builder(&workspace)
        .config(trusted)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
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
    let session = CodingSession::builder(&workspace)
        .config(disabled_agents)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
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
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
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

#[tokio::test]
async fn project_extra_skill_dirs_rejects_tilde_absolute_nul_and_escaping_paths() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let outside = dir.path().join("outside");
    let inside_dir = workspace.join("project-skills");
    let nested_dir = workspace.join("nested/skills");

    write_file(
        &outside.join("escaped/SKILL.md"),
        "---\nname: escaped\ndescription: Outside workspace\n---\nESCAPED BODY\n",
    );
    write_file(
        &inside_dir.join("inside/SKILL.md"),
        "---\nname: inside\ndescription: Inside workspace\n---\nINSIDE BODY\n",
    );
    write_file(
        &nested_dir.join("nested-ok/SKILL.md"),
        "---\nname: nested-ok\ndescription: Nested inside workspace\n---\nNESTED BODY\n",
    );

    let mut project_dirs = vec![
        "~".to_string(),
        "~/skills".to_string(),
        "~other/skills".to_string(),
        outside.to_string_lossy().into_owned(),
        "project-skills\0ignored".to_string(),
        "   ".to_string(),
        "../outside".to_string(),
        "../../nonexistent-outside".to_string(),
        "project-skills".to_string(),
        "./nested/skills".to_string(),
    ];

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        symlink(&outside, workspace.join("symlink-escape")).unwrap();
        symlink(&outside, workspace.join("symlink-parent")).unwrap();
        symlink(outside.join("missing"), workspace.join("dangling-link")).unwrap();
        symlink(&inside_dir, outside.join("bounce-back")).unwrap();
        symlink(&outside, workspace.join("bounce-link")).unwrap();

        project_dirs.extend([
            "symlink-escape".to_string(),
            "symlink-parent/nonexistent-subdir".to_string(),
            "dangling-link".to_string(),
            "dangling-link/subdir".to_string(),
            "bounce-link/bounce-back".to_string(),
        ]);
    }

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            project_extra_skill_dirs: project_dirs,
            ..Default::default()
        },
        ..Config::default()
    };

    let options = config.resource_load_options(&workspace, &config_dir, true);
    let expected_inside = fs::canonicalize(&inside_dir).unwrap();
    let expected_nested = fs::canonicalize(&nested_dir).unwrap();
    let actual_paths: Vec<_> = options
        .extra_skill_dirs
        .iter()
        .map(|spec| fs::canonicalize(&spec.path).unwrap_or_else(|_| spec.path.clone()))
        .collect();
    assert_eq!(actual_paths, vec![expected_inside, expected_nested]);

    let session = CodingSession::builder(&workspace)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(session.resources().skill("inside").is_some());
    assert!(session.resources().skill("nested-ok").is_some());
    assert!(session.resources().skill("escaped").is_none());
}

#[tokio::test]
async fn project_extra_skill_dirs_confines_to_git_repo_root_boundary() {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    let workspace = repo.join("packages/app");
    let config_dir = dir.path().join("config");
    let shared_dir = repo.join("shared-skills");
    let outside = dir.path().join("outside");

    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_file(
        &shared_dir.join("repo-shared/SKILL.md"),
        "---\nname: repo-shared\ndescription: Shared inside git repo\n---\nSHARED BODY\n",
    );
    write_file(
        &outside.join("outside-repo/SKILL.md"),
        "---\nname: outside-repo\ndescription: Outside git repo\n---\nOUTSIDE BODY\n",
    );

    let mut project_dirs = vec![
        "../../shared-skills".to_string(),
        "../../../outside".to_string(),
        "../../../nonexistent-outside".to_string(),
    ];

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        symlink(&outside, shared_dir.join("escape-from-shared")).unwrap();
        project_dirs.push("../../shared-skills/escape-from-shared".to_string());
    }

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            project_extra_skill_dirs: project_dirs,
            ..Default::default()
        },
        ..Config::default()
    };

    let options = config.resource_load_options(&workspace, &config_dir, false);
    let expected_shared = fs::canonicalize(&shared_dir).unwrap();
    let actual_paths: Vec<_> = options
        .extra_skill_dirs
        .iter()
        .map(|spec| fs::canonicalize(&spec.path).unwrap_or_else(|_| spec.path.clone()))
        .collect();
    assert_eq!(actual_paths, vec![expected_shared]);

    let session = CodingSession::builder(&workspace)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(session.resources().skill("repo-shared").is_some());
    assert!(session.resources().skill("outside-repo").is_none());
}

#[tokio::test]
async fn include_agents_skills_merge_is_monotonic_false() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    write_file(
        &workspace.join(".agents/skills/proj-agent/SKILL.md"),
        "---\nname: proj-agent\ndescription: Project agent skill\n---\nAGENT BODY\n",
    );

    let user_toml = config_dir.join("config.toml");
    let project_toml = workspace.join(".loom/config.toml");
    write_file(
        &user_toml,
        "trust_project = true\n[resources]\ninclude_agents_skills = false\n",
    );
    write_file(&project_toml, "[resources]\ninclude_agents_skills = true\n");

    let mut merged = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    merged.model = Some("claude-sonnet-4-5".to_string());
    merged.provider = Some("anthropic".to_string());
    assert_eq!(merged.resources.include_agents_skills, Some(false));
    assert!(!merged.include_agents_skills());

    let session = CodingSession::builder(&workspace)
        .config(merged)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(
        session.resources().skill("proj-agent").is_none(),
        "trusted project must not re-enable include_agents_skills after user disabled it"
    );

    // Narrowing from default/true to false in a trusted project remains allowed.
    write_file(&user_toml, "trust_project = true\n");
    write_file(
        &project_toml,
        "[resources]\ninclude_agents_skills = false\n",
    );
    let narrowed = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    assert_eq!(narrowed.resources.include_agents_skills, Some(false));
    assert!(!narrowed.include_agents_skills());
}

#[test]
fn skills_metadata_max_bytes_merge_only_narrows_and_never_widens_to_unbounded() {
    let default_cap = loom_resources::DEFAULT_SKILLS_METADATA_MAX_BYTES;

    let merge = |user_cap: Option<usize>, project_cap: Option<usize>| -> Config {
        let user = Config {
            trust_project: true,
            resources: ResourcesSettings {
                skills_metadata_max_bytes: user_cap,
                ..Default::default()
            },
            ..Config::default()
        };
        let project = Config {
            resources: ResourcesSettings {
                skills_metadata_max_bytes: project_cap,
                ..Default::default()
            },
            ..Config::default()
        };
        user.merged_with(&project)
    };

    // User omits cap (effective default 16384): project cannot set unbounded (0) or raise cap.
    assert_eq!(
        merge(None, Some(0)).resolved_skills_metadata_max_bytes(),
        Some(default_cap)
    );
    assert_eq!(
        merge(None, Some(default_cap + 4096)).resolved_skills_metadata_max_bytes(),
        Some(default_cap)
    );
    assert_eq!(
        merge(None, Some(512)).resolved_skills_metadata_max_bytes(),
        Some(512)
    );

    // User sets explicit finite cap: project cannot set unbounded (0) or raise above user cap.
    assert_eq!(
        merge(Some(4096), Some(0)).resolved_skills_metadata_max_bytes(),
        Some(4096)
    );
    assert_eq!(
        merge(Some(4096), Some(8192)).resolved_skills_metadata_max_bytes(),
        Some(4096)
    );
    assert_eq!(
        merge(Some(4096), Some(1024)).resolved_skills_metadata_max_bytes(),
        Some(1024)
    );

    // User sets unbounded (0): project may narrow to any positive cap or leave unbounded.
    assert_eq!(
        merge(Some(0), None).resolved_skills_metadata_max_bytes(),
        None
    );
    assert_eq!(
        merge(Some(0), Some(0)).resolved_skills_metadata_max_bytes(),
        None
    );
    assert_eq!(
        merge(Some(0), Some(2048)).resolved_skills_metadata_max_bytes(),
        Some(2048)
    );
    assert_eq!(
        merge(Some(0), Some(default_cap + 8192)).resolved_skills_metadata_max_bytes(),
        Some(default_cap + 8192)
    );
}

#[tokio::test]
async fn skill_load_cache_survives_model_switch_rebuild_in_coding_session() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/release/SKILL.md"),
        "---\nname: release\ndescription: Release verification steps\n---\nRUN FULL RELEASE CHECKLIST\n",
    );

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };

    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();

    let first_tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be registered");
    let first = first_tool
        .execute(
            serde_json::json!({"name": "release"}),
            loom_core::ToolContext::default(),
        )
        .await;
    assert!(!first.is_error);
    let first_text: String = first
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        first_text.contains("RUN FULL RELEASE CHECKLIST"),
        "{first_text}"
    );

    // Switching models rebuilds the agent and base tools (producing a fresh
    // SkillTool wrapper); the underlying session SkillLoadCache must remain
    // intact rather than being wiped on rebuild.
    session.switch_model("gpt-4o-mini").unwrap();

    let second_tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must remain registered after model switch");
    assert!(
        !Arc::ptr_eq(&first_tool, &second_tool),
        "switch_model must rebuild base tools"
    );
    let second = second_tool
        .execute(
            serde_json::json!({"name": "release"}),
            loom_core::ToolContext::default(),
        )
        .await;
    assert!(!second.is_error);
    let second_text: String = second
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        second_text.contains("already loaded in this session"),
        "expected deduplicated response after rebuild_agent, got: {second_text}"
    );
}

#[tokio::test]
async fn coding_session_omits_s0_skills_when_skill_tool_disabled_by_builtins_or_profile() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy release artifacts\n---\nDEPLOY BODY\n",
    );

    // Case 1: `[builtins] disabled = ["tool:skill"]` removes SkillTool and S0 `# Skills`.
    let disabled_config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        builtins: BuiltinsSettings {
            disabled: vec!["tool:skill".to_string()],
        },
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    let disabled_provider = Arc::new(ScriptedProvider::new(vec![vec![
        loom_core::ModelEvent::Message(loom_core::Message::assistant_text("ok")),
    ]]));
    let mut disabled_session = CodingSession::builder(&workspace)
        .config(disabled_config)
        .provider(disabled_provider.clone())
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(disabled_session.toolkit().origin_of("skill").is_none());
    disabled_session
        .run_turn("hello", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let req = &disabled_provider.requests()[0];
    let system = req.system.as_deref().unwrap_or_default();
    assert!(
        !system.contains("# Skills"),
        "S0 must omit # Skills when tool:skill is disabled: {system}"
    );
    assert!(!req.tools.iter().any(|t| t.name == "skill"));

    // Case 2 & 3: `--agent` profile stripping `"skill"` via `disallowed_tools` or `tools`.
    let normal_config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    let profile_provider = Arc::new(ScriptedProvider::new(vec![
        vec![loom_core::ModelEvent::Message(
            loom_core::Message::assistant_text("ok-disallowed"),
        )],
        vec![loom_core::ModelEvent::Message(
            loom_core::Message::assistant_text("ok-allowlist"),
        )],
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(normal_config)
        .provider(profile_provider.clone())
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(session.toolkit().origin_of("skill").is_some());

    let mut disallow_profile = SubagentDefinition::named("no-skill");
    disallow_profile.disallowed_tools = vec!["skill".to_string()];
    session.apply_profile(&disallow_profile, false).unwrap();
    assert!(session.toolkit().origin_of("skill").is_none());
    session
        .run_turn(
            "check disallow",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let req_disallow = &profile_provider.requests()[0];
    let system_disallow = req_disallow.system.as_deref().unwrap_or_default();
    assert!(
        !system_disallow.contains("# Skills"),
        "S0 must omit # Skills when profile disallows skill: {system_disallow}"
    );

    let mut allowlist_profile = SubagentDefinition::named("read-only-tools");
    allowlist_profile.tools = Some(vec!["read".to_string()]);
    session.apply_profile(&allowlist_profile, false).unwrap();
    assert!(session.toolkit().origin_of("skill").is_none());
    session
        .run_turn(
            "check allowlist",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let req_allowlist = &profile_provider.requests()[1];
    let system_allowlist = req_allowlist.system.as_deref().unwrap_or_default();
    assert!(
        !system_allowlist.contains("# Skills"),
        "S0 must omit # Skills when profile tool allowlist omits skill: {system_allowlist}"
    );
}

#[tokio::test]
async fn coding_session_enforces_disable_slash_command_across_command_infos_run_command_and_repl() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/model-only/SKILL.md"),
        "---\nname: model-only\ndescription: Model only skill\ndisable-slash-command: true\n---\nMODEL ONLY BODY\n",
    );
    write_file(
        &config_dir.join("skills/slash-ok/SKILL.md"),
        "---\nname: slash-ok\ndescription: Slash allowed skill\n---\nSLASH OK BODY $1\n",
    );

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };

    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();

    // 1. command_infos omits disable-slash-command skills while keeping normal ones.
    let infos = session.command_infos();
    assert!(
        !infos.iter().any(|info| info.name == "skill:model-only"),
        "command_infos must omit disable-slash-command skills: {infos:?}"
    );
    assert!(infos.iter().any(|info| info.name == "skill:slash-ok"));

    // 2. run_command rejects both `skill:<name>` and bare `<name>` for disable-slash-command.
    let prefix_err = session
        .run_command("skill:model-only", "")
        .await
        .unwrap_err();
    assert_eq!(prefix_err.kind, ErrorKind::InvalidRequest);
    assert!(
        prefix_err.message.contains("disable-slash-command"),
        "{prefix_err}"
    );

    let bare_err = session.run_command("model-only", "").await.unwrap_err();
    assert_eq!(bare_err.kind, ErrorKind::NotFound);

    let ok_out = session.run_command("skill:slash-ok", "arg1").await.unwrap();
    assert!(ok_out.contains("SLASH OK BODY arg1"), "{ok_out}");

    // 3. REPL handle_command enforces disable-slash-command for both `/skill:<name>` and `/<name>`.
    let repl_prefix_err = handle_command(&mut session, "/skill:model-only")
        .await
        .unwrap_err();
    assert_eq!(repl_prefix_err.kind, ErrorKind::InvalidRequest);
    assert!(
        repl_prefix_err.message.contains("disable-slash-command"),
        "{repl_prefix_err}"
    );

    match handle_command(&mut session, "/model-only").await.unwrap() {
        CommandAction::Output(msg) => assert!(msg.contains("unknown command"), "{msg}"),
        other => panic!("expected unknown command output for disabled slash skill, got {other:?}"),
    }

    match handle_command(&mut session, "/skill:slash-ok arg2")
        .await
        .unwrap()
    {
        CommandAction::Input(text) => assert!(text.contains("SLASH OK BODY arg2"), "{text}"),
        other => panic!("expected Input action for enabled slash skill, got {other:?}"),
    }
}
