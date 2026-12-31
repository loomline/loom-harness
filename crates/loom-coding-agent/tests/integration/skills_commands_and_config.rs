use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{BuiltinsSettings, Config, ResourcesSettings};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{CancellationToken, ErrorKind, Message, ModelEvent};
use loom_protocol::results::{CommandKind, CommandOutputAction};
use loom_runtime::ResourceReloadPolicy;
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
    write_file(
        &root.join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    );
}

#[test]
fn resources_config_trust_matrix_enforces_monotonic_user_only_narrowing_and_confinement() {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    let workspace = repo.join("packages/app");
    let config_dir = dir.path().join("config");
    let outside = dir.path().join("outside");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // 1. User disables monotonic toggles; trusted project attempts to re-enable
    //    them, set user-only keys, and widen budgets or zero them out.
    let user_toml = config_dir.join("config.toml");
    let project_toml = workspace.join(".loom/config.toml");
    write_file(
        &user_toml,
        r#"
trust_project = true
[resources]
skills_enabled = false
include_agents_skills = false
include_legacy_agent_skills = false
ancestor_discovery = false
skill_body_page_bytes = 12000
skill_bundle_max_bytes = 2048
reload_policy = "manual"
watcher_enabled = false
"#,
    );
    write_file(
        &project_toml,
        r#"
[resources]
skills_enabled = true
include_agents_skills = true
include_legacy_agent_skills = true
ancestor_discovery = true
repo_boundary = "/"
versioned_channel = "nightly"
skill_body_page_bytes = 0
skill_bundle_max_bytes = 0
reload_policy = "before_turn"
watcher_enabled = true
"#,
    );

    let merged = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    assert!(!merged.resolved_skills_enabled());
    assert!(!merged.include_agents_skills());
    assert!(!merged.include_legacy_agent_skills());
    assert!(!merged.ancestor_discovery());
    assert_eq!(merged.resources.repo_boundary, None);
    assert_eq!(merged.resolved_versioned_channel(), "stable");
    assert_eq!(merged.resolved_skill_body_page_bytes(), 12_000);
    assert_eq!(merged.resolved_skill_bundle_max_bytes(), 2_048);
    assert_eq!(
        merged.resolved_reload_policy().unwrap(),
        ResourceReloadPolicy::Manual
    );
    assert!(!merged.skills_watcher_enabled());
    let runtime_cfg = merged.skills_runtime_config();
    assert!(!runtime_cfg.enabled);
    assert_eq!(runtime_cfg.body_page_bytes, 12_000);
    assert_eq!(runtime_cfg.bundle_options.max_bytes, 2_048);
    assert_eq!(runtime_cfg.reload_policy, ResourceReloadPolicy::Manual);

    // 2. User omits `include_legacy_agent_skills` (default false): trusted
    //    project must NOT enable it. Project CAN narrow positive budgets and
    //    default-true booleans, and user case-insensitive `BEFORE_TURN` works.
    write_file(
        &user_toml,
        r#"
trust_project = true
[resources]
reload_policy = "BEFORE_TURN"
versioned_channel = "release"
watcher_enabled = true
"#,
    );
    write_file(
        &project_toml,
        r#"
[resources]
include_legacy_agent_skills = true
ancestor_discovery = false
skill_body_page_bytes = 8000
skill_bundle_max_bytes = 1024
reload_policy = "manual"
watcher_enabled = false
versioned_channel = "canary"
"#,
    );
    let merged = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    assert!(merged.resolved_skills_enabled());
    assert!(!merged.include_legacy_agent_skills());
    assert!(!merged.ancestor_discovery());
    assert_eq!(merged.resolved_skill_body_page_bytes(), 8_000);
    assert_eq!(merged.resolved_skill_bundle_max_bytes(), 1_024);
    assert_eq!(
        merged.resolved_reload_policy().unwrap(),
        ResourceReloadPolicy::BeforeTurn
    );
    assert_eq!(merged.resolved_versioned_channel(), "release");
    assert!(merged.skills_watcher_enabled());

    // 3. Project trying to widen budgets above user/default cap is clamped.
    write_file(&user_toml, "trust_project = true\n");
    write_file(
        &project_toml,
        "[resources]\nskill_body_page_bytes = 999999\nskill_bundle_max_bytes = 999999\n",
    );
    let clamped = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    assert_eq!(
        clamped.resolved_skill_body_page_bytes(),
        loom_resources::DEFAULT_SKILL_BODY_MAX_BYTES
    );
    assert_eq!(
        clamped.resolved_skill_bundle_max_bytes(),
        loom_resources::DEFAULT_SKILL_BUNDLE_MAX_BYTES
    );

    // 4. Invalid user `reload_policy` and `versioned_channel` fail config load.
    write_file(&user_toml, "[resources]\nreload_policy = \"hourly\"\n");
    let err = Config::load_paths(None, Some(&user_toml)).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);

    write_file(&user_toml, "[resources]\nversioned_channel = \"../bad\"\n");
    let err = Config::load_paths(None, Some(&user_toml)).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);

    // 5. Project `discovery_manifest` and `versioned_skill_dirs` reject `~`,
    //    absolute paths, `../` escapes, and symlink escapes, while accepting
    //    confined repo-relative paths.
    let valid_ver = workspace.join("ver-skills");
    let valid_manifest = workspace.join("skills-manifest.json");
    fs::create_dir_all(&valid_ver).unwrap();
    write_file(&valid_manifest, r#"{"entries": []}"#);
    write_file(&outside.join("escape-manifest.json"), r#"{"entries": []}"#);

    let mut proj_manifests = vec![
        "~/manifest.json".to_string(),
        outside
            .join("escape-manifest.json")
            .to_string_lossy()
            .into_owned(),
        "../../../outside/escape-manifest.json".to_string(),
        "bad\0manifest.json".to_string(),
        "skills-manifest.json".to_string(),
    ];
    let mut proj_versioned = vec![
        "~/versioned".to_string(),
        outside.to_string_lossy().into_owned(),
        "../../../outside".to_string(),
        "bad\0dir".to_string(),
        "ver-skills".to_string(),
    ];

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&outside, workspace.join("link-ver")).unwrap();
        symlink(
            outside.join("escape-manifest.json"),
            workspace.join("link-manifest.json"),
        )
        .unwrap();
        proj_versioned.push("link-ver".to_string());
        proj_manifests.push("link-manifest.json".to_string());
    }

    let confined_cfg = Config {
        trust_project: true,
        resources: ResourcesSettings {
            project_discovery_manifests: proj_manifests,
            project_versioned_skill_dirs: proj_versioned,
            ..Default::default()
        },
        ..Config::default()
    };
    let options = confined_cfg.resource_load_options(&workspace, &config_dir, true);
    let expected_manifest = fs::canonicalize(&valid_manifest).unwrap();
    let expected_ver = fs::canonicalize(&valid_ver).unwrap();
    let actual_manifests: Vec<_> = options
        .manifests
        .iter()
        .map(|spec| fs::canonicalize(&spec.path).unwrap_or_else(|_| spec.path.clone()))
        .collect();
    assert_eq!(actual_manifests, vec![expected_manifest]);

    let actual_versioned: Vec<_> = options
        .skill_roots
        .iter()
        .filter(|spec| {
            matches!(
                spec.layout,
                loom_resources::SkillRootLayout::Versioned { .. }
            )
        })
        .map(|spec| fs::canonicalize(&spec.path).unwrap_or_else(|_| spec.path.clone()))
        .collect();
    assert_eq!(actual_versioned, vec![expected_ver]);
}

#[tokio::test]
async fn skills_enabled_false_disables_discovery_tool_prompt_and_slash_commands() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_skill(
        &config_dir.join("skills"),
        "alpha",
        "User alpha",
        "ALPHA BODY",
    );
    write_skill(
        &workspace.join(".loom/skills"),
        "beta",
        "Project beta",
        "BETA BODY",
    );

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            skills_enabled: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();

    assert!(session.resources().skills.is_empty());
    assert!(!session.tools().iter().any(|t| t.name() == "skill"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name.starts_with("skill:"))
    );

    let err = session.run_command("skill:alpha", "").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);

    let list_outcome = session.run_command_outcome("skills", "list").await.unwrap();
    assert_eq!(list_outcome.output_action, CommandOutputAction::Display);
    assert!(
        list_outcome.output.contains("skills_enabled = false"),
        "{}",
        list_outcome.output
    );

    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let requests = provider.requests();
    let system = requests[0].system.as_deref().unwrap_or("");
    assert!(!system.contains("# Skills"), "{system}");
}

#[tokio::test]
async fn skills_command_list_show_reload_and_builtin_disable() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    // Rich metadata skill with a secret body sentinel that `/skills show` must never reveal.
    write_file(
        &config_dir.join("skills/alpha/SKILL.md"),
        r#"---
name: alpha
description: Short alpha skill
license: Apache-2.0
compatibility: loom >= 0.1
allowed-tools:
  - read
  - grep
metadata:
  author: harness-team
  version: 2.1
extra_custom_flag: retained-value
---
SECRET_SKILL_BODY_SENTINEL_NEVER_SHOW_IN_INSPECT
"#,
    );
    // Long description skill that degrades to `name-only` or `omitted` under a tight budget.
    let long_desc = format!("Very long beta description {}", "x".repeat(180));
    write_skill(
        &config_dir.join("skills"),
        "beta-very-long-name-for-budget-pressure",
        &long_desc,
        "BETA BODY",
    );
    // Another long skill to force both degradation and omission.
    let long_gamma = format!("Very long gamma description {}", "y".repeat(180));
    write_skill(
        &config_dir.join("skills"),
        "gamma-another-very-long-skill-name-for-budget",
        &long_gamma,
        "GAMMA BODY",
    );
    // Model-disabled skill (`hidden` in S0 index).
    write_file(
        &config_dir.join("skills/manual-only/SKILL.md"),
        "---\nname: manual-only\ndescription: Slash only skill\ndisable-model-invocation: true\n---\nMANUAL BODY\n",
    );
    // Slash-disabled skill.
    write_file(
        &config_dir.join("skills/model-only/SKILL.md"),
        "---\nname: model-only\ndescription: Model only\ndisable-slash-command: true\n---\nMODEL ONLY BODY\n",
    );

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            // Budget large enough for guidance + full `alpha` and `model-only`
            // while forcing the long-description entries to degrade to `name-only`.
            skills_metadata_max_bytes: Some(650),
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

    // Verify descriptor metadata.
    let skills_cmd = session
        .command_infos()
        .into_iter()
        .find(|cmd| cmd.name == "skills")
        .expect("/skills builtin command must be registered");
    assert_eq!(skills_cmd.kind, CommandKind::Builtin);
    assert_eq!(skills_cmd.output_action, CommandOutputAction::Display);
    assert_eq!(
        skills_cmd.argument_hint.as_deref(),
        Some("list | show <name> | reload")
    );
    assert_eq!(skills_cmd.source.as_deref(), Some("builtin"));

    // `/skills` and `/skills list` produce identical Display output.
    let bare = session.run_command_outcome("skills", "").await.unwrap();
    let explicit = session.run_command_outcome("skills", "list").await.unwrap();
    assert_eq!(bare.output_action, CommandOutputAction::Display);
    assert_eq!(explicit.output_action, CommandOutputAction::Display);
    assert_eq!(bare.output, explicit.output);

    // Check sorted names, invocation flags, and index statuses.
    let list_text = &bare.output;
    assert!(
        list_text.contains("- alpha [origin: user, model: enabled, slash: enabled, index: full]"),
        "{list_text}"
    );
    assert!(
        list_text.contains(
            "- manual-only [origin: user, model: disabled, slash: enabled, index: hidden]"
        ),
        "{list_text}"
    );
    assert!(
        list_text.contains("- model-only [origin: user, model: enabled, slash: disabled, index:"),
        "{list_text}"
    );
    assert!(
        list_text.contains("index: name-only]"),
        "tight budget must surface name-only degraded index status: {list_text}"
    );

    // An ultra-tight budget forces omission (`index: omitted`) in `/skills list`.
    let omit_cfg = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            skills_metadata_max_bytes: Some(150),
            ..Default::default()
        },
        ..Config::default()
    };
    let mut omit_session = CodingSession::builder(&workspace)
        .config(omit_cfg)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    let omit_list = omit_session.run_command("skills", "list").await.unwrap();
    assert!(
        omit_list.contains("index: omitted]"),
        "ultra-tight budget must surface omitted index status: {omit_list}"
    );

    // `/skills show alpha` exposes full metadata & body_source summary, NEVER raw body.
    let show = session
        .run_command_outcome("skills", "show alpha")
        .await
        .unwrap();
    assert_eq!(show.output_action, CommandOutputAction::Display);
    assert!(show.output.contains("name: alpha"), "{}", show.output);
    assert!(
        show.output.contains("description: Short alpha skill"),
        "{}",
        show.output
    );
    assert!(
        show.output.contains("license: Apache-2.0"),
        "{}",
        show.output
    );
    assert!(
        show.output.contains("compatibility: loom >= 0.1"),
        "{}",
        show.output
    );
    assert!(
        show.output.contains("allowed-tools: read, grep"),
        "{}",
        show.output
    );
    assert!(
        show.output.contains("author: harness-team"),
        "{}",
        show.output
    );
    assert!(show.output.contains("version: 2.1"), "{}", show.output);
    assert!(
        show.output
            .contains("extra_custom_flag: \"retained-value\""),
        "{}",
        show.output
    );
    assert!(
        show.output.contains("disable-model-invocation: false"),
        "{}",
        show.output
    );
    assert!(
        show.output.contains("disable-slash-command: false"),
        "{}",
        show.output
    );
    assert!(show.output.contains("scope: user"), "{}", show.output);
    assert!(show.output.contains("kind: file"), "{}", show.output);
    assert!(
        show.output.contains("integrity_verified: no"),
        "{}",
        show.output
    );
    assert!(
        !show
            .output
            .contains("SECRET_SKILL_BODY_SENTINEL_NEVER_SHOW_IN_INSPECT"),
        "show must never output raw skill body content: {}",
        show.output
    );

    // Unknown skill -> NotFound.
    let missing = session
        .run_command("skills", "show unknown")
        .await
        .unwrap_err();
    assert_eq!(missing.kind, ErrorKind::NotFound);

    // Unknown subcommand -> usage error.
    let bad_sub = session.run_command("skills", "bogus").await.unwrap_err();
    assert_eq!(bad_sub.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        bad_sub.message,
        "Usage: /skills <list | show <name> | reload>"
    );

    // Mutate disk skills: add delta, update alpha, remove manual-only, add broken skill.
    write_skill(
        &config_dir.join("skills"),
        "alpha",
        "Updated alpha description",
        "NEW BODY",
    );
    write_skill(
        &config_dir.join("skills"),
        "delta",
        "Fresh delta skill",
        "DELTA BODY",
    );
    fs::remove_dir_all(config_dir.join("skills/manual-only")).unwrap();
    write_file(
        &config_dir.join("skills/broken/SKILL.md"),
        "---\nname: [broken\n---\nBAD\n",
    );

    let reload = session
        .run_command_outcome("skills", "reload")
        .await
        .unwrap();
    assert_eq!(reload.output_action, CommandOutputAction::Display);
    assert!(reload.output.contains("generation: 2"), "{}", reload.output);
    assert!(reload.output.contains("added: delta"), "{}", reload.output);
    assert!(
        reload.output.contains("updated: alpha"),
        "{}",
        reload.output
    );
    assert!(
        reload.output.contains("removed: manual-only"),
        "{}",
        reload.output
    );
    assert!(
        reload.output.contains("invalid: broken"),
        "{}",
        reload.output
    );
    assert!(
        reload.output.contains("model_index_changed: true"),
        "{}",
        reload.output
    );
    assert!(
        reload.output.contains("commands_changed: true"),
        "{}",
        reload.output
    );

    // `[builtins] disabled = ["command:skills"]` removes `/skills` completely.
    let disabled_cfg = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        builtins: BuiltinsSettings {
            disabled: vec!["command:skills".to_string()],
        },
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    let mut disabled_session = CodingSession::builder(&workspace)
        .config(disabled_cfg)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(
        !disabled_session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "skills")
    );
    let err = disabled_session
        .run_command("skills", "list")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn coding_session_discovers_ancestor_legacy_versioned_and_manifest_skills_with_precedence() {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    let workspace = repo.join("packages/app");
    let config_dir = dir.path().join("config");
    let user_versioned = dir.path().join("user-versioned");
    let user_manifest_dir = dir.path().join("user-manifest-skills");
    let user_manifest_file = config_dir.join("user-manifest.json");
    let project_versioned = workspace.join("project-versioned");
    let project_manifest_dir = workspace.join("project-manifest-skills");
    let project_manifest_file = workspace.join("project-manifest.json");

    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    // Ancestor skills at repo root (.agent < .agents < .loom).
    write_skill(
        &repo.join(".agent/skills"),
        "anc-legacy",
        "Ancestor legacy skill",
        "ANC LEGACY",
    );
    write_skill(
        &repo.join(".agents/skills"),
        "anc-agents",
        "Ancestor agents skill",
        "ANC AGENTS",
    );
    write_skill(
        &repo.join(".loom/skills"),
        "anc-loom",
        "Ancestor loom skill",
        "ANC LOOM",
    );
    // Precedence chain test: `tier-check` exists at ancestor .loom, workspace
    // .agent, workspace .agents, workspace .loom, project versioned, and project manifest.
    write_skill(
        &repo.join(".loom/skills"),
        "ws-vs-anc",
        "From ancestor loom",
        "ANC",
    );
    write_skill(
        &workspace.join(".agent/skills"),
        "ws-vs-anc",
        "From workspace legacy agent",
        "WS LEGACY",
    );
    write_skill(
        &workspace.join(".agent/skills"),
        "agents-vs-legacy",
        "From workspace legacy",
        "LEGACY",
    );
    write_skill(
        &workspace.join(".agents/skills"),
        "agents-vs-legacy",
        "From workspace agents",
        "AGENTS",
    );
    write_skill(
        &workspace.join(".agents/skills"),
        "loom-vs-agents",
        "From workspace agents",
        "AGENTS",
    );
    write_skill(
        &workspace.join(".loom/skills"),
        "loom-vs-agents",
        "From workspace loom",
        "LOOM",
    );

    // User versioned skill (prefers `stable/` channel over SemVer).
    write_file(
        &user_versioned.join("ver-user/1.0.0/SKILL.md"),
        "---\nname: ver-user\ndescription: User versioned 1.0.0\n---\nOLD\n",
    );
    write_file(
        &user_versioned.join("ver-user/stable/SKILL.md"),
        "---\nname: ver-user\ndescription: User versioned stable\n---\nSTABLE\n",
    );

    // Project versioned skill (picks highest SemVer 2.0.0 over 1.0.0).
    write_file(
        &project_versioned.join("ver-proj/1.0.0/SKILL.md"),
        "---\nname: ver-proj\ndescription: Project versioned 1.0.0\n---\nV1\n",
    );
    write_file(
        &project_versioned.join("ver-proj/2.0.0/SKILL.md"),
        "---\nname: ver-proj\ndescription: Project versioned 2.0.0\n---\nV2\n",
    );

    // User and project JSON discovery manifests.
    write_skill(
        &user_manifest_dir,
        "manifest-user",
        "User manifest skill",
        "UM",
    );
    write_file(
        &user_manifest_file,
        &json!({ "entries": [user_manifest_dir.to_string_lossy().to_string()] }).to_string(),
    );

    write_skill(
        &project_manifest_dir,
        "manifest-proj",
        "Project manifest skill",
        "PM",
    );
    write_file(
        &project_manifest_file,
        &json!({ "entries": ["project-manifest-skills"] }).to_string(),
    );

    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            include_agents_skills: Some(true),
            include_legacy_agent_skills: Some(true),
            ancestor_discovery: Some(true),
            versioned_skill_dirs: vec![user_versioned.to_string_lossy().into_owned()],
            discovery_manifest: Some(user_manifest_file.to_string_lossy().into_owned()),
            project_versioned_skill_dirs: vec!["project-versioned".to_string()],
            project_discovery_manifests: vec!["project-manifest.json".to_string()],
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

    // All compatible discovery sources loaded.
    assert!(session.resources().skill("anc-legacy").is_some());
    assert!(session.resources().skill("anc-agents").is_some());
    assert!(session.resources().skill("anc-loom").is_some());
    assert_eq!(
        session.resources().skill("ver-user").unwrap().description,
        "User versioned stable"
    );
    assert_eq!(
        session.resources().skill("ver-proj").unwrap().description,
        "Project versioned 2.0.0"
    );
    assert!(session.resources().skill("manifest-user").is_some());
    assert!(session.resources().skill("manifest-proj").is_some());

    // Precedence invariants: ancestor < workspace .agent < .agents < .loom.
    assert_eq!(
        session.resources().skill("ws-vs-anc").unwrap().description,
        "From workspace legacy agent"
    );
    assert_eq!(
        session
            .resources()
            .skill("agents-vs-legacy")
            .unwrap()
            .description,
        "From workspace agents"
    );
    assert_eq!(
        session
            .resources()
            .skill("loom-vs-agents")
            .unwrap()
            .description,
        "From workspace loom"
    );

    // Corrupting the project discovery manifest causes `/skills reload` to
    // fail closed and retain the previous snapshot intact.
    write_file(&project_manifest_file, "{ corrupted");
    let err = session.run_command("skills", "reload").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(
        session.resources().skill("manifest-proj").is_some(),
        "failed strict reload via /skills reload must preserve previous snapshot"
    );

    // Disabling `ancestor_discovery` and leaving `include_legacy_agent_skills`
    // at default `false` omits ancestor and legacy `.agent/skills` roots.
    let narrow_cfg = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: ResourcesSettings {
            include_agents_skills: Some(true),
            include_legacy_agent_skills: None,
            ancestor_discovery: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    let narrow_session = CodingSession::builder(&workspace)
        .config(narrow_cfg)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert!(narrow_session.resources().skill("anc-legacy").is_none());
    assert!(narrow_session.resources().skill("anc-agents").is_none());
    assert!(narrow_session.resources().skill("anc-loom").is_none());
    assert!(narrow_session.resources().skill("ws-vs-anc").is_none());
    assert_eq!(
        narrow_session
            .resources()
            .skill("agents-vs-legacy")
            .unwrap()
            .description,
        "From workspace agents"
    );
}

#[tokio::test]
async fn repl_propagates_skills_show_not_found_and_reports_disabled_skills_command_as_unknown() {
    use loom_coding_agent::frontend::repl::{CommandAction, handle_command};

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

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

    // `/skills show missing` must propagate the handler's NotFound error instead
    // of misreporting `/skills` as an unknown command.
    let err = handle_command(&mut session, "/skills show missing")
        .await
        .expect_err("missing skill in /skills show must return Err(NotFound)");
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert!(
        err.message.contains("unknown skill: missing"),
        "unexpected error: {err}"
    );

    // When `command:skills` is disabled, REPL must still report unknown command.
    let disabled_cfg = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        builtins: BuiltinsSettings {
            disabled: vec!["command:skills".to_string()],
        },
        resources: ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    let mut disabled_session = CodingSession::builder(&workspace)
        .config(disabled_cfg)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .build()
        .unwrap();
    match handle_command(&mut disabled_session, "/skills list")
        .await
        .unwrap()
    {
        CommandAction::Output(msg) => {
            assert!(
                msg.contains("unknown command: /skills"),
                "disabled command:skills must report unknown command: {msg}"
            );
        }
        other => panic!("expected unknown command Output, got {other:?}"),
    }
}
