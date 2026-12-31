use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_coding_agent::subagent::{
    GENERAL_PURPOSE_SUBAGENT_NAME, RESEARCH_SUBAGENT_NAME, SELF_SUBAGENT_NAME,
    builtin_subagent_definitions,
};
use loom_coding_agent::workflows::discover_coding_workflows;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::HostCapabilities;
use loom_packages::{LockedPackage, Lockfile, inspect_package_with_validator, package_tree_digest};
use loom_script::LuaPackageValidator;
use loom_script::workflow::{
    LuaWorkflowRunner, WorkflowDiagnosticSeverity, WorkflowRunRequest, WorkflowSource,
};
use loom_subagent::{
    ParallelOptions, ParallelResult, PipelineOptions, PipelineResult, PipelineStage,
    WorkflowExecutor, WorkflowItemOutcome, WorkflowTaskSpec,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

const BOOST_MANIFEST: &str = include_str!("../../../../extensions/loom-boost/manifest.toml");
const BOOST_SCHEMA: &str = include_str!("../../../../extensions/loom-boost/config.schema.json");
const BOOST_MAIN_LUA: &str = include_str!("../../../../extensions/loom-boost/main.lua");
const BOOST_WORKFLOW_LUA: &str =
    include_str!("../../../../extensions/loom-boost/workflows/boost.lua");
const BOOST_IMPLEMENTER_MD: &str =
    include_str!("../../../../extensions/loom-boost/agents/boost-implementer.md");
const BOOST_CHALLENGER_MD: &str =
    include_str!("../../../../extensions/loom-boost/agents/boost-challenger.md");
const BOOST_VERIFIER_MD: &str =
    include_str!("../../../../extensions/loom-boost/agents/boost-verifier.md");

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

fn boost_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("bundled").join("loom-boost").join("0.1.0")
}

#[derive(Clone)]
struct RecordedBatch {
    options: ParallelOptions,
    tasks: Vec<WorkflowTaskSpec>,
}

struct ScriptedWorkflowExecutor {
    batches: Arc<Mutex<Vec<RecordedBatch>>>,
    responses: Mutex<Vec<Vec<String>>>,
}

impl ScriptedWorkflowExecutor {
    fn new(responses: Vec<Vec<String>>) -> (Self, Arc<Mutex<Vec<RecordedBatch>>>) {
        let batches = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                batches: Arc::clone(&batches),
                responses: Mutex::new(responses),
            },
            batches,
        )
    }
}

#[async_trait]
impl WorkflowExecutor for ScriptedWorkflowExecutor {
    async fn run_parallel(
        &self,
        _parent_session_id: &str,
        _depth: usize,
        tasks: Vec<WorkflowTaskSpec>,
        options: ParallelOptions,
        _cancel: CancellationToken,
    ) -> Result<ParallelResult, LoomError> {
        self.batches.lock().unwrap().push(RecordedBatch {
            options,
            tasks: tasks.clone(),
        });
        let replies = self.responses.lock().unwrap().remove(0);
        assert_eq!(
            replies.len(),
            tasks.len(),
            "scripted response count mismatch for batch {:?}",
            tasks.iter().map(|t| t.id.as_deref()).collect::<Vec<_>>()
        );
        let items = tasks
            .into_iter()
            .zip(replies)
            .enumerate()
            .map(|(index, (task, output))| WorkflowItemOutcome {
                id: task.id,
                index,
                subagent: task.subagent,
                ok: true,
                child_session_id: Some(format!("child-{index}")),
                output: Some(output),
                envelope: None,
                error: None,
            })
            .collect();
        Ok(ParallelResult {
            items,
            all_succeeded: true,
            cancelled: false,
        })
    }

    async fn run_pipeline(
        &self,
        parent_session_id: &str,
        depth: usize,
        stages: Vec<PipelineStage>,
        options: PipelineOptions,
        cancel: CancellationToken,
    ) -> Result<PipelineResult, LoomError> {
        let mut results = Vec::new();
        let mut completed = true;
        for stage in stages {
            let (tasks, opts) = match stage {
                PipelineStage::Single(task) => (vec![task], ParallelOptions::default()),
                PipelineStage::Parallel { tasks, options } => (tasks, options),
            };
            let res = self
                .run_parallel(parent_session_id, depth, tasks, opts, cancel.clone())
                .await?;
            let ok = res.all_succeeded;
            let cancelled = res.cancelled;
            results.push(res);
            if cancelled || (options.fail_fast && !ok) {
                completed = false;
                break;
            }
        }
        Ok(PipelineResult {
            stages: results,
            completed,
            cancelled: cancel.is_cancelled(),
        })
    }
}

#[test]
fn builtin_definitions_have_semantic_colors_and_clear_semantics() {
    let defs = builtin_subagent_definitions();
    let general = defs
        .iter()
        .find(|d| d.name == GENERAL_PURPOSE_SUBAGENT_NAME)
        .expect("general-purpose");
    assert_eq!(general.color.as_deref(), Some("accent"));
    assert!(!general.read_only);
    assert!(!general.description.is_empty());
    assert!(general.prompt.is_some());

    let research = defs
        .iter()
        .find(|d| d.name == RESEARCH_SUBAGENT_NAME)
        .expect("research");
    assert_eq!(research.color.as_deref(), Some("info"));
    assert!(research.read_only);
    assert_eq!(research.inject_context_files, Some(false));
    assert!(!research.description.is_empty());
    assert!(research.prompt.is_some());

    let self_def = defs
        .iter()
        .find(|d| d.name == SELF_SUBAGENT_NAME)
        .expect("self");
    assert_eq!(self_def.color.as_deref(), Some("tool"));
    assert!(!self_def.description.is_empty());
}

#[tokio::test]
async fn bundled_boost_materializes_validates_registers_roles_command_and_workflow() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config = test_config();
    config.extensions.insert(
        "loom-boost".to_string(),
        json!({
            "max_rounds": 3,
            "challenge_perspectives": ["security", "edge-cases"]
        }),
    );

    let mut session = session_with(&workspace, &config_dir, config.clone());
    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");

    let target = boost_dir(&config_dir);
    assert_eq!(
        fs::read_to_string(target.join("manifest.toml")).unwrap(),
        BOOST_MANIFEST
    );
    assert_eq!(
        fs::read_to_string(target.join("config.schema.json")).unwrap(),
        BOOST_SCHEMA
    );
    assert_eq!(
        fs::read_to_string(target.join("main.lua")).unwrap(),
        BOOST_MAIN_LUA
    );
    assert_eq!(
        fs::read_to_string(target.join("workflows/boost.lua")).unwrap(),
        BOOST_WORKFLOW_LUA
    );
    assert_eq!(
        fs::read_to_string(target.join("agents/boost-implementer.md")).unwrap(),
        BOOST_IMPLEMENTER_MD
    );
    assert_eq!(
        fs::read_to_string(target.join("agents/boost-challenger.md")).unwrap(),
        BOOST_CHALLENGER_MD
    );
    assert_eq!(
        fs::read_to_string(target.join("agents/boost-verifier.md")).unwrap(),
        BOOST_VERIFIER_MD
    );

    let inspection = inspect_package_with_validator(
        &target,
        &HostCapabilities::standard(),
        Some(&LuaPackageValidator::new()),
    )
    .expect("loom-boost passes package inspection and Lua validation");
    assert_eq!(inspection.name, "loom-boost");
    assert_eq!(inspection.version, "0.1.0");
    assert_eq!(inspection.subagents.len(), 3);
    assert_eq!(inspection.workflows, vec!["workflows/boost.lua"]);
    assert_eq!(
        inspection.requires,
        vec!["command:register", "state:write", "subagent:register"]
    );

    let registry = session.subagent_host().registry();
    let implementer = registry
        .get("boost-implementer")
        .expect("boost-implementer");
    assert!(!implementer.read_only);
    assert_eq!(implementer.color.as_deref(), Some("accent"));

    let challenger = registry.get("boost-challenger").expect("boost-challenger");
    assert!(challenger.read_only);
    assert_eq!(challenger.inject_context_files, Some(false));
    assert_eq!(challenger.color.as_deref(), Some("warning"));

    let verifier = registry.get("boost-verifier").expect("boost-verifier");
    assert!(verifier.read_only);
    assert_eq!(verifier.inject_context_files, Some(false));
    assert_eq!(verifier.color.as_deref(), Some("success"));

    let (_gen, infos) = session.extension_infos();
    assert!(infos.iter().any(|info| info.name == "loom-boost"));
    assert!(infos.iter().any(|info| info.name == "loom-goal"));

    let commands = session.command_infos();
    assert!(commands.iter().any(|cmd| cmd.name == "boost"));

    let status_out = session.run_command("boost", "status").await.unwrap();
    assert!(
        status_out.contains("max_rounds:             3"),
        "{status_out}"
    );
    assert!(status_out.contains("security, edge-cases"), "{status_out}");
    assert!(status_out.contains("boost-implementer"), "{status_out}");

    let task_out = session
        .run_command("boost", "add retry logic")
        .await
        .unwrap();
    assert!(task_out.contains("add retry logic"), "{task_out}");

    let report = discover_coding_workflows(&workspace, &config_dir, &config, &[target]);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    let boost_wf = report.find("boost").expect("boost workflow discovered");
    assert_eq!(
        boost_wf.source,
        WorkflowSource::Package {
            package_id: "loom-boost".to_string()
        }
    );
    assert!(boost_wf.description.contains("implement -> challenge/fix"));
}

#[test]
fn bundled_boost_can_be_individually_disabled_without_affecting_goal_or_builtins() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config: Config = toml::from_str(
        r#"
model = "test-model"
provider = "openai"

[extensions.loom-boost]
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

    let mut session = session_with(&workspace, &config_dir, config.clone());
    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");

    assert!(
        !boost_dir(&config_dir).exists(),
        "disabled loom-boost must not materialize"
    );
    assert!(
        config_dir
            .join("bundled")
            .join("loom-goal")
            .join("0.1.0")
            .exists(),
        "loom-goal must remain materialized"
    );

    let (_gen, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "loom-boost"));
    assert!(infos.iter().any(|info| info.name == "loom-goal"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "boost")
    );

    let registry = session.subagent_host().registry();
    for absent in ["boost-implementer", "boost-challenger", "boost-verifier"] {
        assert!(registry.get(absent).is_none(), "{absent} should be absent");
    }
    for present in [
        GENERAL_PURPOSE_SUBAGENT_NAME,
        RESEARCH_SUBAGENT_NAME,
        SELF_SUBAGENT_NAME,
    ] {
        assert!(
            registry.get(present).is_some(),
            "{present} should remain active"
        );
    }

    let tool_names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for expected in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            tool_names.iter().any(|name| name == expected),
            "{tool_names:?}"
        );
    }

    let report = discover_coding_workflows(&workspace, &config_dir, &config, &[]);
    assert!(report.find("boost").is_none());
}

#[tokio::test]
async fn installed_package_named_loom_boost_overrides_bundled_package() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let package = workspace
        .join(".loom")
        .join("packages")
        .join("loom-boost")
        .join("9.9.9");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    fs::write(
        package.join("manifest.toml"),
        "name = \"loom-boost\"\nversion = \"9.9.9\"\napi_version = \"1\"\nentry = \"main.lua\"\nrequires = [\"command:register\"]\n",
    )
    .unwrap();
    fs::write(
        package.join("main.lua"),
        r#"
loom.register_command({
  name = "boost",
  description = "Custom installed boost override",
  execute = function() return "boost-override-active" end,
})
"#,
    )
    .unwrap();
    let digest = package_tree_digest(&package).unwrap();
    let mut lockfile = Lockfile::default();
    lockfile.upsert(LockedPackage {
        name: "loom-boost".to_string(),
        version: "9.9.9".to_string(),
        source: "local:loom-boost".to_string(),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("loom-boost/9.9.9".to_string()),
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
    assert!(
        !boost_dir(&config_dir).exists(),
        "bundled loom-boost should not materialize when overridden"
    );
    let out = session.run_command("boost", "").await.unwrap();
    assert_eq!(out, "boost-override-active");
    let (_gen, infos) = session.extension_infos();
    assert!(infos.iter().any(|info| info.name == "loom-goal"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boost_workflow_round1_issue_triggers_fix_and_verifies() {
    let (executor, batches) = ScriptedWorkflowExecutor::new(vec![
        vec!["implemented v1".to_string()],
        vec!["NEEDS_FIX: handle empty input".to_string()],
        vec!["fixed empty input handling".to_string()],
        vec!["VERIFIED: all acceptance criteria met".to_string()],
    ]);
    let runner = LuaWorkflowRunner::new();
    let request =
        WorkflowRunRequest::inline("boost", BOOST_WORKFLOW_LUA, "parent-1").with_input(json!({
            "task": "implement parser",
            "acceptance_criteria": ["handles empty input"],
        }));

    let result = runner.run(Arc::new(executor), request).await.unwrap();
    assert_eq!(result.output["verified"], true);
    assert_eq!(result.output["rounds"], 1);
    assert_eq!(result.output["skipped_fix_rounds"], 0);
    assert_eq!(result.output["last_verdict"], "VERIFIED");
    assert_eq!(result.output["last_output"], "fixed empty input handling");
    assert_eq!(result.output["history"][0]["challenge_found_issues"], true);
    assert_eq!(result.output["history"][0]["fix_ran"], true);
    assert_eq!(result.output["history"][0]["fix_skipped"], false);

    let recorded = batches.lock().unwrap();
    let subagents: Vec<&str> = recorded
        .iter()
        .flat_map(|b| b.tasks.iter().map(|t| t.subagent.as_str()))
        .collect();
    assert_eq!(
        subagents,
        vec![
            "boost-implementer",
            "boost-challenger",
            "boost-implementer",
            "boost-verifier"
        ]
    );
    assert!(recorded[2].tasks[0].prompt.contains("handle empty input"));
    assert!(
        recorded[3].tasks[0]
            .prompt
            .contains("fixed empty input handling")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boost_workflow_clean_challenge_skips_fix_and_verifies() {
    let (executor, batches) = ScriptedWorkflowExecutor::new(vec![
        vec!["clean implementation".to_string()],
        vec!["CLEAN: no issues found".to_string()],
        vec!["VERIFIED: looks good".to_string()],
    ]);
    let runner = LuaWorkflowRunner::new();
    let request = WorkflowRunRequest::inline("boost", BOOST_WORKFLOW_LUA, "parent-2")
        .with_input(json!({ "task": "refactor helper" }));

    let result = runner.run(Arc::new(executor), request).await.unwrap();
    assert_eq!(result.output["verified"], true);
    assert_eq!(result.output["rounds"], 1);
    assert_eq!(result.output["skipped_fix_rounds"], 1);
    assert_eq!(result.output["last_verdict"], "VERIFIED");
    assert_eq!(result.output["last_output"], "clean implementation");
    assert_eq!(result.output["history"][0]["challenge_found_issues"], false);
    assert_eq!(result.output["history"][0]["fix_ran"], false);
    assert_eq!(result.output["history"][0]["fix_skipped"], true);

    let recorded = batches.lock().unwrap();
    let subagents: Vec<&str> = recorded
        .iter()
        .flat_map(|b| b.tasks.iter().map(|t| t.subagent.as_str()))
        .collect();
    assert_eq!(
        subagents,
        vec!["boost-implementer", "boost-challenger", "boost-verifier"]
    );
    assert!(recorded[2].tasks[0].prompt.contains("clean implementation"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boost_workflow_multi_round_parallel_challenges_and_retry_verifies() {
    let (executor, batches) = ScriptedWorkflowExecutor::new(vec![
        // Round 1
        vec!["round 1 impl".to_string()],
        vec![
            "CLEAN: no security problems".to_string(),
            "NEEDS_FIX: missing bounds check".to_string(),
        ],
        vec!["round 1 fix".to_string()],
        vec!["NEEDS_WORK: still missing unit test".to_string()],
        // Round 2
        vec!["round 2 impl with unit test".to_string()],
        vec!["CLEAN".to_string(), "PASS: edge cases covered".to_string()],
        vec!["VERIFIED: all checks pass".to_string()],
    ]);
    let runner = LuaWorkflowRunner::new();
    let request =
        WorkflowRunRequest::inline("boost", BOOST_WORKFLOW_LUA, "parent-3").with_input(json!({
            "task": "add bounds validation",
            "max_rounds": 3,
            "challenge_perspectives": ["security", "edge-cases"],
            "fail_fast": false,
            "acceptance_criteria": ["handles nil", "no panic"],
        }));

    let result = runner.run(Arc::new(executor), request).await.unwrap();
    assert_eq!(result.output["verified"], true);
    assert_eq!(result.output["rounds"], 2);
    assert_eq!(result.output["skipped_fix_rounds"], 1);
    assert_eq!(result.output["last_verdict"], "VERIFIED");
    assert_eq!(result.output["last_output"], "round 2 impl with unit test");
    assert_eq!(result.output["history"].as_array().unwrap().len(), 2);
    assert_eq!(result.output["history"][0]["verdict"], "NEEDS_WORK");
    assert_eq!(result.output["history"][1]["verdict"], "VERIFIED");
    assert_eq!(result.output["history"][1]["fix_skipped"], true);

    let recorded = batches.lock().unwrap();
    // Round 1 parallel challenge batch
    assert_eq!(recorded[1].tasks.len(), 2);
    assert!(!recorded[1].options.fail_fast);
    assert!(recorded[1].tasks[0].prompt.contains("security"));
    assert!(recorded[1].tasks[1].prompt.contains("edge-cases"));
    // Round 1 fix got the bounds-check finding
    assert!(recorded[2].tasks[0].prompt.contains("missing bounds check"));
    // Round 2 implementer got round 1 verifier feedback
    assert!(
        recorded[4].tasks[0]
            .prompt
            .contains("still missing unit test")
    );
    // Round 2 parallel challenge batch
    assert_eq!(recorded[5].tasks.len(), 2);
    assert!(!recorded[5].options.fail_fast);
}

#[test]
fn discover_coding_workflows_gates_workspace_dir_on_trust_project() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let ws_wf = workspace.join(".agents").join("workflows");
    let global_wf = config_dir.join("workflows");
    fs::create_dir_all(&ws_wf).unwrap();
    fs::create_dir_all(&global_wf).unwrap();
    fs::write(
        ws_wf.join("local.lua"),
        "-- @name local\n-- @description project wf\nreturn {}\n",
    )
    .unwrap();
    fs::write(
        global_wf.join("user.lua"),
        "-- @name user\n-- @description global wf\nreturn {}\n",
    )
    .unwrap();

    let mut config = test_config();
    config.trust_project = false;
    let untrusted = discover_coding_workflows(&workspace, &config_dir, &config, &[]);
    assert!(untrusted.find("user").is_some());
    assert!(untrusted.find("local").is_none());
    assert!(
        untrusted
            .diagnostics
            .iter()
            .any(|diag| diag.severity == WorkflowDiagnosticSeverity::Ignored
                && diag.name.as_deref() == Some("local"))
    );

    config.trust_project = true;
    let trusted = discover_coding_workflows(&workspace, &config_dir, &config, &[]);
    assert!(trusted.find("user").is_some());
    assert!(trusted.find("local").is_some());
}
