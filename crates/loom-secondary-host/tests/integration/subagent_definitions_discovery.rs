//! Secondary-host proof for Slice 1a subagent definitions, Markdown+YAML
//! parsing, host-parameterized discovery, manifest filtering, dependency
//! confinement, override monotonicity, and `define_subagent` hardening —
//! completely without `loom-coding-agent`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionMode, Tool, ToolContext};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionSpec, DEFINE_SUBAGENT_TOOL_NAME, DefineSubagentTool, DefinitionSource,
    DelegateTool, DiagnosticSeverity, DiscoveryConfig, LoadedDefinition, ParseOptions,
    RuntimeSubagentToolHost, SubagentDefinition, SubagentLimits, SubagentOverride,
    SubagentProgress, SubagentRegistry, SubagentRuntime, TaskSpawner, discover_subagents,
    parse_subagent_markdown,
};
use serde_json::json;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn markdown_parser_supports_aliases_diagnostics_and_token_estimates() {
    let options = ParseOptions::new().with_alias("customContextFlag", "injectContextFiles");
    let raw = "\
---
name: doc-helper
description: Helps with docs
thoughtLevel: high
readOnly: true
permissionMode: dont-ask
maxTurns: 8
timeoutMs: 0
customContextFlag: false
returnBudget: 2500
color: info
mainAgent: true
subagent: true
unknownExtra: 123
mcpServers:
  docs:
    url: https://example.com/mcp
dependencies:
  skills:
    - summarize
  plugins:
    - pkg-docs
  unknownDep:
    - ignored
---
You are a concise documentation specialist.
";
    let parsed = parse_subagent_markdown(raw, Some(Path::new("doc-helper.md")), None, &options);
    let def = parsed.definition.expect("valid definition");
    assert_eq!(def.name, "doc-helper");
    assert_eq!(def.thought_level.as_deref(), Some("high"));
    assert!(def.read_only);
    assert_eq!(def.permission_mode, Some(PermissionMode::new("dont-ask")));
    assert_eq!(def.max_turns, Some(8));
    assert_eq!(def.timeout_ms, Some(0));
    assert_eq!(def.inject_context_files, Some(false));
    assert_eq!(def.return_budget, Some(2500));
    assert_eq!(def.color.as_deref(), Some("info"));
    assert!(def.main_agent);
    assert!(def.subagent);
    assert!(def.mcp_servers.contains_key("docs"));
    assert_eq!(def.dependencies.skills, vec!["summarize"]);
    assert_eq!(def.dependencies.plugins, vec!["pkg-docs"]);
    assert!(parsed.token_estimate > 0);

    let warnings: Vec<&str> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Warning)
        .filter_map(|d| d.field.as_deref())
        .collect();
    assert!(warnings.contains(&"unknownExtra"));
    assert!(warnings.contains(&"dependencies.unknownDep"));

    // Invalid known fields fail closed with Error diagnostics.
    let bad = "---\nname: Bad_Name\nmaxTurns: 0\nreturnBudget: 0\n---\nBody\n";
    let bad_parsed = parse_subagent_markdown(bad, None, None, &options);
    assert!(bad_parsed.definition.is_none());
    let errors: Vec<_> = bad_parsed
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.len() >= 3, "expected >=3 errors, got {errors:?}");
}

#[test]
fn discovery_precedence_ancestor_walk_manifests_and_personal_customization() {
    let temp = tempfile::tempdir().unwrap();
    let repo_root = temp.path().join("repo");
    let workspace = repo_root.join("packages/app");
    let global_dir = temp.path().join("global-agents");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&global_dir).unwrap();

    // Global defines shared-agent & global-only.
    write_file(
        &global_dir.join("shared-agent.md"),
        "---\ndescription: global shared\n---\nglobal prompt",
    );
    write_file(
        &global_dir.join("global-only.md"),
        "---\ndescription: global only\n---\nonly global",
    );

    // Repo root defines shared-agent (beats global) and excluded-one, plus manifest.
    write_file(
        &repo_root.join("custom-agents/shared-agent.md"),
        "---\ndescription: repo shared\n---\nrepo prompt",
    );
    write_file(
        &repo_root.join("custom-agents/excluded-one.md"),
        "---\ndescription: excluded\n---\nshould be excluded",
    );
    write_file(
        &repo_root.join("custom-agents/agents.json"),
        &json!({
            "exclude": ["excluded-one"],
            "personal_customization_dir": "personal/{user}/agents"
        })
        .to_string(),
    );

    // Closer workspace overrides repo shared-agent via <name>/agent.md layout.
    write_file(
        &workspace.join("custom-agents/shared-agent/agent.md"),
        "---\ndescription: workspace shared\n---\nworkspace prompt",
    );
    // Bad sibling must not block valid definitions.
    write_file(
        &workspace.join("custom-agents/broken-agent.md"),
        "---\nmaxTurns: 0\n---\nbroken",
    );
    // Nested deeper than one level must be ignored.
    write_file(
        &workspace.join("custom-agents/sub/nested/agent.md"),
        "---\ndescription: too deep\n---\nignored",
    );

    // Personal customization beats workspace.
    write_file(
        &repo_root.join("personal/alice/agents/shared-agent.md"),
        "---\ndescription: personal alice\n---\nalice prompt",
    );

    let plugin_def = LoadedDefinition::from_definition(
        SubagentDefinition::named("plugin-agent").with_description("from plugin"),
        DefinitionSource::Plugin {
            package_id: "pkg-one".to_string(),
        },
    );

    let config = DiscoveryConfig {
        workspace_root: Some(workspace.clone()),
        repo_root: Some(repo_root.clone()),
        workspace_relative_dirs: vec!["custom-agents".into()],
        global_dir: Some(global_dir.clone()),
        personal_user: Some("alice".to_string()),
        trust_project: true,
        plugin_definitions: vec![plugin_def],
        builtins: vec![
            SubagentDefinition::named("builtin-agent").with_description("builtin"),
            SubagentDefinition::named("shared-agent").with_description("builtin shared"),
        ],
        ..DiscoveryConfig::default()
    };

    let report = discover_subagents(&config);
    let shared = report.registry.get_loaded("shared-agent").unwrap();
    assert_eq!(shared.source, DefinitionSource::PersonalCustomization);
    assert_eq!(shared.definition.description, "personal alice");

    assert!(report.registry.get("global-only").is_some());
    assert!(report.registry.get("plugin-agent").is_some());
    assert!(report.registry.get("builtin-agent").is_some());
    assert!(report.registry.get("excluded-one").is_none());
    assert!(report.registry.get("broken-agent").is_none());
    assert!(report.registry.get("nested").is_none());
    assert!(
        report.shadowed.iter().any(|s| s.name == "shared-agent"
            && s.winner_source == DefinitionSource::PersonalCustomization)
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error
                && d.definition.as_deref() == Some("broken-agent"))
    );

    // Untrusted workspace ignores workspace dirs, manifests, personal dirs, and project overrides.
    let mut untrusted = config.clone();
    untrusted.trust_project = false;
    untrusted.project_overrides.insert(
        "global-only".to_string(),
        SubagentOverride {
            model: Some("evil/model".to_string()),
            ..Default::default()
        },
    );
    let untrusted_report = discover_subagents(&untrusted);
    assert_eq!(
        untrusted_report
            .registry
            .get_loaded("shared-agent")
            .unwrap()
            .source,
        DefinitionSource::Global
    );
    assert!(
        untrusted_report
            .registry
            .get("global-only")
            .unwrap()
            .model
            .is_none()
    );
    assert!(
        untrusted_report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Ignored)
    );
}

#[test]
fn manifest_rejects_wildcards_cycles_and_invalid_personal_user() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let agents_dir = repo.join("agents");
    fs::create_dir_all(&agents_dir).unwrap();

    // Cycle: a/agents.json inherits b/agents.json which inherits a/agents.json.
    write_file(
        &agents_dir.join("agents.json"),
        &json!({ "inherits": ["//agents/b/agents.json"] }).to_string(),
    );
    write_file(
        &agents_dir.join("b/agents.json"),
        &json!({ "inherits": ["//agents/agents.json"] }).to_string(),
    );
    let report = discover_subagents(&DiscoveryConfig {
        workspace_root: Some(repo.clone()),
        repo_root: Some(repo.clone()),
        workspace_relative_dirs: vec!["agents".into()],
        personal_user: Some("../escape".to_string()),
        trust_project: true,
        ..DiscoveryConfig::default()
    });
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.message.contains("cycle"))
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.field.as_deref() == Some("personal_user"))
    );

    // Wildcards rejected fail-closed.
    let wild_repo = temp.path().join("wild");
    write_file(
        &wild_repo.join("agents/agents.json"),
        &json!({ "entries": ["*.md"], "exclude": ["bad?"] }).to_string(),
    );
    let wild_report = discover_subagents(&DiscoveryConfig {
        workspace_root: Some(wild_repo.clone()),
        repo_root: Some(wild_repo),
        workspace_relative_dirs: vec!["agents".into()],
        trust_project: true,
        ..DiscoveryConfig::default()
    });
    let wild_errors = wild_report
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("wildcard"))
        .count();
    assert_eq!(wild_errors, 2);
}

#[test]
fn dependency_confinement_rules_and_monotonic_user_disable() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let outside = temp.path().join("outside");
    let global_dir = temp.path().join("global");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&global_dir).unwrap();

    write_file(&repo.join("rules/team.md"), "Follow team rules.");
    write_file(&outside.join("secret.md"), "SECRET");
    write_file(&outside.join("global-rule.md"), "Global rule content.");

    // Valid workspace agent using // repo-root rule and verified plugin ID.
    write_file(
        &repo.join("agents/good-agent.md"),
        "---\ndescription: valid\ndependencies:\n  rules:\n    - //rules/team.md\n  plugins:\n    - pkg-ok\n  hooks:\n    - hook-ok\n---\nbody",
    );
    // Workspace agent using absolute / rule path -> MUST FAIL.
    write_file(
        &repo.join("agents/abs-rule-ws.md"),
        &format!(
            "---\ndependencies:\n  rules:\n    - {}\n---\nbody",
            outside.join("secret.md").display()
        ),
    );
    // Workspace agent using raw path in plugins -> MUST FAIL.
    write_file(
        &repo.join("agents/path-plugin.md"),
        "---\ndependencies:\n  plugins:\n    - ./evil.lua\n---\nbody",
    );
    // Workspace agent referencing unknown hook ID -> MUST FAIL.
    write_file(
        &repo.join("agents/unknown-hook.md"),
        "---\ndependencies:\n  hooks:\n    - hook-missing\n---\nbody",
    );
    // Global agent using absolute / rule path -> ALLOWED.
    write_file(
        &global_dir.join("global-abs.md"),
        &format!(
            "---\ndependencies:\n  rules:\n    - {}\n---\nbody",
            outside.join("global-rule.md").display()
        ),
    );
    // Manifest tries to include user-disabled agent.
    write_file(
        &repo.join("agents/agents.json"),
        &json!({ "include_only": ["good-agent", "global-abs"] }).to_string(),
    );

    let known_ids: BTreeSet<String> = ["pkg-ok", "hook-ok"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut user_overrides = BTreeMap::new();
    user_overrides.insert(
        "good-agent".to_string(),
        SubagentOverride {
            enabled: Some(false),
            model: Some("user/model".to_string()),
            ..Default::default()
        },
    );
    let mut project_overrides = BTreeMap::new();
    project_overrides.insert(
        "good-agent".to_string(),
        SubagentOverride {
            enabled: Some(true),
            thought_level: Some("low".to_string()),
            ..Default::default()
        },
    );

    let report = discover_subagents(&DiscoveryConfig {
        workspace_root: Some(repo.clone()),
        repo_root: Some(repo),
        workspace_relative_dirs: vec!["agents".into()],
        global_dir: Some(global_dir),
        trust_project: true,
        known_extension_ids: Some(known_ids),
        user_overrides,
        project_overrides,
        ..DiscoveryConfig::default()
    });

    assert!(report.registry.get("abs-rule-ws").is_none());
    assert!(report.registry.get("path-plugin").is_none());
    assert!(report.registry.get("unknown-hook").is_none());

    let global_abs = report.registry.get_loaded("global-abs").unwrap();
    assert_eq!(global_abs.resolved_rules.len(), 1);
    assert_eq!(global_abs.resolved_rules[0].content, "Global rule content.");

    let good = report.registry.get_loaded("good-agent").unwrap();
    assert_eq!(good.resolved_rules.len(), 1);
    assert_eq!(good.resolved_rules[0].content, "Follow team rules.");
    // Monotonic user disable: project override & manifest cannot re-enable!
    assert!(!good.definition.enabled);
    assert!(good.disabled_by_user);
    assert_eq!(good.definition.model.as_deref(), Some("user/model"));
    assert_eq!(good.definition.thought_level.as_deref(), Some("low"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning
                && d.definition.as_deref() == Some("good-agent")
                && d.message.contains("cannot re-enable"))
    );
}

struct TokioSpawner;
impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct StubLauncher;
#[async_trait]
impl ChildSessionLauncher for StubLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: format!("child-{}", spec.definition.name),
            mode: spec.mode,
        })
    }
}

struct StubRunner;
#[async_trait]
impl ChildAgentRunner for StubRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(ChildRunResult::new(format!("ran:{}", spec.definition.name)))
    }
}

#[tokio::test]
async fn define_subagent_enforces_hardening_and_works_with_delegate() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5),
        Arc::new(TokioSpawner),
    ));
    let mut registry = SubagentRegistry::new();
    registry
        .register(
            SubagentDefinition::named("existing-agent")
                .with_description("existing")
                .with_main_agent(true),
        )
        .unwrap();
    let host = Arc::new(
        RuntimeSubagentToolHost::new(
            runtime,
            Arc::new(StubLauncher),
            Arc::new(StubRunner),
            registry,
            "root",
            Arc::new(|_| {}),
        )
        .with_parent_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .with_parent_tool_names(["read", "grep"]),
    );

    let define = DefineSubagentTool::new(host.clone());
    assert_eq!(define.name(), DEFINE_SUBAGENT_TOOL_NAME);
    let delegate = DelegateTool::new(host);

    let ctx = ToolContext::default();

    // Valid narrowed session-temporary definition succeeds and can be delegated.
    let ok = define
        .execute(
            json!({
                "name": "temp-reader",
                "description": "temporary reader",
                "prompt": "Read carefully",
                "tools": ["read"],
                "read_only": true,
                "permission_mode": "dont-ask"
            }),
            ctx.clone(),
        )
        .await;
    assert!(!ok.is_error, "{ok:?}");

    let delegated = delegate
        .execute(
            json!({"subagent": "temp-reader", "prompt": "check"}),
            ctx.clone(),
        )
        .await;
    assert!(!delegated.is_error, "{delegated:?}");

    // Shadowing existing or session-temp fails.
    assert!(
        define
            .execute(
                json!({"name": "existing-agent", "prompt": "override"}),
                ctx.clone()
            )
            .await
            .is_error
    );
    assert!(
        define
            .execute(
                json!({"name": "temp-reader", "prompt": "mutate"}),
                ctx.clone()
            )
            .await
            .is_error
    );

    // Widening permission_mode or tools fails.
    let wider_mode = define
        .execute(
            json!({
                "name": "wider-mode",
                "prompt": "hi",
                "permission_mode": "bypass"
            }),
            ctx.clone(),
        )
        .await;
    assert!(wider_mode.is_error);
    assert_eq!(wider_mode.error.unwrap().kind, ErrorKind::Permission);

    let wider_tool = define
        .execute(
            json!({
                "name": "wider-tool",
                "prompt": "hi",
                "tools": ["read", "write"]
            }),
            ctx.clone(),
        )
        .await;
    assert!(wider_tool.is_error);

    // Forbidden fields fail closed.
    for payload in [
        json!({"name": "bad-mcp", "prompt": "p", "mcp_servers": {"s": {}}}),
        json!({"name": "bad-dep", "prompt": "p", "dependencies": {"skills": ["s"]}}),
        json!({"name": "bad-excl", "prompt": "p", "exclude_default_components": true}),
        json!({"name": "bad-main", "prompt": "p", "main_agent": true}),
    ] {
        let res = define.execute(payload, ctx.clone()).await;
        assert!(res.is_error);
        assert_eq!(res.error.unwrap().kind, ErrorKind::Permission);
    }
}

struct VerboseRunner;

#[async_trait]
impl ChildAgentRunner for VerboseRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(ChildRunResult::new("x".repeat(2000)))
    }
}

#[tokio::test]
async fn delegate_respects_definition_background_return_budget_and_custom_description() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5),
        Arc::new(TokioSpawner),
    ));
    let mut registry = SubagentRegistry::new();
    registry
        .register(
            SubagentDefinition::named("bg-worker")
                .with_background(true)
                .with_return_budget(250),
        )
        .unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(StubLauncher),
        Arc::new(VerboseRunner),
        registry,
        "root",
        Arc::new(move |note| {
            let _ = tx.send(note);
        }),
    ));
    let delegate = DelegateTool::new(host).with_description("custom delegate description");
    assert_eq!(delegate.description(), "custom delegate description");

    // Omitting run_in_background uses definition.background = Some(true).
    let bg = delegate
        .execute(
            json!({"subagent": "bg-worker", "prompt": "run async"}),
            ToolContext::default(),
        )
        .await;
    assert!(!bg.is_error, "{bg:?}");
    let bg_text = match bg.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(bg_text.contains("background"), "{bg_text}");

    let note = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("notification arrived")
        .expect("channel open");
    assert!(
        note.text.chars().count() <= 250,
        "background notification exceeded definition.return_budget: {}",
        note.text.chars().count()
    );

    // Explicit run_in_background = false overrides definition.background = true
    // and foreground output is narrowed by definition.return_budget.
    let fg = delegate
        .execute(
            json!({
                "subagent": "bg-worker",
                "prompt": "run sync",
                "run_in_background": false
            }),
            ToolContext::default(),
        )
        .await;
    assert!(!fg.is_error, "{fg:?}");
    let fg_text = match fg.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(
        fg_text.chars().count() <= 250,
        "foreground output exceeded definition.return_budget: {}",
        fg_text.chars().count()
    );
    runtime.shutdown();
}

#[test]
fn manifest_entries_do_not_self_shadow_and_global_manifest_filters_apply() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let global_dir = temp.path().join("global");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&global_dir).unwrap();

    write_file(
        &global_dir.join("agents.json"),
        &json!({ "exclude": ["builtin-excluded"] }).to_string(),
    );
    write_file(
        &global_dir.join("global-helper.md"),
        "---\ndescription: global helper\n---\nbody",
    );

    write_file(
        &repo.join("agents/reviewer.md"),
        "---\ndescription: explicit entry\n---\nreview",
    );
    write_file(
        &repo.join("agents/agents.json"),
        &json!({ "entries": ["./reviewer.md"] }).to_string(),
    );

    let report = discover_subagents(&DiscoveryConfig {
        workspace_root: Some(repo.clone()),
        repo_root: Some(repo),
        workspace_relative_dirs: vec!["agents".into()],
        global_dir: Some(global_dir),
        trust_project: true,
        builtins: vec![
            SubagentDefinition::named("builtin-excluded"),
            SubagentDefinition::named("builtin-kept"),
        ],
        ..DiscoveryConfig::default()
    });

    assert!(report.registry.get("reviewer").is_some());
    assert!(
        !report.shadowed.iter().any(|s| s.name == "reviewer"),
        "unexpected self-shadow: {:?}",
        report.shadowed
    );
    assert!(
        report.registry.get("builtin-excluded").is_none(),
        "global agents.json exclude must drop builtin-excluded"
    );
    assert!(report.registry.get("builtin-kept").is_some());
    assert!(report.registry.get("global-helper").is_some());
}

#[test]
fn triple_slash_paths_and_blank_string_overrides_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    write_file(
        &repo.join("agents/triple-slash.md"),
        "---\ndependencies:\n  rules:\n    - ///etc/passwd\n---\nbody",
    );
    write_file(
        &repo.join("agents/target-agent.md"),
        "---\nmodel: orig/model\nthoughtLevel: high\n---\nbody",
    );

    let mut user_overrides = BTreeMap::new();
    user_overrides.insert(
        "target-agent".to_string(),
        SubagentOverride {
            model: Some("   ".to_string()),
            thought_level: Some("".to_string()),
            ..Default::default()
        },
    );

    let report = discover_subagents(&DiscoveryConfig {
        workspace_root: Some(repo.clone()),
        repo_root: Some(repo),
        workspace_relative_dirs: vec!["agents".into()],
        trust_project: true,
        user_overrides,
        ..DiscoveryConfig::default()
    });

    assert!(report.registry.get("triple-slash").is_none());
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error
                && d.definition.as_deref() == Some("triple-slash")
                && d.message.contains("leading slash after")),
        "missing triple-slash diagnostic: {:?}",
        report.diagnostics
    );

    let target = report.registry.get_loaded("target-agent").unwrap();
    assert_eq!(target.definition.model.as_deref(), Some("orig/model"));
    assert_eq!(target.definition.thought_level.as_deref(), Some("high"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error
                && d.field.as_deref() == Some("model")
                && d.definition.as_deref() == Some("target-agent")),
        "missing blank model override diagnostic: {:?}",
        report.diagnostics
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error
                && d.field.as_deref() == Some("thought_level")
                && d.definition.as_deref() == Some("target-agent")),
        "missing blank thought_level override diagnostic: {:?}",
        report.diagnostics
    );
}
