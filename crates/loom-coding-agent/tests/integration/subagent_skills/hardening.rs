use std::sync::Arc;

use loom_coding_agent::config::SubagentDefinitionConfig;
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{AgentEndReason, CancellationToken, ModelProvider};
use loom_layout::WorkspaceLayout;
use loom_resources::{ResourceLoader, ResourceSet, Skill, SkillOrigin, SkillOriginScope};
use loom_subagent::{SubagentDefinition, SubagentDependencies};
use serde_json::json;

use super::{
    RoutingProvider, add_dep_worker, add_model, add_worker, child_metadata, child_session_id,
    child_tool_results, delegate_call, git, git_repo, load_entries, make_session, resume_spec, run,
    session_tool_results, test_config, tool_names, tool_result_text, user_texts, workspace,
    write_skill,
};

#[tokio::test]
async fn dependencies_skills_enforces_resource_filters_and_disabled_builtins_on_path_refs() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &ws.join("extra"),
        "secret",
        "Filtered out skill",
        "",
        "SECRET_BODY",
    );
    write_skill(
        &ws.join("extra"),
        "foo",
        "Disabled builtin skill",
        "",
        "FOO_BODY",
    );

    let mut config = test_config();
    config.trust_project = true;
    config.resources.filters = vec!["!secret".to_string()];
    config.builtins.disabled = vec!["skill:foo".to_string()];
    add_dep_worker(
        &mut config,
        "uses-filtered",
        "child-model",
        vec!["//extra/secret/SKILL.md".into()],
    );
    add_dep_worker(
        &mut config,
        "uses-disabled",
        "child-model",
        vec!["//extra/foo/SKILL.md".into()],
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call("d1", "uses-filtered", "try", false)],
    );
    provider.push_text("test-model", "handled 1");
    provider.push_calls(
        "test-model",
        vec![delegate_call("d2", "uses-disabled", "try", false)],
    );
    provider.push_text("test-model", "handled 2");

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    let results1 = session_tool_results(&session, "delegate");
    assert!(
        results1[0].1,
        "filtered path skill must fail closed: {:?}",
        results1[0]
    );
    assert!(
        results1[0].0.to_ascii_lowercase().contains("filter"),
        "{:?}",
        results1[0]
    );

    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);
    let results2 = session_tool_results(&session, "delegate");
    assert!(
        results2[1].1,
        "disabled builtin path skill must fail closed: {:?}",
        results2[1]
    );
    assert!(
        results2[1].0.to_ascii_lowercase().contains("disabled"),
        "{:?}",
        results2[1]
    );
    assert_eq!(provider.request_count("child-model"), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn dependencies_skills_rejects_absolute_path_through_symlink_even_when_skill_in_catalog() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    let agents_dir = config_dir.join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    write_skill(
        &config_dir.join("skills"),
        "alpha",
        "Catalog skill",
        "",
        "ALPHA_BODY",
    );

    // Symlinked ancestor directory, symlinked skill directory, and symlinked SKILL.md.
    let sym_parent = dir.path().join("sym-skills-root");
    std::os::unix::fs::symlink(config_dir.join("skills"), &sym_parent).unwrap();
    let sym_dir = dir.path().join("sym-alpha-dir");
    std::os::unix::fs::symlink(config_dir.join("skills/alpha"), &sym_dir).unwrap();
    let real_with_sym_file = dir.path().join("alpha");
    std::fs::create_dir_all(&real_with_sym_file).unwrap();
    std::os::unix::fs::symlink(
        config_dir.join("skills/alpha/SKILL.md"),
        real_with_sym_file.join("SKILL.md"),
    )
    .unwrap();

    let agent_specs = [
        ("abs-sym-ancestor", sym_parent.join("alpha/SKILL.md")),
        ("abs-sym-dir", sym_dir.join("SKILL.md")),
        ("abs-sym-file", real_with_sym_file.join("SKILL.md")),
    ];
    for (name, path) in &agent_specs {
        std::fs::write(
            agents_dir.join(format!("{name}.md")),
            format!(
                "---\nname: {name}\ndescription: abs symlink test\nmodel: child-model\ndependencies:\n  skills:\n    - {}\n---\nBody.\n",
                path.display()
            ),
        )
        .unwrap();
    }

    let mut config = test_config();
    add_model(&mut config, "child-model");

    let provider = Arc::new(RoutingProvider::new());
    let call_ids = ["s0", "s1", "s2"];
    for (idx, (name, _)) in agent_specs.iter().enumerate() {
        provider.push_calls(
            "test-model",
            vec![delegate_call(call_ids[idx], name, "try", false)],
        );
        provider.push_text("test-model", "handled");
    }

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    for (name, _) in &agent_specs {
        assert_eq!(run(&mut session, name).await, AgentEndReason::Completed);
        let results = session_tool_results(&session, "delegate");
        let (text, is_error) = results.last().unwrap();
        assert!(*is_error, "{name} must fail closed: {text}");
        assert!(
            text.to_ascii_lowercase().contains("symbolic link"),
            "{name} expected symbolic link rejection: {text}"
        );
    }
    assert_eq!(provider.request_count("child-model"), 0);
}

#[tokio::test]
async fn worktree_cold_resume_reroutes_relative_dependencies_after_parent_agent_file_deleted() {
    let (dir, repo) = git_repo();
    let config_dir = dir.path().join("user-cfg");
    let agents_dir = repo.join(".agents/agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    write_skill(
        &repo.join(".agents/skills"),
        "wt-local",
        "Worktree relative skill",
        "",
        "WORKTREE_RELATIVE_BODY",
    );
    std::fs::write(
        agents_dir.join("wt-rel.md"),
        "---\nname: wt-rel\ndescription: worktree relative dep\nmodel: child-model\ndependencies:\n  skills:\n    - ../skills/wt-local/SKILL.md\n---\nWork in worktree.\n",
    )
    .unwrap();
    git(&repo, &["add", ".agents"]);
    git(
        &repo,
        &["commit", "-q", "-m", "add agent and relative skill"],
    );

    let mut config = test_config();
    config.trust_project = true;
    add_model(&mut config, "child-model");

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call("d_wt", "wt-rel", "INITIAL_WT_TASK", true)],
    );
    provider.push_text("test-model", "delegated");
    provider.push_text("child-model", "initial wt ok");

    let mut session = make_session(
        &repo,
        &config_dir,
        config.clone(),
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let meta = child_metadata(&load_entries(&session.store(), &child_id)).unwrap();
    let wt = std::fs::canonicalize(meta["worktree_path"].as_str().unwrap()).unwrap();
    let first_sys = provider.requests_for("child-model")[0]
        .system
        .as_deref()
        .unwrap_or_default()
        .to_string();
    assert!(
        first_sys.contains(&wt.join(".agents/skills/wt-local").display().to_string()),
        "worktree relative dep must resolve inside worktree: {first_sys}"
    );

    // Delete parent agent file before cold resume; child worktree still has the skill.
    let parent_id = session.session_id().to_string();
    drop(session);
    std::fs::remove_file(agents_dir.join("wt-rel.md")).unwrap();

    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push_calls(
        "child-model",
        vec![("c_wt", "skill", json!({"name": "wt-local"}))],
    );
    provider2.push_text("child-model", "cold wt resumed ok");

    let session2 = CodingSession::builder(&repo)
        .config(config)
        .provider(provider2.clone() as Arc<dyn ModelProvider>)
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        )
        .resume(&parent_id)
        .build()
        .unwrap();
    let pinned_def: SubagentDefinition =
        serde_json::from_value(meta["definition_spec"].clone()).unwrap();
    let resumed = session2
        .subagent_host()
        .resume_child_with_worktree(
            &resume_spec(&child_id, "COLD_WT_FOLLOW_UP", pinned_def),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.final_text, "cold wt resumed ok");

    let cold_reqs = provider2.requests_for("child-model");
    let cold_sys = cold_reqs[0].system.as_deref().unwrap_or_default();
    assert!(
        cold_sys.contains(&wt.join(".agents/skills/wt-local").display().to_string()),
        "cold resumed worktree must still resolve skill inside worktree: {cold_sys}"
    );
    let cold_users = user_texts(&cold_reqs[0]);
    assert_eq!(cold_users.len(), 2);
    assert_eq!(cold_users[1], "COLD_WT_FOLLOW_UP");
}

#[tokio::test]
async fn child_seeds_skill_tool_when_parent_had_no_skills_and_omits_empty_skill_tool_in_worktree() {
    // Part A: parent has 0 skills, child declares path-loaded dependencies.skills.
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &ws.join("extra"),
        "beta",
        "Path-only child skill",
        "",
        "BETA_ONLY_BODY",
    );

    let mut config = test_config();
    config.trust_project = true;
    add_dep_worker(
        &mut config,
        "seeded-child",
        "child-model",
        vec!["//extra/beta/SKILL.md".into()],
    );
    add_model(&mut config, "denied-model");
    config.subagents.insert(
        "denied-child".to_string(),
        SubagentDefinitionConfig {
            description: "disallows skill despite dep".to_string(),
            model: Some("denied-model".to_string()),
            disallowed_tools: vec!["skill".to_string()],
            dependencies: SubagentDependencies {
                skills: vec!["//extra/beta/SKILL.md".into()],
                ..Default::default()
            },
            ..SubagentDefinitionConfig::default()
        },
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![
            delegate_call("d_seed", "seeded-child", "use beta", false),
            delegate_call("d_deny", "denied-child", "no tool", false),
        ],
    );
    provider.push_text("test-model", "done A");
    provider.push_calls(
        "child-model",
        vec![("c_beta", "skill", json!({"name": "beta"}))],
    );
    provider.push_text("child-model", "seeded ok");
    provider.push_text("denied-model", "denied ok");

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    // Parent had 0 skills, so parent request must not advertise `skill`.
    assert!(!tool_names(&provider.requests_for("test-model")[0]).contains(&"skill"));

    // Seeded child MUST get `skill` tool and `# Skills` for beta.
    let seeded_reqs = provider.requests_for("child-model");
    assert!(
        tool_names(&seeded_reqs[0]).contains(&"skill"),
        "child with dependencies.skills must receive seeded skill tool: {:?}",
        tool_names(&seeded_reqs[0])
    );
    assert!(
        seeded_reqs[0]
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("- beta:")
    );
    let delegates = session_tool_results(&session, "delegate");
    let seeded_id = child_session_id(&delegates[0].0);
    let skill_res = child_tool_results(&session.store(), &seeded_id, "skill");
    assert_eq!(skill_res.len(), 1);
    assert!(!skill_res[0].1 && skill_res[0].0.contains("BETA_ONLY_BODY"));

    // Child with `disallowed_tools = ["skill"]` must still exclude `skill` and omit `# Skills`.
    let denied_reqs = provider.requests_for("denied-model");
    assert!(!tool_names(&denied_reqs[0]).contains(&"skill"));
    assert!(
        !denied_reqs[0]
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("# Skills")
    );

    // Part B: parent has ONLY an uncommitted project skill; worktree has 0 skills -> omit empty SkillTool.
    let (repo_dir, repo) = git_repo();
    let repo_cfg_dir = repo_dir.path().join("cfg");
    write_skill(
        &repo.join(".loom/skills"),
        "uncommitted-only",
        "Only in parent",
        "",
        "PARENT_ONLY",
    );
    let mut wt_config = test_config();
    wt_config.trust_project = true;
    add_worker(&mut wt_config, "wt-empty", "wt-model");

    let wt_provider = Arc::new(RoutingProvider::new());
    wt_provider.push_calls(
        "test-model",
        vec![delegate_call("d_wt", "wt-empty", "check empty", true)],
    );
    wt_provider.push_text("test-model", "done B");
    wt_provider.push_text("wt-model", "wt ok");

    let mut wt_session = make_session(
        &repo,
        &repo_cfg_dir,
        wt_config,
        wt_provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut wt_session, "go").await, AgentEndReason::Completed);

    assert!(tool_names(&wt_provider.requests_for("test-model")[0]).contains(&"skill"));
    let wt_reqs = wt_provider.requests_for("wt-model");
    assert!(
        !tool_names(&wt_reqs[0]).contains(&"skill"),
        "worktree child with 0 skills must omit empty builtin skill tool: {:?}",
        tool_names(&wt_reqs[0])
    );
    assert!(
        !wt_reqs[0]
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("# Skills")
    );
}

struct InlineSkillLoader {
    skills: Vec<Skill>,
}

impl ResourceLoader for InlineSkillLoader {
    fn load(&self, _layout: &WorkspaceLayout, _project_trusted: bool) -> ResourceSet {
        ResourceSet {
            skills: self.skills.clone(),
            ..ResourceSet::default()
        }
    }
}

#[tokio::test]
async fn dependencies_skills_rejects_inline_and_file_skill_name_collision() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    write_skill(&ws.join("extra"), "dup", "File dup", "", "FILE_DUP_BODY");

    let loader = Arc::new(InlineSkillLoader {
        skills: vec![Skill::inline(
            "dup",
            "Inline dup",
            "INLINE_DUP_BODY",
            SkillOrigin::inline(SkillOriginScope::User, "inline:dup"),
        )],
    });

    let mut config = test_config();
    config.trust_project = true;
    add_dep_worker(
        &mut config,
        "collider",
        "child-model",
        vec!["dup".into(), "//extra/dup/SKILL.md".into()],
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call("d_col", "collider", "try", false)],
    );
    provider.push_text("test-model", "handled");

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .options(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .with_resource_loader(loader)
                .without_extensions(),
        )
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let results = session_tool_results(&session, "delegate");
    assert!(
        results[0].1,
        "inline+file collision must fail closed: {:?}",
        results[0]
    );
    assert!(
        results[0].0.to_ascii_lowercase().contains("conflicting"),
        "{:?}",
        results[0]
    );
    assert_eq!(provider.request_count("child-model"), 0);
}

#[tokio::test]
async fn nested_worktree_grandchild_cannot_widen_beyond_parent_dependencies_skills_allowlist() {
    let (dir, repo) = git_repo();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &repo.join(".loom/skills"),
        "alpha",
        "Alpha skill",
        "",
        "ALPHA_BODY",
    );
    write_skill(
        &repo.join(".loom/skills"),
        "beta",
        "Beta skill",
        "",
        "BETA_BODY",
    );
    git(&repo, &["add", ".loom/skills"]);
    git(&repo, &["commit", "-q", "-m", "add alpha and beta skills"]);

    let mut config = test_config();
    config.trust_project = true;
    config.subagent.max_depth = Some(2);
    add_dep_worker(
        &mut config,
        "narrow-parent",
        "parent-child-model",
        vec!["alpha".into()],
    );
    add_worker(&mut config, "grand-open", "grand-open-model");
    add_dep_worker(
        &mut config,
        "grand-escape",
        "grand-escape-model",
        vec!["//.loom/skills/beta/SKILL.md".into()],
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call(
            "d_p",
            "narrow-parent",
            "delegate nested",
            false,
        )],
    );
    provider.push_text("test-model", "root done");

    // narrow-parent delegates to both grand-open (worktree=true, no deps) and grand-escape (beta dep).
    provider.push_calls(
        "parent-child-model",
        vec![
            delegate_call("d_g1", "grand-open", "check worktree", true),
            delegate_call("d_g2", "grand-escape", "try escape", true),
        ],
    );
    provider.push_text("parent-child-model", "parent child done");

    // grand-open probes beta (must fail) and loads alpha (must succeed).
    provider.push_calls(
        "grand-open-model",
        vec![
            ("g_beta", "skill", json!({"name": "beta"})),
            ("g_alpha", "skill", json!({"name": "alpha"})),
        ],
    );
    provider.push_text("grand-open-model", "grand open done");

    let mut session = make_session(
        &repo,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    // grand-open must stay narrowed to alpha despite worktree rediscovery!
    let grand_reqs = provider.requests_for("grand-open-model");
    let grand_sys = grand_reqs[0].system.as_deref().unwrap_or_default();
    assert!(grand_sys.contains("- alpha:"), "{grand_sys}");
    assert!(
        !grand_sys.contains("beta"),
        "worktree grandchild must NOT widen beyond parent dependencies.skills allowlist: {grand_sys}"
    );

    // Verify grand-open tool results and grand-escape failure via narrow-parent's transcript.
    let parent_child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let parent_child_delegates = child_tool_results(&session.store(), &parent_child_id, "delegate");
    assert_eq!(parent_child_delegates.len(), 2);

    let grand_open_id = child_session_id(&parent_child_delegates[0].0);
    let grand_skills = child_tool_results(&session.store(), &grand_open_id, "skill");
    assert_eq!(grand_skills.len(), 2);
    assert!(
        grand_skills[0].1 && grand_skills[0].0.contains("unknown skill: beta"),
        "grandchild SkillTool must reject beta outside parent allowlist: {:?}",
        grand_skills[0]
    );
    assert!(!grand_skills[1].1 && grand_skills[1].0.contains("ALPHA_BODY"));

    // grand-escape must fail closed without invoking its model.
    assert!(
        parent_child_delegates[1].1
            && parent_child_delegates[1]
                .0
                .to_ascii_lowercase()
                .contains("allowlist"),
        "grandchild must fail closed when requesting skill outside parent allowlist: {:?}",
        parent_child_delegates[1]
    );
    assert_eq!(provider.request_count("grand-escape-model"), 0);
}
