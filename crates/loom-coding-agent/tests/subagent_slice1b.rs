//! Integration tests for Slice 1b in `loom-coding-agent`:
//! Markdown+YAML discovery, built-ins (`general-purpose`, `research`, `self`),
//! `excludeDefaultComponents`, `injectAgentsMd` / `injectContextFiles`,
//! `thought_level` validation, MCP metadata / `readOnly` / `mcpServers` checks,
//! consolidated `loom-subagent` delegation tools, restart reconciliation on
//! resume, and `loom agents` CLI.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use loom_coding_agent::config::{
    Config, ModelOverride, detect_git_repo_root, discover_coding_subagents,
};
use loom_coding_agent::context_files::ContextPromptHook;
use loom_coding_agent::frontend::agents_cli::run_agents_with_paths;
use loom_coding_agent::host::{CodingHostOptions, CodingHostSession};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Hook, Message, ModelEvent, PromptSection,
    Role, StopReason, Tool, Usage,
};
use loom_mcp::{McpClient, McpTool, McpToolAdapter, McpToolAnnotations, Transport};
use loom_session::{EntryKind, SessionStore};
use loom_subagent::{DiagnosticSeverity, SubagentDefinition};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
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
            reasoning: Some(false),
            ..Default::default()
        },
    );
    config.models.insert(
        "reason-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            reasoning: Some(true),
            max_output_tokens: Some(16_000),
            ..Default::default()
        },
    );
    config
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_calls(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
    let content = calls
        .into_iter()
        .map(|(id, name, arguments)| ContentBlock::tool_call(id, name, arguments))
        .collect();
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content,
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage::default()),
    })]
}

fn tool_results_text(session: &CodingSession, tool_name: &str) -> Vec<(String, bool)> {
    session
        .project()
        .unwrap()
        .iter()
        .filter(|m| m.role == Role::Tool)
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                is_error,
                ..
            } if name == tool_name => {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((text, *is_error))
            }
            _ => None,
        })
        .collect()
}

struct DummyTransport;

#[async_trait]
impl Transport for DummyTransport {
    async fn request(&self, method: &str, _params: Value) -> Result<Value, loom_core::LoomError> {
        if method == "initialize" {
            return Ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "serverInfo": { "name": "dummy", "version": "0.1.0" }
            }));
        }
        Ok(json!({}))
    }

    async fn notify(
        &self,
        _method: &str,
        _params: Option<Value>,
    ) -> Result<(), loom_core::LoomError> {
        Ok(())
    }

    async fn close(&self) {}
}

async fn dummy_mcp_client() -> Arc<McpClient> {
    Arc::new(
        McpClient::from_transport(Arc::new(DummyTransport))
            .await
            .unwrap(),
    )
}

#[test]
fn discovery_walks_to_git_root_aliases_inject_agents_md_and_enforces_trust_and_monotonic_user_disable()
 {
    let dir = tempdir().unwrap();
    let outside = dir.path();
    let repo = outside.join("repo");
    let nested = repo.join("packages/app");
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&nested).unwrap();

    // Outside `.git`: must NOT be discovered.
    write(
        &outside.join(".agents/agents/outside-agent.md"),
        "---\nname: outside-agent\ndescription: outside\n---\nOutside body.\n",
    );
    // At repo root: discovered.
    write(
        &repo.join(".agents/agents/helper.md"),
        "---\nname: helper\ndescription: repo helper\ninjectAgentsMd: false\n---\nRepo body.\n",
    );
    // Nested closer ancestor shadows repo root and uses <name>/agent.md + rules.
    write(
        &nested.join(".agents/agents/helper/agent.md"),
        "---\nname: helper\ndescription: nested helper\ninjectAgentsMd: false\ndependencies:\n  rules:\n    - rule.txt\n---\nNested body.\n",
    );
    write(
        &nested.join(".agents/agents/helper/rule.txt"),
        "Always cite file paths.",
    );
    // Global agent.
    write(
        &config_dir.join("agents/global-agent.md"),
        "---\nname: global-agent\ndescription: global\n---\nGlobal body.\n",
    );
    // Manifest excluding research and trying to re-enable user-disabled agent.
    write(
        &repo.join(".agents/agents/agents.json"),
        r#"{"exclude": ["research"], "include_only": ["helper", "global-agent", "general-purpose", "self", "blocked-agent"]}"#,
    );
    write(
        &repo.join(".agents/agents/blocked-agent.md"),
        "---\nname: blocked-agent\ndescription: blocked\n---\nBlocked.\n",
    );

    assert_eq!(
        detect_git_repo_root(&nested).unwrap(),
        std::fs::canonicalize(&repo).unwrap()
    );

    let user_toml = config_dir.join("config.toml");
    let project_toml = Config::project_config_path(&nested);
    write(
        &user_toml,
        "trust_project = false\n[subagents.blocked-agent]\nenabled = false\n",
    );
    write(&project_toml, "[subagents.blocked-agent]\nenabled = true\n");

    // Untrusted: workspace agents and project overrides are ignored.
    let untrusted = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    let catalog = loom_coding_agent::config::build_catalog(&untrusted);
    let report = discover_coding_subagents(
        &nested,
        Some(&config_dir),
        &untrusted,
        &catalog,
        "openai",
        &[],
    )
    .unwrap();
    assert!(report.registry.get("outside-agent").is_none());
    assert!(report.registry.get("helper").is_none());
    assert!(report.registry.get("global-agent").is_some());
    assert!(report.registry.get("default").is_none());
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Ignored)
    );

    // Trusted: repo-root walk finds helper, closer shadows farther, rule loaded,
    // injectAgentsMd alias honored, user disable stays monotonic.
    write(
        &user_toml,
        "trust_project = true\n[subagents.blocked-agent]\nenabled = false\n",
    );
    let trusted = Config::load_paths(Some(&project_toml), Some(&user_toml)).unwrap();
    let report = discover_coding_subagents(
        &nested,
        Some(&config_dir),
        &trusted,
        &catalog,
        "openai",
        &[],
    )
    .unwrap();
    assert!(report.registry.get("outside-agent").is_none());
    assert!(report.registry.get("research").is_none());
    let helper = report.registry.get_loaded("helper").expect("helper found");
    assert_eq!(helper.definition.description, "nested helper");
    assert_eq!(helper.definition.inject_context_files, Some(false));
    assert_eq!(helper.resolved_rules.len(), 1);
    assert!(helper.resolved_rules[0].content.contains("cite file paths"));
    assert!(report.shadowed.iter().any(|s| s.name == "helper"));

    let blocked = report
        .registry
        .get_loaded("blocked-agent")
        .expect("blocked-agent loaded");
    assert!(!blocked.definition.enabled);
    assert!(blocked.disabled_by_user);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning
                && d.definition.as_deref() == Some("blocked-agent"))
    );
}

#[tokio::test]
async fn builtins_exclude_default_components_context_files_rules_and_self_cloning() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    write(&workspace.join("AGENTS.md"), "AGENTS_FILE_MARKER");
    write(
        &workspace.join(".agents/agents/bare-agent.md"),
        "---\nname: bare-agent\ndescription: minimal\nexcludeDefaultComponents: true\ninjectContextFiles: false\ntools:\n  - read\ndependencies:\n  rules:\n    - rule.txt\n---\nONLY_BARE_BODY\n",
    );
    write(
        &workspace.join(".agents/agents/bare-agent/rule.txt"),
        "RULE_FRAGMENT_MARKER",
    );
    // Actually keep rule.txt right beside bare-agent.md for relative lookup.
    write(
        &workspace.join(".agents/agents/rule.txt"),
        "RULE_FRAGMENT_MARKER",
    );

    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: parent calls research, bare-agent, and self.
        assistant_calls(vec![
            (
                "c_research",
                "delegate",
                json!({"subagent": "research", "prompt": "inspect"}),
            ),
            (
                "c_bare",
                "delegate",
                json!({"subagent": "bare-agent", "prompt": "minimal run"}),
            ),
            (
                "c_self",
                "delegate",
                json!({"subagent": "self", "prompt": "clone run"}),
            ),
        ]),
        assistant_text("research done"),
        assistant_text("bare done"),
        assistant_text("self done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        session
            .run_turn("go", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 5, "parent + 3 children + parent final");
    let parent_sys = reqs[0].system.as_deref().unwrap_or_default();
    assert!(parent_sys.contains("AGENTS_FILE_MARKER"));

    // research: read-only + inject_context_files = false.
    let research_req = &reqs[1];
    let research_sys = research_req.system.as_deref().unwrap_or_default();
    assert!(
        !research_sys.contains("AGENTS_FILE_MARKER"),
        "research must skip AGENTS.md: {research_sys}"
    );
    let research_tools: Vec<&str> = research_req.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(!research_tools.contains(&"write"), "{research_tools:?}");
    assert!(!research_tools.contains(&"edit"), "{research_tools:?}");
    assert!(!research_tools.contains(&"bash"), "{research_tools:?}");
    assert!(research_tools.contains(&"read"), "{research_tools:?}");

    // bare-agent: excludeDefaultComponents omits role/guidelines/workspace/tool_search
    // and keeps ONLY_BARE_BODY + RULE_FRAGMENT_MARKER.
    let bare_req = &reqs[2];
    let bare_sys = bare_req.system.as_deref().unwrap_or_default();
    assert!(bare_sys.contains("ONLY_BARE_BODY"), "{bare_sys}");
    assert!(bare_sys.contains("RULE_FRAGMENT_MARKER"), "{bare_sys}");
    assert!(!bare_sys.contains("You are loom"), "{bare_sys}");
    assert!(!bare_sys.contains("# Guidelines"), "{bare_sys}");
    assert!(!bare_sys.contains("# Workspace"), "{bare_sys}");
    assert!(!bare_sys.contains("AGENTS_FILE_MARKER"), "{bare_sys}");
    let bare_tools: Vec<&str> = bare_req.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(!bare_tools.contains(&"tool_search"), "{bare_tools:?}");
    assert!(bare_tools.contains(&"read"), "{bare_tools:?}");

    // ContextPromptHook itself must NOT re-insert role/guidelines when exclude_default_components=true.
    let hook = ContextPromptHook::new(&workspace, dir.path())
        .with_trust_project(true)
        .with_inject_context_files(false)
        .with_exclude_default_components(true);
    let mut sections = vec![PromptSection::new("subagent_definition", "Body", "ONLY")];
    hook.on_system_prompt(&loom_core::ReadonlyContext::default(), &mut sections)
        .await
        .unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].id, "subagent_definition");

    // self: clones parent prompt and excludes Main-scoped / interactive tools.
    let self_req = &reqs[3];
    let self_sys = self_req.system.as_deref().unwrap_or_default();
    assert!(self_sys.contains("AGENTS_FILE_MARKER"), "{self_sys}");
    assert!(self_sys.contains("You are loom"), "{self_sys}");
    let self_tools: Vec<&str> = self_req.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(!self_tools.contains(&"ask_user"), "{self_tools:?}");
    assert!(self_tools.contains(&"write"), "{self_tools:?}");
}

#[tokio::test]
async fn thought_level_validates_against_target_model_and_mcp_metadata_and_validation() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut config = test_config();
    config.trust_project = true;
    // Definition requesting thought_level on non-reasoning model fails closed.
    write(
        &workspace.join(".agents/agents/bad-think.md"),
        "---\nname: bad-think\ndescription: bad\nmodel: test-model\nthoughtLevel: high\n---\nBody.\n",
    );
    // Definition requesting valid thought_level on reasoning model succeeds.
    write(
        &workspace.join(".agents/agents/good-think.md"),
        "---\nname: good-think\ndescription: good\nmodel: reason-model\nthoughtLevel: medium\n---\nBody.\n",
    );
    // Project definition declaring credential header in mcpServers fails closed.
    write(
        &workspace.join(".agents/agents/cred-mcp.md"),
        "---\nname: cred-mcp\ndescription: bad mcp\nmcpServers:\n  ext:\n    url: https://example.com/mcp\n    headers:\n      Authorization: Bearer secret\n---\nBody.\n",
    );
    // Project definition referencing missing parent MCP server fails closed.
    write(
        &workspace.join(".agents/agents/miss-mcp.md"),
        "---\nname: miss-mcp\ndescription: missing mcp\nmcpServers:\n  nonexistent: true\n---\nBody.\n",
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![
            (
                "c_bad",
                "delegate",
                json!({"subagent": "bad-think", "prompt": "x"}),
            ),
            (
                "c_cred",
                "delegate",
                json!({"subagent": "cred-mcp", "prompt": "x"}),
            ),
            (
                "c_miss",
                "delegate",
                json!({"subagent": "miss-mcp", "prompt": "x"}),
            ),
            (
                "c_good",
                "delegate",
                json!({"subagent": "good-think", "prompt": "ok"}),
            ),
        ]),
        assistant_text("thought ok"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        session
            .run_turn("check", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let results = tool_results_text(&session, "delegate");
    assert_eq!(results.len(), 4);
    assert!(
        results[0].1 && results[0].0.contains("does not support reasoning"),
        "{:?}",
        results[0]
    );
    assert!(
        results[1].1 && results[1].0.contains("credential header"),
        "{:?}",
        results[1]
    );
    assert!(
        results[2].1 && results[2].0.contains("missing MCP server"),
        "{:?}",
        results[2]
    );
    assert!(
        !results[3].1 && results[3].0.contains("thought ok"),
        "{:?}",
        results[3]
    );

    // Verify thought_level was propagated to the good-think model request.
    assert!(
        provider.requests()[1]
            .params
            .thinking
            .as_ref()
            .is_some_and(|t| t.enabled),
        "expected enabled thinking on good-think request"
    );

    // Verify McpToolAdapter metadata resolver works through TimeoutTool and
    // read_only excludes untrusted MCP tools even with readOnlyHint=true.
    let client = dummy_mcp_client().await;
    let untrusted_ro = Arc::new(crate::tools_wrap(Arc::new(
        McpToolAdapter::new(
            client.clone(),
            McpTool {
                name: "fetch.data".to_string(),
                description: None,
                input_schema: json!({"type": "object"}),
                annotations: Some(McpToolAnnotations {
                    read_only_hint: Some(true),
                    destructive_hint: None,
                    idempotent_hint: None,
                    open_world_hint: None,
                }),
            },
        )
        .with_server_name("alpha")
        .with_exposed_name("sanitized_hashed_name")
        .with_trust_annotations(false),
    )));
    let trusted_ro = Arc::new(
        McpToolAdapter::new(
            client,
            McpTool {
                name: "read.item".to_string(),
                description: None,
                input_schema: json!({"type": "object"}),
                annotations: Some(McpToolAnnotations {
                    read_only_hint: Some(true),
                    destructive_hint: None,
                    idempotent_hint: None,
                    open_world_hint: None,
                }),
            },
        )
        .with_server_name("beta")
        .with_exposed_name("beta_hashed")
        .with_trust_annotations(true),
    );
    let resolver = |tool: &dyn Tool| {
        let adapter = tool.as_any()?.downcast_ref::<McpToolAdapter>()?;
        Some(loom_subagent::McpToolMetadata::new(
            adapter.server_name()?,
            adapter.remote_name(),
            adapter.annotations_trusted(),
        ))
    };
    let ro_def = SubagentDefinition::named("reader")
        .with_read_only(true)
        .with_tools(vec![
            "mcp__alpha__fetch.data".to_string(),
            "mcp__beta__read.item".to_string(),
        ]);
    let filtered = loom_subagent::apply_tool_filter_with_options(
        vec![untrusted_ro, trusted_ro],
        &ro_def,
        1,
        10,
        &[],
        &[],
        Some(&resolver),
    );
    let names: Vec<&str> = filtered.iter().map(|t| t.name()).collect();
    assert_eq!(names, vec!["beta_hashed"]);
}

fn tools_wrap(inner: Arc<dyn Tool>) -> loom_coding_agent::tools::TimeoutTool {
    loom_coding_agent::tools::TimeoutTool::new(inner, None)
}

#[tokio::test]
async fn define_subagent_and_list_subagents_and_resume_reconciliation() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut config = test_config();
    config.subagent.budget = Some(loom_subagent::SubagentBudgetSettings {
        enabled: Some(true),
        enforce_limit: Some(true),
        limit_tokens: Some(1_000),
        ..Default::default()
    });

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![
            (
                "c_def_shadow",
                "define_subagent",
                json!({"name": "research", "prompt": "nope"}),
            ),
            (
                "c_def_mcp",
                "define_subagent",
                json!({"name": "temp-mcp", "prompt": "nope", "mcpServers": {"s": {"url": "https://example.com"}}}),
            ),
            (
                "c_def_ok",
                "define_subagent",
                json!({"name": "temp-helper", "prompt": "TEMP_BODY", "tools": ["read"]}),
            ),
            ("c_list", "list_subagents", json!({})),
        ]),
        assistant_text("ok"),
    ]));
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let root = store.create().unwrap();
    // Seed an orphan running child and committed usage.
    store
        .append(
            &root.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({
                    "record": "status",
                    "child_session_id": "orphan-child-1",
                    "status": "running",
                }),
            },
        )
        .unwrap();
    store
        .append(
            &root.id,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 150,
                    output_tokens: 50,
                    ..Default::default()
                },
                model: Some("test-model".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        )
        .unwrap();

    let catalog = loom_coding_agent::config::build_catalog(&config);
    let resolved = loom_coding_agent::config::resolve_model(&config, &catalog).unwrap();
    let options = CodingHostOptions::from_session(
        SessionOptions::new()
            .with_session_store(Arc::clone(&store))
            .with_blob_store(blobs)
            .with_config_dir(dir.path().join("cfg")),
    );
    let mut host_session = CodingHostSession::resume_with_resolved_and_options(
        &workspace,
        config,
        loom_coding_agent::host::ResumeSpec::explicit_model(&root.id),
        resolved,
        Some(provider),
        options,
    )
    .unwrap();

    // Orphan child must be reconciled to interrupted on resume.
    let reloaded = store.load(&root.id).unwrap();
    let latest_status = reloaded
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(ns),
                data,
            } if ns == "subagent"
                && data.get("child_session_id").and_then(Value::as_str)
                    == Some("orphan-child-1") =>
            {
                data.get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }
            _ => None,
        });
    assert_eq!(latest_status.as_deref(), Some("interrupted"));

    // Rollout budget must be reconstructed from committed usage (150 + 50 = 200).
    let budget = host_session.state().budget().expect("budget reconstructed");
    assert!((budget.used_weighted_tokens() - 200.0).abs() < f64::EPSILON);

    // Run turn exercising define_subagent and list_subagents.
    assert_eq!(
        host_session
            .run_turn("tools", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let projected = host_session
        .session()
        .load_session()
        .unwrap()
        .project()
        .unwrap();
    let mut def_results = Vec::new();
    let mut list_results = Vec::new();
    for msg in projected.iter().filter(|m| m.role == Role::Tool) {
        for block in &msg.content {
            if let ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                is_error,
                ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if name == "define_subagent" {
                    def_results.push((text, *is_error));
                } else if name == "list_subagents" {
                    list_results.push((text, *is_error));
                }
            }
        }
    }
    assert_eq!(def_results.len(), 3);
    assert!(def_results[0].1 && def_results[0].0.contains("shadow"));
    assert!(def_results[1].1 && def_results[1].0.contains("mcp_servers"));
    assert!(!def_results[2].1 && def_results[2].0.contains("temp-helper"));
    assert_eq!(list_results.len(), 1);
    assert!(!list_results[0].1);
}

#[test]
fn agents_cli_list_show_validate_enable_disable_and_scopes() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();

    write(&cfg_dir.join("config.toml"), "trust_project = false\n");
    write(
        &workspace.join(".agents/agents/custom-one.md"),
        "---\nname: custom-one\ndescription: demo agent\n---\nDemo body.\n",
    );

    let list = run_agents_with_paths(&["list".into()], &workspace, &cfg_dir).unwrap();
    assert!(list.contains("general-purpose"), "{list}");
    assert!(list.contains("research"), "{list}");
    assert!(list.contains("self"), "{list}");

    let show =
        run_agents_with_paths(&["show".into(), "research".into()], &workspace, &cfg_dir).unwrap();
    assert!(show.contains("read_only: true"), "{show}");
    assert!(show.contains("inject_context_files: false"), "{show}");

    // Project scope rejected when untrusted.
    let err = run_agents_with_paths(
        &[
            "disable".into(),
            "research".into(),
            "--scope".into(),
            "project".into(),
        ],
        &workspace,
        &cfg_dir,
    )
    .unwrap_err();
    match err {
        loom_coding_agent::frontend::agents_cli::AgentsCliError::Failed(msg) => {
            assert!(msg.contains("trust_project"), "{msg}");
        }
        _ => panic!("expected Failed error"),
    }

    // User disable succeeds and blocks project enable even once trusted.
    run_agents_with_paths(
        &[
            "disable".into(),
            "research".into(),
            "--scope".into(),
            "user".into(),
        ],
        &workspace,
        &cfg_dir,
    )
    .unwrap();
    let mut user_text = std::fs::read_to_string(cfg_dir.join("config.toml")).unwrap();
    user_text = user_text.replace("trust_project = false", "trust_project = true");
    std::fs::write(cfg_dir.join("config.toml"), user_text).unwrap();

    let err = run_agents_with_paths(
        &[
            "enable".into(),
            "research".into(),
            "--scope".into(),
            "project".into(),
        ],
        &workspace,
        &cfg_dir,
    )
    .unwrap_err();
    match err {
        loom_coding_agent::frontend::agents_cli::AgentsCliError::Failed(msg) => {
            assert!(msg.contains("disabled at the user layer"), "{msg}");
        }
        _ => panic!("expected Failed error"),
    }

    // Project disable works when trusted.
    run_agents_with_paths(
        &[
            "disable".into(),
            "custom-one".into(),
            "--scope".into(),
            "project".into(),
        ],
        &workspace,
        &cfg_dir,
    )
    .unwrap();
    let project_cfg = std::fs::read_to_string(Config::project_config_path(&workspace)).unwrap();
    assert!(project_cfg.contains("custom-one"), "{project_cfg}");

    // Validate fails when a definition has an Error diagnostic.
    write(
        &workspace.join(".agents/agents/broken.md"),
        "---\nname: broken\nmaxTurns: 0\n---\nBroken.\n",
    );
    assert!(run_agents_with_paths(&["validate".into()], &workspace, &cfg_dir).is_err());
}
