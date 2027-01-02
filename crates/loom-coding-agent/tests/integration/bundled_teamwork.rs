use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_collab::{
    MemoryBoardStore, MemoryMilestoneIndex, MilestoneArtifactStore, SharedBoardService,
};
use loom_core::{
    CancellationToken, ContentBlock, ExecutionMode, ResultCompactability, ToolAnnotations,
    ToolCallPayload, ToolContext, ToolExposure, ToolGate, ToolSpec,
};
use loom_ext::abi::{
    ABI_API_VERSION, ARTIFACTS_READ, ARTIFACTS_WRITE, AbiExecutionScope, AbiManifest, BOARD_READ,
    BOARD_WRITE, COMMAND_REGISTER, EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HostCapabilities, HostServiceRouter, RuntimeAdapter, SESSION_HANDOFF,
    SESSION_READ, STATE_WRITE, SUBAGENT_CONTROL, SUBAGENT_REGISTER, TOOL_REGISTER, UI_REQUEST,
};
use loom_ext_host::{DefaultInputAdmissionService, ScopedServiceRouter};
use loom_packages::{LockedPackage, Lockfile, inspect_package_with_validator, package_tree_digest};
use loom_runtime::{
    RuntimeBoardService, RuntimeMilestoneArtifactsService, RuntimeSessionControlService,
    SessionHandoffCallback,
};
use loom_script::{LuaPackageValidator, LuaRuntimeAdapter};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

const TEAMWORK_MANIFEST: &str = include_str!("../../../../extensions/loom-teamwork/manifest.toml");
const TEAMWORK_SCHEMA: &str =
    include_str!("../../../../extensions/loom-teamwork/config.schema.json");
const TEAMWORK_MAIN_LUA: &str = include_str!("../../../../extensions/loom-teamwork/main.lua");

const TEAMWORK_AGENTS: &[(&str, &str, bool, Option<bool>, &str)] = &[
    (
        "teamwork-sentinel",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-sentinel.md"),
        true,
        None,
        "info",
    ),
    (
        "teamwork-orchestrator",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-orchestrator.md"),
        false,
        None,
        "accent",
    ),
    (
        "teamwork-explorer",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-explorer.md"),
        true,
        Some(false),
        "muted",
    ),
    (
        "teamwork-worker",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-worker.md"),
        false,
        None,
        "accent",
    ),
    (
        "teamwork-critic",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-critic.md"),
        true,
        Some(false),
        "warning",
    ),
    (
        "teamwork-challenger",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-challenger.md"),
        true,
        Some(false),
        "warning",
    ),
    (
        "teamwork-auditor",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-auditor.md"),
        true,
        Some(false),
        "success",
    ),
    (
        "teamwork-success-auditor",
        include_str!("../../../../extensions/loom-teamwork/agents/teamwork-success-auditor.md"),
        true,
        Some(false),
        "success",
    ),
];

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );
    config
}

fn session_with(workspace: &Path, config_dir: &Path, config: Config) -> CodingSession {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(config_dir);
    CodingSession::builder(workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap()
}

fn teamwork_dir(config_dir: &Path) -> PathBuf {
    config_dir
        .join("bundled")
        .join("loom-teamwork")
        .join("0.1.0")
}

fn teamwork_caps() -> BTreeSet<String> {
    [
        COMMAND_REGISTER,
        TOOL_REGISTER,
        HOOK_REGISTER,
        loom_ext::abi::TOOL_INTERCEPT,
        EVENT_SUBSCRIBE,
        STATE_WRITE,
        SUBAGENT_REGISTER,
        SUBAGENT_CONTROL,
        BOARD_READ,
        BOARD_WRITE,
        ARTIFACTS_READ,
        ARTIFACTS_WRITE,
        SESSION_READ,
        SESSION_HANDOFF,
        UI_REQUEST,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn teamwork_tool_ctx(call_id: &str) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: "teamwork".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(result: &loom_core::ToolResult) -> Value {
    let text = match result.content.first() {
        Some(ContentBlock::Text { text }) => text.as_str(),
        other => panic!("expected text block, got {other:?}"),
    };
    assert!(!result.is_error, "unexpected tool error: {text}");
    serde_json::from_str(text).unwrap_or_else(|err| panic!("invalid JSON `{text}`: {err}"))
}

fn err_of(result: &loom_core::ToolResult) -> String {
    assert!(result.is_error, "expected error result, got {result:?}");
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected error text block, got {other:?}"),
    }
}

fn tool_call_payload(
    tool_name: &str,
    arguments: Value,
    annotations: ToolAnnotations,
) -> ToolCallPayload {
    ToolCallPayload {
        call_id: format!("call-{tool_name}"),
        tool_name: tool_name.to_string(),
        arguments,
        origin: None,
        namespace: None,
        exposure: ToolExposure::Direct,
        annotations: annotations.clone(),
        read_only: false,
        spec: ToolSpec {
            name: tool_name.to_string(),
            description: "test tool".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: ExecutionMode::Sequential,
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations,
            result_compactability: ResultCompactability::Default,
        },
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn bundled_teamwork_materializes_validates_and_registers_surface() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config = test_config();
    config.extensions.insert(
        "loom-teamwork".to_string(),
        json!({
            "project_dir_template": ".loom/teamwork/{slug}",
            "integrity_mode": "development",
            "template": "default",
            "allow_worker_write_bash": false
        }),
    );

    let mut session = session_with(&workspace, &config_dir, config);
    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");

    let target = teamwork_dir(&config_dir);
    assert_eq!(
        fs::read_to_string(target.join("manifest.toml")).unwrap(),
        TEAMWORK_MANIFEST
    );
    assert_eq!(
        fs::read_to_string(target.join("config.schema.json")).unwrap(),
        TEAMWORK_SCHEMA
    );
    assert_eq!(
        fs::read_to_string(target.join("main.lua")).unwrap(),
        TEAMWORK_MAIN_LUA
    );
    for (name, expected_md, ..) in TEAMWORK_AGENTS {
        assert_eq!(
            fs::read_to_string(target.join("agents").join(format!("{name}.md"))).unwrap(),
            *expected_md,
            "mismatch for {name}.md"
        );
    }

    let inspection = inspect_package_with_validator(
        &target,
        &HostCapabilities::standard(),
        Some(&LuaPackageValidator::new()),
    )
    .expect("loom-teamwork passes package inspection and Lua validation");
    assert_eq!(inspection.name, "loom-teamwork");
    assert_eq!(inspection.version, "0.1.0");
    assert_eq!(inspection.subagents.len(), 8);
    assert_eq!(
        inspection.requires,
        vec![
            "command:register",
            "tool:register",
            "hook:register",
            "tool:intercept",
            "event:subscribe",
            "state:write",
            "subagent:register",
            "subagent:control",
            "board:read",
            "board:write",
            "artifacts:read",
            "artifacts:write",
            "session:read",
            "session:handoff",
            "ui:request",
        ]
    );

    let registry = session.subagent_host().registry();
    for (name, _, read_only, inject_ctx, color) in TEAMWORK_AGENTS {
        let def = registry
            .get(name)
            .unwrap_or_else(|| panic!("missing definition {name}"));
        assert_eq!(def.read_only, *read_only, "{name} read_only");
        assert_eq!(
            def.inject_context_files, *inject_ctx,
            "{name} inject_context_files"
        );
        assert_eq!(def.color.as_deref(), Some(*color), "{name} color");
    }

    let (_gen, infos) = session.extension_infos();
    assert!(infos.iter().any(|info| info.name == "loom-teamwork"));
    assert!(infos.iter().any(|info| info.name == "loom-swarm"));
    assert!(infos.iter().any(|info| info.name == "loom-boost"));
    assert!(infos.iter().any(|info| info.name == "loom-goal"));

    assert!(
        session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "teamwork")
    );
    assert!(session.tools().iter().any(|tool| tool.name() == "teamwork"));

    let cmd_out = session.run_command("teamwork", "status").await.unwrap();
    assert!(cmd_out.contains("not initialized"), "{cmd_out}");
    assert!(cmd_out.contains("tool-layer enforcement"), "{cmd_out}");
}

#[test]
fn bundled_teamwork_can_be_individually_disabled_without_affecting_other_bundled_packages() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config: Config = toml::from_str(
        r#"
model = "test-model"
provider = "openai"

[extensions.loom-teamwork]
enabled = false
"#,
    )
    .unwrap();
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );

    let mut session = session_with(&workspace, &config_dir, config);
    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");

    assert!(!teamwork_dir(&config_dir).exists());
    for active in ["loom-goal", "loom-boost", "loom-swarm"] {
        assert!(
            config_dir
                .join("bundled")
                .join(active)
                .join("0.1.0")
                .exists(),
            "{active} should remain materialized"
        );
    }

    let (_gen, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "loom-teamwork"));
    assert!(infos.iter().any(|info| info.name == "loom-goal"));
    assert!(infos.iter().any(|info| info.name == "loom-boost"));
    assert!(infos.iter().any(|info| info.name == "loom-swarm"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "teamwork")
    );
    assert!(!session.tools().iter().any(|tool| tool.name() == "teamwork"));

    let registry = session.subagent_host().registry();
    for (name, ..) in TEAMWORK_AGENTS {
        assert!(registry.get(name).is_none(), "{name} should be absent");
    }
    assert!(registry.get("swarm-worker").is_some());
    assert!(registry.get("boost-implementer").is_some());
}

#[tokio::test]
async fn installed_package_named_loom_teamwork_overrides_bundled_package() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let package = workspace
        .join(".loom")
        .join("packages")
        .join("loom-teamwork")
        .join("9.9.9");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    fs::write(
        package.join("manifest.toml"),
        "name = \"loom-teamwork\"\nversion = \"9.9.9\"\napi_version = \"1\"\nentry = \"main.lua\"\nrequires = [\"command:register\"]\n",
    )
    .unwrap();
    fs::write(
        package.join("main.lua"),
        r#"
loom.register_command({
  name = "teamwork",
  description = "Custom installed teamwork override",
  execute = function() return "teamwork-override-active" end,
})
"#,
    )
    .unwrap();
    let digest = package_tree_digest(&package).unwrap();
    let mut lockfile = Lockfile::default();
    lockfile.upsert(LockedPackage {
        name: "loom-teamwork".to_string(),
        version: "9.9.9".to_string(),
        source: "local:loom-teamwork".to_string(),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("loom-teamwork/9.9.9".to_string()),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile
        .save(&workspace.join(".loom").join("packages.lock"))
        .unwrap();

    let mut config = test_config();
    config.trust_project = true;
    let mut session = session_with(&workspace, &config_dir, config);
    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");
    assert!(!teamwork_dir(&config_dir).exists());
    let out = session.run_command("teamwork", "").await.unwrap();
    assert_eq!(out, "teamwork-override-active");
}

async fn load_teamwork_adapter(
    config: Value,
) -> (
    tempfile::TempDir,
    Arc<dyn loom_ext::abi::AdapterGeneration>,
    Arc<SharedBoardService>,
    Arc<MilestoneArtifactStore>,
    Arc<Mutex<Vec<Value>>>,
) {
    let dir = tempdir().unwrap();
    let ext_dir = dir.path().join("loom-teamwork");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("main.lua"), TEAMWORK_MAIN_LUA).unwrap();

    let board_service = Arc::new(SharedBoardService::new(Arc::new(MemoryBoardStore::new())));
    let blob_store = Arc::new(MemoryBlobStore::new());
    let milestone_store = Arc::new(MilestoneArtifactStore::new(
        blob_store,
        Arc::new(MemoryMilestoneIndex::new()),
    ));
    let handoff_calls = Arc::new(Mutex::new(Vec::new()));
    let captured = handoff_calls.clone();
    let handoff_cb: SessionHandoffCallback = Arc::new(move |_scope, params| {
        let captured = captured.clone();
        Box::pin(async move {
            captured.lock().unwrap().push(params);
            Ok(json!({ "new_session_id": "sess-successor-1" }))
        })
    });
    let control_service = Arc::new(
        RuntimeSessionControlService::new(Arc::new(DefaultInputAdmissionService::new()))
            .with_handoff_callback(handoff_cb),
    );

    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(RuntimeBoardService::new(board_service.clone())));
    router.register_service(Arc::new(RuntimeMilestoneArtifactsService::new(
        milestone_store.clone(),
    )));
    router.register_service(control_service);

    let caps = teamwork_caps();
    let mut grants = HashMap::new();
    grants.insert("loom-teamwork".to_string(), caps.clone());
    router.sync_generation(1, grants);

    let spec = ExtensionLoadSpec {
        id: "loom-teamwork".to_string(),
        origin: ExtensionOrigin::extension("loom-teamwork"),
        manifest: AbiManifest {
            id: "loom-teamwork".to_string(),
            name: "loom-teamwork".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some("main.lua".to_string()),
            description: None,
            requires: caps.iter().cloned().collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config,
        consented_capabilities: None,
    };

    let adapter = LuaRuntimeAdapter::new();
    let router_dyn: Arc<dyn HostServiceRouter> = router;
    let generation: Arc<dyn loom_ext::abi::AdapterGeneration> = Arc::from(
        adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps,
                router_dyn,
            ))
            .await
            .unwrap(),
    );
    assert!(
        generation.load_errors().is_empty(),
        "load errors: {:?}",
        generation.load_errors()
    );
    (
        dir,
        generation,
        board_service,
        milestone_store,
        handoff_calls,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_two_phase_ownership_milestones_handoff_and_templates() {
    let (_dir, generation, board_service, milestone_store, handoff_calls) =
        load_teamwork_adapter(json!({
            "project_dir_template": ".loom/teamwork/{slug}",
            "integrity_mode": "development",
            "template": "default",
            "allow_worker_write_bash": false,
        }))
        .await;

    let root_scope = AbiExecutionScope::root("sess-teamwork-1");
    let contributions = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(root_scope.clone()),
    );
    let teamwork_tool = contributions
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .expect("teamwork tool registered")
        .tool
        .clone();

    // Templates and integrity modes.
    let templates_out = text_of(
        &teamwork_tool
            .execute(json!({ "action": "templates" }), teamwork_tool_ctx("c-tpl"))
            .await,
    );
    for tpl in ["default", "doc-review", "math-proof", "large-team"] {
        assert!(templates_out["templates"][tpl].is_object(), "missing {tpl}");
    }
    for mode in ["development", "demo", "benchmark"] {
        assert!(
            templates_out["integrity_modes"][mode].is_object(),
            "missing {mode}"
        );
    }

    // Phase 1: init persists request artifact and blocks execution actions.
    let init_out = text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "init",
                    "slug": "alpha-refactor",
                    "request": "Refactor parser cleanly without changing wire format.",
                    "integrity_mode": "demo",
                    "template": "large-team",
                }),
                teamwork_tool_ctx("c-init"),
            )
            .await,
    );
    assert_eq!(init_out["phase"], "interview");
    assert_eq!(init_out["project_dir"], ".loom/teamwork/alpha-refactor");
    assert_eq!(init_out["integrity_mode"], "demo");
    assert_eq!(init_out["template"], "large-team");
    assert_eq!(init_out["board_id"], "teamwork-alpha-refactor");

    let req_artifact = milestone_store
        .get_latest("sess-teamwork-1", "request")
        .unwrap()
        .expect("request artifact persisted");
    assert_eq!(req_artifact.kind, "request");

    let blocked_assign = teamwork_tool
        .execute(
            json!({
                "action": "assign_files",
                "agent_id": "worker-a",
                "files": ["src/a.rs"],
            }),
            teamwork_tool_ctx("c-block-assign"),
        )
        .await;
    assert!(err_of(&blocked_assign).contains("approve_phase"));

    let blocked_milestone = teamwork_tool
        .execute(
            json!({
                "action": "milestone",
                "name": "m1-plan",
                "kind": "plan",
                "content": "Split parser into lexer and ast.",
            }),
            teamwork_tool_ctx("c-block-ms"),
        )
        .await;
    assert!(err_of(&blocked_milestone).contains("approve_phase"));

    let blocked_handoff = teamwork_tool
        .execute(
            json!({
                "action": "handoff",
                "summary": "Premature handoff",
            }),
            teamwork_tool_ctx("c-block-ho"),
        )
        .await;
    assert!(err_of(&blocked_handoff).contains("approve_phase"));

    // Approve Phase 1 -> Phase 2 execution.
    let approve_out = text_of(
        &teamwork_tool
            .execute(
                json!({ "action": "approve_phase", "approved_by": "user" }),
                teamwork_tool_ctx("c-approve"),
            )
            .await,
    );
    assert_eq!(approve_out["phase"], "execution");
    assert_eq!(approve_out["approved_by"], "user");

    // Assign disjoint files; reject normalized overlap.
    let assign_a = text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "assign_files",
                    "agent_id": "worker-a",
                    "files": ["src/a.rs", "src/a_tests.rs"],
                }),
                teamwork_tool_ctx("c-assign-a"),
            )
            .await,
    );
    assert_eq!(
        assign_a["scratch_dir"],
        ".loom/teamwork/alpha-refactor/scratch/worker-a"
    );

    let overlap_err = err_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "assign_files",
                    "agent_id": "worker-b",
                    "files": ["./src/a.rs"],
                }),
                teamwork_tool_ctx("c-assign-overlap"),
            )
            .await,
    );
    assert!(overlap_err.contains("worker-a"), "{overlap_err}");

    text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "assign_files",
                    "agent_id": "worker-b",
                    "files": ["src/b.rs"],
                }),
                teamwork_tool_ctx("c-assign-b"),
            )
            .await,
    );

    // before_tool_call enforcement for worker-a, worker-b, and bash.
    let mut worker_a_scope = AbiExecutionScope::root("sess-teamwork-1");
    worker_a_scope.agent_id = Some("worker-a".to_string());
    let hook_a = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            worker_a_scope,
        ))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .expect("before_tool_call hook registered")
        .hook
        .clone();

    let mut worker_b_scope = AbiExecutionScope::root("sess-teamwork-1");
    worker_b_scope.agent_id = Some("worker-b".to_string());
    let hook_b = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            worker_b_scope,
        ))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .expect("before_tool_call hook registered")
        .hook
        .clone();

    let file_edit = ToolAnnotations {
        file_edit_hint: true,
        path_arg: Some("path".to_string()),
        ..Default::default()
    };

    // Owner write allowed.
    let mut call = tool_call_payload(
        "edit",
        json!({ "path": "./src/a.rs", "content": "ok" }),
        file_edit.clone(),
    );
    assert!(matches!(
        hook_a
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
            .await
            .unwrap(),
        ToolGate::Allow
    ));

    // Scratch dir write allowed.
    let mut call = tool_call_payload(
        "write",
        json!({ "path": ".loom/teamwork/alpha-refactor/scratch/worker-a/notes.md", "content": "hi" }),
        file_edit.clone(),
    );
    assert!(matches!(
        hook_a
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
            .await
            .unwrap(),
        ToolGate::Allow
    ));

    // Non-owner write to owned file denied.
    let mut call = tool_call_payload(
        "write",
        json!({ "path": "src/a.rs", "content": "bad" }),
        file_edit.clone(),
    );
    match hook_b
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
        .await
        .unwrap()
    {
        ToolGate::DenyToModel { reason } => {
            assert!(reason.contains("worker-a"), "{reason}");
            assert!(reason.contains("not OS sandboxing"), "{reason}");
        }
        other => panic!("expected DenyToModel, got {other:?}"),
    }

    // Owned-file worker write to unowned file denied.
    let mut call = tool_call_payload(
        "write",
        json!({ "path": "Cargo.toml", "content": "bad" }),
        file_edit.clone(),
    );
    match hook_a
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
        .await
        .unwrap()
    {
        ToolGate::DenyToModel { reason } => {
            assert!(reason.contains("unowned"), "{reason}");
        }
        other => panic!("expected DenyToModel, got {other:?}"),
    }

    // Write-capable bash denied for owned-file worker when allow_worker_write_bash = false.
    let bash_ann = ToolAnnotations {
        shell_command_arg: Some("command".to_string()),
        ..Default::default()
    };
    for cmd in [
        "echo hi > src/b.rs",
        "rm -f src/b.rs",
        "sed -i 's/a/b/' src/b.rs",
        "git checkout -- src/b.rs",
    ] {
        let mut call = tool_call_payload("bash", json!({ "command": cmd }), bash_ann.clone());
        match hook_a
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
            .await
            .unwrap()
        {
            ToolGate::DenyToModel { reason } => {
                assert!(reason.contains("write-capable bash"), "{cmd}: {reason}");
                assert!(reason.contains("not OS sandboxing"), "{cmd}: {reason}");
            }
            other => panic!("expected bash deny for `{cmd}`, got {other:?}"),
        }
    }

    // Read-only check command allowed (including benign 2>&1).
    let mut call = tool_call_payload(
        "bash",
        json!({ "command": "cargo test -p parser 2>&1" }),
        bash_ann,
    );
    assert!(matches!(
        hook_a
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
            .await
            .unwrap(),
        ToolGate::Allow
    ));

    // Milestones persist artifacts and post to the project board.
    let ms_plan = text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "milestone",
                    "name": "m1-plan",
                    "kind": "plan",
                    "content": "Split lexer and ast modules.",
                }),
                teamwork_tool_ctx("c-ms-plan"),
            )
            .await,
    );
    assert_eq!(ms_plan["artifact"]["version"], 1);
    text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "milestone",
                    "name": "m2-progress",
                    "kind": "progress",
                    "content": "worker-a finished lexer tests.",
                }),
                teamwork_tool_ctx("c-ms-progress"),
            )
            .await,
    );

    assert_eq!(
        milestone_store
            .get_latest("sess-teamwork-1", "m1-plan")
            .unwrap()
            .unwrap()
            .kind,
        "plan"
    );
    assert_eq!(
        milestone_store
            .get_latest("sess-teamwork-1", "m2-progress")
            .unwrap()
            .unwrap()
            .kind,
        "progress"
    );
    let posts = board_service
        .list_posts("teamwork-alpha-refactor", &Default::default())
        .await
        .unwrap();
    assert_eq!(posts.len(), 2);
    assert!(posts[0].body.contains("m1-plan"));
    assert!(posts[1].body.contains("m2-progress"));

    // Handoff invokes session_control.handoff with constraints, milestones, board_id, integrity_mode.
    let ho_out = text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "handoff",
                    "summary": "Lexer done; hand off AST integration.",
                    "constraints": ["preserve wire format", "keep disjoint ownership"],
                }),
                teamwork_tool_ctx("c-handoff"),
            )
            .await,
    );
    assert_eq!(ho_out["handoff"]["new_session_id"], "sess-successor-1");
    let captured = handoff_calls.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let payload = &captured[0];
    assert_eq!(payload["board_id"], "teamwork-alpha-refactor");
    assert_eq!(payload["integrity_mode"], "demo");
    assert_eq!(payload["project_dir"], ".loom/teamwork/alpha-refactor");
    assert_eq!(
        payload["constraints"],
        json!(["preserve wire format", "keep disjoint ownership"])
    );
    assert_eq!(
        payload["milestone_names"],
        json!(["request", "m1-plan", "m2-progress"])
    );
    assert!(
        payload.get("state_refs").is_none(),
        "empty state_refs array must be omitted: {payload}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_allows_write_capable_bash_when_enabled() {
    let (_dir, generation, ..) = load_teamwork_adapter(json!({
        "allow_worker_write_bash": true,
    }))
    .await;

    let root_scope = AbiExecutionScope::root("sess-teamwork-2");
    let contributions =
        generation.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(root_scope));
    let teamwork_tool = contributions
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();

    text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "init",
                    "slug": "bash-allowed",
                    "request": "Verify bash override.",
                    "allow_worker_write_bash": true,
                }),
                teamwork_tool_ctx("c-init"),
            )
            .await,
    );
    text_of(
        &teamwork_tool
            .execute(
                json!({ "action": "approve_phase" }),
                teamwork_tool_ctx("c-approve"),
            )
            .await,
    );
    text_of(
        &teamwork_tool
            .execute(
                json!({
                    "action": "assign_files",
                    "agent_id": "worker-x",
                    "files": ["src/x.rs"],
                }),
                teamwork_tool_ctx("c-assign"),
            )
            .await,
    );

    let mut scope_x = AbiExecutionScope::root("sess-teamwork-2");
    scope_x.agent_id = Some("worker-x".to_string());
    let hook_x = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope_x))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .unwrap()
        .hook
        .clone();

    let bash_ann = ToolAnnotations {
        shell_command_arg: Some("command".to_string()),
        ..Default::default()
    };
    let mut call = tool_call_payload(
        "bash",
        json!({ "command": "echo generated > src/x.rs" }),
        bash_ann,
    );
    assert!(matches!(
        hook_x
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
            .await
            .unwrap(),
        ToolGate::Allow
    ));
}
