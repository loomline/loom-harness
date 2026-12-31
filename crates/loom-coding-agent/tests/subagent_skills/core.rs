use std::sync::Arc;

use loom_coding_agent::config::SubagentDefinitionConfig;
use loom_coding_agent::host::{CodingHostAssembly, CodingHostOptions};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{AgentEndReason, CancellationToken, ModelProvider};
use loom_subagent::SubagentDefinition;
use serde_json::json;

use crate::{
    RoutingProvider, add_dep_worker, add_model, add_worker, child_metadata, child_session_id,
    child_tool_results, delegate_call, extract_tool_results, git, git_repo, load_entries,
    make_session, resume_spec, run, session_tool_results, test_config, tool_names,
    tool_result_text, user_texts, workspace, write_skill,
};

#[tokio::test]
async fn parent_child_and_resume_do_not_share_skill_load_cache() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &config_dir.join("skills"),
        "alpha",
        "Alpha skill description",
        "",
        "ALPHA_SECRET_BODY_CONTENT",
    );

    let mut config = test_config();
    add_worker(&mut config, "worker", "child-model");

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![("p_skill_1", "skill", json!({"name": "alpha"}))],
    );
    provider.push_calls(
        "test-model",
        vec![("p_skill_2", "skill", json!({"name": "alpha"}))],
    );
    provider.push_calls(
        "test-model",
        vec![delegate_call("p_del", "worker", "load alpha", false)],
    );
    provider.push_text("test-model", "delegated");

    provider.push_calls(
        "child-model",
        vec![("c_skill_1", "skill", json!({"name": "alpha"}))],
    );
    provider.push_calls(
        "child-model",
        vec![("c_skill_2", "skill", json!({"name": "alpha"}))],
    );
    provider.push_text("child-model", "child initial done");

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);

    let parent_skills = session_tool_results(&session, "skill");
    assert_eq!(parent_skills.len(), 2);
    assert!(parent_skills[0].0.contains("ALPHA_SECRET_BODY_CONTENT"));
    assert!(
        parent_skills[1]
            .0
            .contains("already loaded in this session")
    );

    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let child_skills = child_tool_results(&session.store(), &child_id, "skill");
    assert_eq!(child_skills.len(), 2);
    assert!(
        child_skills[0].0.contains("ALPHA_SECRET_BODY_CONTENT")
            && !child_skills[0].0.contains("already loaded in this session"),
        "child must NOT inherit parent SkillLoadCache: {:?}",
        child_skills[0]
    );
    assert!(
        child_skills[1].0.contains("already loaded in this session"),
        "second load inside same child run should hit child cache: {:?}",
        child_skills[1]
    );

    provider.push_calls(
        "child-model",
        vec![("c_skill_3", "skill", json!({"name": "alpha"}))],
    );
    provider.push_text("child-model", "child resumed done");
    let def = session
        .subagent_host()
        .resolve_definition("worker")
        .unwrap();
    let resumed = session
        .subagent_host()
        .resume_child_with_worktree(
            &resume_spec(&child_id, "reload alpha after resume", def),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.final_text, "child resumed done");

    let child_skills_after = child_tool_results(&session.store(), &child_id, "skill");
    assert_eq!(child_skills_after.len(), 3);
    assert!(
        child_skills_after[2]
            .0
            .contains("ALPHA_SECRET_BODY_CONTENT")
            && !child_skills_after[2]
                .0
                .contains("already loaded in this session"),
        "resumed child must get a fresh SkillLoadCache: {:?}",
        child_skills_after[2]
    );
}

#[tokio::test]
async fn worktree_subagent_and_self_rediscover_worktree_skills_without_leaking_parent_paths() {
    let (dir, repo) = git_repo();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &config_dir.join("skills"),
        "user-skill",
        "User scoped skill",
        "",
        "USER_SKILL_BODY",
    );
    write_skill(
        &repo.join(".loom/skills"),
        "repo-skill",
        "Committed project skill",
        "",
        "REPO_SKILL_BODY",
    );
    git(&repo, &["add", ".loom/skills"]);
    git(&repo, &["commit", "-q", "-m", "add repo skill"]);
    write_skill(
        &repo.join(".loom/skills"),
        "parent-only",
        "Uncommitted parent skill",
        "",
        "PARENT_ONLY_BODY",
    );

    let mut config = test_config();
    config.trust_project = true;
    add_worker(&mut config, "worker", "child-model");

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call(
            "del_worker",
            "worker",
            "inspect skills",
            true,
        )],
    );
    provider.push_calls(
        "child-model",
        vec![
            ("w_s1", "skill", json!({"name": "repo-skill"})),
            ("w_s2", "skill", json!({"name": "parent-only"})),
        ],
    );
    provider.push_text("child-model", "worker done");

    provider.push_calls(
        "test-model",
        vec![delegate_call(
            "del_self",
            "self",
            "inspect self skills",
            true,
        )],
    );
    provider.push_calls(
        "test-model",
        vec![("s_s1", "skill", json!({"name": "repo-skill"}))],
    );
    provider.push_text("test-model", "self done");
    provider.push_text("test-model", "all done");

    let mut session = make_session(
        &repo,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let delegates = session_tool_results(&session, "delegate");
    assert_eq!(delegates.len(), 2);
    let worker_id = child_session_id(&delegates[0].0);
    let self_id = child_session_id(&delegates[1].0);

    let canon_repo = std::fs::canonicalize(&repo).unwrap();
    let canon_user_cfg = std::fs::canonicalize(&config_dir).unwrap();

    let worker_meta = child_metadata(&load_entries(&session.store(), &worker_id)).unwrap();
    let worker_wt = std::fs::canonicalize(worker_meta["worktree_path"].as_str().unwrap()).unwrap();
    let worker_reqs = provider.requests_for("child-model");
    let worker_sys = worker_reqs[0].system.as_deref().unwrap_or_default();
    assert!(
        worker_sys.contains(
            &worker_wt
                .join(".loom/skills/repo-skill")
                .display()
                .to_string()
        )
    );
    assert!(
        worker_sys.contains(
            &canon_user_cfg
                .join("skills/user-skill")
                .display()
                .to_string()
        )
    );
    assert!(
        !worker_sys.contains(
            &canon_repo
                .join(".loom/skills/repo-skill")
                .display()
                .to_string()
        )
    );
    assert!(!worker_sys.contains("parent-only"));

    let worker_skill_results = child_tool_results(&session.store(), &worker_id, "skill");
    assert_eq!(worker_skill_results.len(), 2);
    assert!(!worker_skill_results[0].1);
    assert!(
        worker_skill_results[0].0.contains(
            &worker_wt
                .join(".loom/skills/repo-skill")
                .display()
                .to_string()
        )
    );
    assert!(worker_skill_results[0].0.contains("REPO_SKILL_BODY"));
    assert!(worker_skill_results[1].1 && worker_skill_results[1].0.contains("unknown skill"));

    let self_meta = child_metadata(&load_entries(&session.store(), &self_id)).unwrap();
    let self_wt = std::fs::canonicalize(self_meta["worktree_path"].as_str().unwrap()).unwrap();
    let test_model_reqs = provider.requests_for("test-model");
    let self_sys = test_model_reqs[2].system.as_deref().unwrap_or_default();
    assert!(self_sys.contains(&format!("# Workspace\n{}", self_wt.display())));
    assert!(
        self_sys.contains(
            &self_wt
                .join(".loom/skills/repo-skill")
                .display()
                .to_string()
        )
    );
    assert!(
        self_sys.contains(
            &canon_user_cfg
                .join("skills/user-skill")
                .display()
                .to_string()
        )
    );
    assert!(
        !self_sys.contains(
            &canon_repo
                .join(".loom/skills/repo-skill")
                .display()
                .to_string()
        )
    );
    assert!(!self_sys.contains("parent-only"));
}

#[tokio::test]
async fn worktree_subagent_in_repo_subdirectory_discovers_subdirectory_skills_confined_to_worktree()
{
    let (dir, repo) = git_repo();
    let config_dir = dir.path().join("user-cfg");
    let subdir = repo.join("packages/app");
    std::fs::create_dir_all(&subdir).unwrap();

    write_skill(
        &repo.join(".loom/skills"),
        "root-skill",
        "At repo root",
        "",
        "ROOT_BODY",
    );
    write_skill(
        &repo.join(".loom/skills"),
        "shared-skill",
        "From repo root",
        "",
        "SHARED_ROOT",
    );
    write_skill(
        &subdir.join(".loom/skills"),
        "app-skill",
        "In packages/app",
        "",
        "APP_BODY",
    );
    write_skill(
        &subdir.join(".loom/skills"),
        "shared-skill",
        "From packages app",
        "",
        "SHARED_APP",
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "add subdir skills"]);

    let mut config = test_config();
    config.trust_project = true;
    add_worker(&mut config, "worker", "child-model");

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call(
            "del_sub",
            "worker",
            "check subdir skills",
            true,
        )],
    );
    provider.push_text("test-model", "done");
    provider.push_calls(
        "child-model",
        vec![
            ("c1", "skill", json!({"name": "app-skill"})),
            ("c2", "skill", json!({"name": "shared-skill"})),
        ],
    );
    provider.push_text("child-model", "subdir done");

    let mut session = make_session(
        &subdir,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let meta = child_metadata(&load_entries(&session.store(), &child_id)).unwrap();
    let wt = std::fs::canonicalize(meta["worktree_path"].as_str().unwrap()).unwrap();
    let canon_repo = std::fs::canonicalize(&repo).unwrap();

    let child_reqs = provider.requests_for("child-model");
    let child_sys = child_reqs[0].system.as_deref().unwrap_or_default();
    assert!(child_sys.contains(&wt.join(".loom/skills/root-skill").display().to_string()));
    assert!(
        child_sys.contains(
            &wt.join("packages/app/.loom/skills/app-skill")
                .display()
                .to_string()
        )
    );
    assert!(child_sys.contains("From packages app"));
    assert!(
        !child_sys.contains(
            &canon_repo
                .join("packages/app/.loom/skills")
                .display()
                .to_string()
        )
    );

    let results = child_tool_results(&session.store(), &child_id, "skill");
    assert_eq!(results.len(), 2);
    assert!(results[0].0.contains("APP_BODY"));
    assert!(results[1].0.contains("SHARED_APP"));
}

#[tokio::test]
async fn child_omits_skills_prompt_section_when_skill_tool_is_filtered_out() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &config_dir.join("skills"),
        "alpha",
        "Alpha skill",
        "",
        "ALPHA_BODY",
    );

    let mut config = test_config();
    add_model(&mut config, "m-disallowed");
    add_model(&mut config, "m-allowlist");
    config.subagents.insert(
        "no-skill-deny".to_string(),
        SubagentDefinitionConfig {
            description: "disallows skill".to_string(),
            model: Some("m-disallowed".to_string()),
            disallowed_tools: vec!["skill".to_string()],
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "read-only-list".to_string(),
        SubagentDefinitionConfig {
            description: "allowlists only read".to_string(),
            model: Some("m-allowlist".to_string()),
            tools: Some(vec!["read".to_string()]),
            ..SubagentDefinitionConfig::default()
        },
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![
            delegate_call("d1", "no-skill-deny", "check deny", false),
            delegate_call("d2", "read-only-list", "check allowlist", false),
        ],
    );
    provider.push_text("test-model", "done");
    provider.push_text("m-disallowed", "deny ok");
    provider.push_text("m-allowlist", "allow ok");

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    for model in ["m-disallowed", "m-allowlist"] {
        let reqs = provider.requests_for(model);
        assert!(!tool_names(&reqs[0]).contains(&"skill"));
        let sys = reqs[0].system.as_deref().unwrap_or_default();
        assert!(
            !sys.contains("# Skills"),
            "{model} must omit # Skills: {sys}"
        );
        assert!(!sys.contains("Alpha skill"), "{sys}");
    }
}

#[tokio::test]
async fn child_skills_prompt_respects_configured_metadata_budget() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    for idx in 0..8 {
        write_skill(
            &config_dir.join("skills"),
            &format!("budget-skill-{idx}"),
            &format!("Detailed description for skill number {idx} with extra words"),
            "",
            "BODY",
        );
    }

    let mut config = test_config();
    config.resources.skills_metadata_max_bytes = Some(280);
    add_worker(&mut config, "budget-worker", "child-model");

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call("d_budget", "budget-worker", "check", false)],
    );
    provider.push_text("test-model", "done");
    provider.push_text("child-model", "budget ok");

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let reqs = provider.requests_for("child-model");
    let sys = reqs[0].system.as_deref().unwrap_or_default();
    let skills_section = sys
        .split("# Skills\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n# ").next())
        .expect("child should render # Skills");
    assert!(
        skills_section.len() <= 280,
        "child # Skills ({} bytes) exceeded budget 280:\n{skills_section}",
        skills_section.len()
    );
}

#[tokio::test]
async fn dependencies_skills_fail_closed_on_invalid_untrusted_disabled_or_over_budget() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    let outside = dir.path().join("outside-skills");
    write_skill(&outside, "secret", "Outside skill", "", "SECRET_OUTSIDE");
    write_skill(
        &ws.join("repo-skills"),
        "untrusted-repo",
        "Repo skill",
        "",
        "UNTRUSTED",
    );
    write_skill(
        &config_dir.join("skills"),
        "user-only",
        "Slash-only skill",
        "disable-model-invocation: true",
        "SLASH_ONLY_BODY",
    );
    write_skill(
        &config_dir.join("skills"),
        "oversized",
        "Over 24KB",
        "",
        &"x".repeat(25_000),
    );
    write_skill(
        &config_dir.join("skills"),
        "big-a",
        "Big A",
        "",
        &"a".repeat(18_000),
    );
    write_skill(
        &config_dir.join("skills"),
        "big-b",
        "Big B",
        "",
        &"b".repeat(18_000),
    );
    write_skill(
        &config_dir.join("skills"),
        "big-c",
        "Big C",
        "",
        &"c".repeat(18_000),
    );

    let mut config = test_config();
    config.trust_project = false;

    let cases: [(&str, Vec<String>, &str); 6] = [
        ("dep-unknown", vec!["does-not-exist".into()], "unknown"),
        (
            "dep-escape",
            vec!["../outside-skills/secret/SKILL.md".into()],
            "escape",
        ),
        (
            "dep-untrusted-repo",
            vec!["//repo-skills/untrusted-repo/SKILL.md".into()],
            "untrusted",
        ),
        (
            "dep-disabled-model",
            vec!["user-only".into()],
            "disable-model-invocation",
        ),
        ("dep-over-item", vec!["oversized".into()], "budget"),
        (
            "dep-over-total",
            vec!["big-a".into(), "big-b".into(), "big-c".into()],
            "budget",
        ),
    ];
    for (name, skills, _) in &cases {
        add_dep_worker(&mut config, name, "child-model", skills.clone());
    }

    let provider = Arc::new(RoutingProvider::new());
    let call_ids = ["c0", "c1", "c2", "c3", "c4", "c5"];
    for (idx, (name, _, _)) in cases.iter().enumerate() {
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
    for (name, _, expected) in &cases {
        assert_eq!(run(&mut session, name).await, AgentEndReason::Completed);
        let results = session_tool_results(&session, "delegate");
        let (text, is_error) = results.last().unwrap();
        assert!(*is_error, "case `{name}` must fail closed: {text}");
        assert!(
            text.to_ascii_lowercase().contains(expected),
            "case `{name}`: {text}"
        );
    }
    assert_eq!(provider.request_count("child-model"), 0);

    #[cfg(unix)]
    {
        let link_dir = ws.join("linked-skills");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), link_dir.join("sym-secret")).unwrap();
        let mut trusted_cfg = test_config();
        trusted_cfg.trust_project = true;
        add_dep_worker(
            &mut trusted_cfg,
            "dep-symlink-escape",
            "child-model",
            vec!["./linked-skills/sym-secret/SKILL.md".into()],
        );
        let sym_provider = Arc::new(RoutingProvider::new());
        sym_provider.push_calls(
            "test-model",
            vec![delegate_call("d_sym", "dep-symlink-escape", "try", false)],
        );
        sym_provider.push_text("test-model", "handled");
        let mut trusted_session = make_session(
            &ws,
            &config_dir,
            trusted_cfg,
            sym_provider.clone() as Arc<dyn ModelProvider>,
        );
        assert_eq!(
            run(&mut trusted_session, "sym").await,
            AgentEndReason::Completed
        );
        let res = session_tool_results(&trusted_session, "delegate");
        assert!(res.last().unwrap().1);
        assert!(
            res.last()
                .unwrap()
                .0
                .to_ascii_lowercase()
                .contains("symbolic link")
        );
        assert_eq!(sym_provider.request_count("child-model"), 0);
    }

    let mut disabled_cfg = test_config();
    add_dep_worker(
        &mut disabled_cfg,
        "dep-when-disabled",
        "child-model",
        vec!["big-a".into()],
    );
    let disabled_provider = Arc::new(RoutingProvider::new());
    disabled_provider.push_calls(
        "test-model",
        vec![delegate_call("d_off", "dep-when-disabled", "try", false)],
    );
    disabled_provider.push_text("test-model", "done");

    let catalog = loom_coding_agent::config::build_catalog(&disabled_cfg);
    let resolved = loom_coding_agent::config::resolve_model(&disabled_cfg, &catalog).unwrap();
    let mut prepared = CodingHostAssembly::new(
        &ws,
        disabled_cfg,
        resolved,
        Some(disabled_provider.clone() as Arc<dyn ModelProvider>),
        CodingHostOptions::from_session(
            SessionOptions::new()
                .with_config_dir(&config_dir)
                .without_extensions(),
        ),
    )
    .prepare()
    .unwrap();
    prepared.hooks = prepared.hooks.without_skills();
    let mut host_session = prepared.start().unwrap();
    assert_eq!(
        host_session
            .run_turn("go", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let projected = host_session.session().project().unwrap();
    let results = extract_tool_results(&projected, "delegate");
    assert!(results[0].1 && results[0].0.to_ascii_lowercase().contains("disabled"));
    assert_eq!(disabled_provider.request_count("child-model"), 0);
}

#[tokio::test]
async fn dependencies_skills_preloads_once_and_narrows_prompt_and_skill_tool() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    write_skill(
        &config_dir.join("skills"),
        "alpha",
        "Allowed user",
        "",
        "PRELOADED_ALPHA_BODY",
    );
    write_skill(
        &config_dir.join("skills"),
        "other-parent",
        "Unlisted",
        "",
        "OTHER_PARENT_BODY",
    );
    write_skill(
        &ws.join("extra"),
        "beta",
        "Allowed repo",
        "",
        "PRELOADED_BETA_BODY",
    );

    let mut config = test_config();
    config.trust_project = true;
    add_dep_worker(
        &mut config,
        "focused",
        "child-model",
        vec!["alpha".into(), "//extra/beta/SKILL.md".into()],
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call("d_foc", "focused", "TASK_ONE", false)],
    );
    provider.push_text("test-model", "delegated focused");
    provider.push_calls(
        "child-model",
        vec![
            ("c_probe", "skill", json!({"name": "other-parent"})),
            ("c_ok", "skill", json!({"name": "alpha"})),
        ],
    );
    provider.push_text("child-model", "initial focused done");

    let mut session = make_session(
        &ws,
        &config_dir,
        config,
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);

    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let child_reqs = provider.requests_for("child-model");
    let initial_sys = child_reqs[0].system.as_deref().unwrap_or_default();
    assert!(initial_sys.contains("- alpha:") && initial_sys.contains("- beta:"));
    assert!(!initial_sys.contains("other-parent"), "{initial_sys}");

    let initial_users = user_texts(&child_reqs[0]);
    assert_eq!(initial_users.len(), 1);
    assert!(initial_users[0].contains("PRELOADED_ALPHA_BODY"));
    assert!(initial_users[0].contains("PRELOADED_BETA_BODY"));
    assert!(initial_users[0].contains("TASK_ONE"));

    let skill_res = child_tool_results(&session.store(), &child_id, "skill");
    assert_eq!(skill_res.len(), 2);
    assert!(skill_res[0].1 && skill_res[0].0.contains("unknown skill: other-parent"));
    assert!(!skill_res[1].1 && skill_res[1].0.contains("PRELOADED_ALPHA_BODY"));

    provider.push_calls(
        "child-model",
        vec![
            ("r_probe", "skill", json!({"name": "other-parent"})),
            ("r_ok", "skill", json!({"name": "alpha"})),
        ],
    );
    provider.push_text("child-model", "resumed focused done");
    let def = session
        .subagent_host()
        .resolve_definition("focused")
        .unwrap();
    let resumed = session
        .subagent_host()
        .resume_child_with_worktree(
            &resume_spec(&child_id, "FOLLOW_UP_TASK", def),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.final_text, "resumed focused done");

    let all_child_reqs = provider.requests_for("child-model");
    let resume_users = user_texts(&all_child_reqs[2]);
    assert_eq!(resume_users.len(), 2);
    assert!(resume_users[0].contains("PRELOADED_ALPHA_BODY"));
    assert_eq!(resume_users[1], "FOLLOW_UP_TASK");
    assert!(
        !all_child_reqs[2]
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("other-parent")
    );

    let skill_res_after = child_tool_results(&session.store(), &child_id, "skill");
    assert_eq!(skill_res_after.len(), 4);
    assert!(skill_res_after[2].1 && skill_res_after[2].0.contains("unknown skill: other-parent"));
    assert!(!skill_res_after[3].1 && skill_res_after[3].0.contains("PRELOADED_ALPHA_BODY"));
}

#[tokio::test]
async fn dependencies_skills_cold_resume_uses_persisted_origin_path() {
    let (dir, ws) = workspace();
    let config_dir = dir.path().join("user-cfg");
    let agents_dir = config_dir.join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    write_skill(
        &agents_dir,
        "local-helper",
        "Relative skill",
        "",
        "RELATIVE_LOCAL_SKILL_BODY",
    );
    std::fs::write(
        agents_dir.join("rel-agent.md"),
        "---\nname: rel-agent\ndescription: uses relative skill\nmodel: child-model\ndependencies:\n  skills:\n    - ./local-helper/SKILL.md\n---\nFollow instructions.\n",
    )
    .unwrap();

    let mut config = test_config();
    add_model(&mut config, "child-model");

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![delegate_call("d_rel", "rel-agent", "FIRST_TURN", false)],
    );
    provider.push_text("test-model", "delegated");
    provider.push_text("child-model", "initial rel ok");

    let mut session = make_session(
        &ws,
        &config_dir,
        config.clone(),
        provider.clone() as Arc<dyn ModelProvider>,
    );
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let meta = child_metadata(&load_entries(&session.store(), &child_id)).unwrap();
    assert!(meta.get("origin_path").and_then(|v| v.as_str()).is_some());
    assert_eq!(
        meta.get("definition_source").and_then(|v| v.as_str()),
        Some("global")
    );
    assert!(
        user_texts(&provider.requests_for("child-model")[0])[0]
            .contains("RELATIVE_LOCAL_SKILL_BODY")
    );

    let parent_id = session.session_id().to_string();
    drop(session);
    std::fs::remove_file(agents_dir.join("rel-agent.md")).unwrap();

    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push_text("child-model", "cold resumed ok");
    let session2 = CodingSession::builder(&ws)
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
    assert!(
        session2
            .subagent_host()
            .resolve_definition("rel-agent")
            .is_err()
    );

    let pinned_def: SubagentDefinition =
        serde_json::from_value(meta["definition_spec"].clone()).unwrap();
    let resumed = session2
        .subagent_host()
        .resume_child_with_worktree(
            &resume_spec(&child_id, "COLD_FOLLOW_UP", pinned_def),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.final_text, "cold resumed ok");
    let cold_users = user_texts(&provider2.requests_for("child-model")[0]);
    assert_eq!(cold_users.len(), 2);
    assert_eq!(cold_users[1], "COLD_FOLLOW_UP");
}
