use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_coding_agent::subagent::{
    WorktreeLandingOutcome, land_and_remove_worktree, land_worktree_changes,
};
use loom_collab::{MemoryBoardStore, SharedBoardService};
use loom_core::{CancellationToken, ContentBlock, ToolContext};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BOARD_READ, BOARD_WRITE, COMMAND_REGISTER,
    EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin, HostCapabilities, HostServiceRouter,
    LifecycleEvent, RuntimeAdapter, SESSION_READ, STATE_WRITE, SUBAGENT_CONTROL, SUBAGENT_REGISTER,
    ServiceError, TIMER_SCHEDULE, TOOL_REGISTER,
};
use loom_ext_host::{LazyTimerService, ScopedServiceRouter, TimerFiredSink};
use loom_packages::{LockedPackage, Lockfile, inspect_package_with_validator, package_tree_digest};
use loom_runtime::{RuntimeBoardService, RuntimeSubagentService, SubagentControlPort};
use loom_script::{LuaPackageValidator, LuaRuntimeAdapter};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

const SWARM_MANIFEST: &str = include_str!("../../../../extensions/loom-swarm/manifest.toml");
const SWARM_SCHEMA: &str = include_str!("../../../../extensions/loom-swarm/config.schema.json");
const SWARM_MAIN_LUA: &str = include_str!("../../../../extensions/loom-swarm/main.lua");
const SWARM_WORKER_MD: &str =
    include_str!("../../../../extensions/loom-swarm/agents/swarm-worker.md");
const SWARM_VERIFIER_MD: &str =
    include_str!("../../../../extensions/loom-swarm/agents/swarm-verifier.md");
const SWARM_MONITOR_MD: &str =
    include_str!("../../../../extensions/loom-swarm/agents/swarm-monitor.md");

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

fn swarm_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("bundled").join("loom-swarm").join("0.1.0")
}

fn git(workspace: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .expect("git executes");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn init_repo_with_worktree(name: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test User"]);
    fs::write(repo.join("shared.txt"), "line1\nline2\nline3\n").unwrap();
    git(&repo, &["add", "shared.txt"]);
    git(&repo, &["commit", "-m", "initial"]);

    let wt = dir.path().join(name);
    git(
        &repo,
        &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"],
    );
    (dir, repo, wt)
}

fn swarm_caps() -> BTreeSet<String> {
    [
        COMMAND_REGISTER,
        TOOL_REGISTER,
        EVENT_SUBSCRIBE,
        SESSION_READ,
        STATE_WRITE,
        SUBAGENT_REGISTER,
        SUBAGENT_CONTROL,
        BOARD_READ,
        BOARD_WRITE,
        TIMER_SCHEDULE,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn swarm_tool_ctx(call_id: &str) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: "swarm".to_string(),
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

#[derive(Default)]
struct RecordingSubagentPort {
    spawns: Mutex<Vec<Value>>,
    model_switches: Mutex<Vec<Value>>,
    stops: Mutex<Vec<Value>>,
    conflict_targets: Mutex<BTreeMap<String, Vec<String>>>,
}

#[async_trait]
impl SubagentControlPort for RecordingSubagentPort {
    async fn spawn(
        &self,
        _scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("child")
            .to_string();
        self.spawns.lock().unwrap().push(params);
        Ok(json!({ "child_session_id": format!("sess-{name}") }))
    }

    async fn send_message(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        Ok(json!({ "delivered": true }))
    }

    async fn stop(&self, _scope: &AbiExecutionScope, params: Value) -> Result<Value, ServiceError> {
        self.stops.lock().unwrap().push(params.clone());
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        if let Some(files) = self.conflict_targets.lock().unwrap().get(name) {
            return Ok(json!({
                "status": "conflict",
                "conflict": true,
                "conflicted_files": files,
                "detail": "merge conflict detected; worktree preserved",
            }));
        }
        Ok(json!({ "stopped": true }))
    }

    async fn list(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        Ok(json!({ "children": [] }))
    }

    async fn status(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        Ok(json!({ "state": "waiting" }))
    }

    async fn switch_model(
        &self,
        _scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError> {
        self.model_switches.lock().unwrap().push(params);
        Ok(json!({ "ok": true }))
    }

    async fn wake(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }
}

#[tokio::test]
async fn bundled_swarm_materializes_validates_and_registers_surface() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config = test_config();
    config.extensions.insert(
        "loom-swarm".to_string(),
        json!({
            "verifier_ratio": 2,
            "monitor_silence_ms": 60000,
            "default_workspace": "branch",
            "worker_model": "worker-fast"
        }),
    );

    let mut session = session_with(&workspace, &config_dir, config);
    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "unexpected extension errors: {errors:?}");

    let target = swarm_dir(&config_dir);
    assert_eq!(
        fs::read_to_string(target.join("manifest.toml")).unwrap(),
        SWARM_MANIFEST
    );
    assert_eq!(
        fs::read_to_string(target.join("config.schema.json")).unwrap(),
        SWARM_SCHEMA
    );
    assert_eq!(
        fs::read_to_string(target.join("main.lua")).unwrap(),
        SWARM_MAIN_LUA
    );
    assert_eq!(
        fs::read_to_string(target.join("agents/swarm-worker.md")).unwrap(),
        SWARM_WORKER_MD
    );
    assert_eq!(
        fs::read_to_string(target.join("agents/swarm-verifier.md")).unwrap(),
        SWARM_VERIFIER_MD
    );
    assert_eq!(
        fs::read_to_string(target.join("agents/swarm-monitor.md")).unwrap(),
        SWARM_MONITOR_MD
    );

    let inspection = inspect_package_with_validator(
        &target,
        &HostCapabilities::standard(),
        Some(&LuaPackageValidator::new()),
    )
    .expect("loom-swarm passes package inspection and Lua validation");
    assert_eq!(inspection.name, "loom-swarm");
    assert_eq!(inspection.version, "0.1.0");
    assert_eq!(inspection.subagents.len(), 3);
    assert_eq!(
        inspection.requires,
        vec![
            "command:register",
            "tool:register",
            "event:subscribe",
            "session:read",
            "state:write",
            "subagent:register",
            "subagent:control",
            "board:read",
            "board:write",
            "timer:schedule",
        ]
    );

    let registry = session.subagent_host().registry();
    let worker = registry.get("swarm-worker").expect("swarm-worker");
    assert!(!worker.read_only);
    assert_eq!(worker.color.as_deref(), Some("accent"));

    let verifier = registry.get("swarm-verifier").expect("swarm-verifier");
    assert!(verifier.read_only);
    assert_eq!(verifier.inject_context_files, Some(false));
    assert_eq!(verifier.color.as_deref(), Some("success"));

    let monitor = registry.get("swarm-monitor").expect("swarm-monitor");
    assert!(monitor.read_only);
    assert_eq!(monitor.inject_context_files, Some(false));
    assert_eq!(monitor.color.as_deref(), Some("warning"));

    let (_gen, infos) = session.extension_infos();
    assert!(infos.iter().any(|info| info.name == "loom-swarm"));
    assert!(infos.iter().any(|info| info.name == "loom-boost"));
    assert!(infos.iter().any(|info| info.name == "loom-goal"));

    assert!(
        session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "swarm")
    );
    assert!(session.tools().iter().any(|tool| tool.name() == "swarm"));

    let cmd_out = session.run_command("swarm", "status").await.unwrap();
    assert!(cmd_out.contains("ratio 1:2"), "{cmd_out}");
    assert!(cmd_out.contains("60000ms"), "{cmd_out}");
    assert!(cmd_out.contains("worker-fast"), "{cmd_out}");
}

#[test]
fn bundled_swarm_can_be_individually_disabled_without_affecting_goal_or_boost() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config: Config = toml::from_str(
        r#"
model = "test-model"
provider = "openai"

[extensions.loom-swarm]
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

    assert!(!swarm_dir(&config_dir).exists());
    assert!(
        config_dir
            .join("bundled")
            .join("loom-goal")
            .join("0.1.0")
            .exists()
    );
    assert!(
        config_dir
            .join("bundled")
            .join("loom-boost")
            .join("0.1.0")
            .exists()
    );

    let (_gen, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "loom-swarm"));
    assert!(infos.iter().any(|info| info.name == "loom-goal"));
    assert!(infos.iter().any(|info| info.name == "loom-boost"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "swarm")
    );
    assert!(!session.tools().iter().any(|tool| tool.name() == "swarm"));

    let registry = session.subagent_host().registry();
    for absent in ["swarm-worker", "swarm-verifier", "swarm-monitor"] {
        assert!(registry.get(absent).is_none(), "{absent} should be absent");
    }
    assert!(registry.get("boost-implementer").is_some());
}

#[tokio::test]
async fn installed_package_named_loom_swarm_overrides_bundled_package() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let package = workspace
        .join(".loom")
        .join("packages")
        .join("loom-swarm")
        .join("9.9.9");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    fs::write(
        package.join("manifest.toml"),
        "name = \"loom-swarm\"\nversion = \"9.9.9\"\napi_version = \"1\"\nentry = \"main.lua\"\nrequires = [\"command:register\"]\n",
    )
    .unwrap();
    fs::write(
        package.join("main.lua"),
        r#"
loom.register_command({
  name = "swarm",
  description = "Custom installed swarm override",
  execute = function() return "swarm-override-active" end,
})
"#,
    )
    .unwrap();
    let digest = package_tree_digest(&package).unwrap();
    let mut lockfile = Lockfile::default();
    lockfile.upsert(LockedPackage {
        name: "loom-swarm".to_string(),
        version: "9.9.9".to_string(),
        source: "local:loom-swarm".to_string(),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("loom-swarm/9.9.9".to_string()),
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
    assert!(!swarm_dir(&config_dir).exists());
    let out = session.run_command("swarm", "").await.unwrap();
    assert_eq!(out, "swarm-override-active");
}

#[test]
fn worktree_landing_clean_edit_and_untracked_file_lands_and_removes() {
    let (_dir, repo, wt) = init_repo_with_worktree("wt-clean");
    fs::write(wt.join("shared.txt"), "line1\nline2-worker\nline3\n").unwrap();
    fs::create_dir_all(wt.join("nested")).unwrap();
    fs::write(wt.join("nested/added.txt"), "new file\n").unwrap();

    let outcome = land_and_remove_worktree(&repo, &wt).unwrap();
    match outcome {
        WorktreeLandingOutcome::Landed {
            files_changed,
            diff_summary,
        } => {
            assert_eq!(
                files_changed,
                vec!["nested/added.txt".to_string(), "shared.txt".to_string()]
            );
            assert!(diff_summary.contains("shared.txt"), "{diff_summary}");
            assert!(diff_summary.contains("added.txt"), "{diff_summary}");
        }
        other => panic!("expected Landed, got {other:?}"),
    }

    assert_eq!(
        fs::read_to_string(repo.join("shared.txt")).unwrap(),
        "line1\nline2-worker\nline3\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("nested/added.txt")).unwrap(),
        "new file\n"
    );
    assert!(
        !wt.exists(),
        "worktree should be removed after clean landing"
    );
}

#[test]
fn worktree_landing_no_changes_removes_worktree() {
    let (_dir, repo, wt) = init_repo_with_worktree("wt-noop");
    let outcome = land_and_remove_worktree(&repo, &wt).unwrap();
    assert_eq!(outcome, WorktreeLandingOutcome::CleanNoChanges);
    assert!(!wt.exists());
}

#[test]
fn worktree_landing_tracked_conflict_preserves_parent_and_worktree() {
    let (_dir, repo, wt) = init_repo_with_worktree("wt-conflict");
    fs::write(repo.join("shared.txt"), "line1\nline2-parent\nline3\n").unwrap();
    fs::write(wt.join("shared.txt"), "line1\nline2-worker\nline3\n").unwrap();
    fs::write(wt.join("only-in-wt.txt"), "do not copy on conflict\n").unwrap();

    let outcome = land_and_remove_worktree(&repo, &wt).unwrap();
    match outcome {
        WorktreeLandingOutcome::Conflict {
            conflicted_files,
            detail,
        } => {
            assert!(
                conflicted_files.iter().any(|f| f == "shared.txt"),
                "conflicted_files={conflicted_files:?}, detail={detail}"
            );
            assert!(!detail.is_empty());
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    assert_eq!(
        fs::read_to_string(repo.join("shared.txt")).unwrap(),
        "line1\nline2-parent\nline3\n"
    );
    assert!(
        !repo.join("only-in-wt.txt").exists(),
        "untracked files must not be copied when tracked patch conflicts"
    );
    assert!(wt.exists(), "worktree must be preserved on conflict");
}

#[test]
fn worktree_landing_untracked_conflict_preserves_parent_and_worktree() {
    let (_dir, repo, wt) = init_repo_with_worktree("wt-untracked-conflict");
    fs::write(repo.join("new.txt"), "parent content\n").unwrap();
    fs::write(wt.join("new.txt"), "worker content\n").unwrap();

    let outcome = land_worktree_changes(&repo, &wt).unwrap();
    match outcome {
        WorktreeLandingOutcome::Conflict {
            conflicted_files,
            detail,
        } => {
            assert_eq!(conflicted_files, vec!["new.txt".to_string()]);
            assert!(detail.contains("new.txt"), "{detail}");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(repo.join("new.txt")).unwrap(),
        "parent content\n"
    );
    assert!(wt.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_lua_mechanics_groups_ratio_watchdog_model_switch_and_conflict_kill() {
    let dir = tempdir().unwrap();
    let ext_dir = dir.path().join("loom-swarm");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("main.lua"), SWARM_MAIN_LUA).unwrap();

    let board_service = Arc::new(SharedBoardService::new(Arc::new(MemoryBoardStore::new())));
    let timer_service =
        Arc::new(LazyTimerService::new().with_runtime_handle(tokio::runtime::Handle::current()));
    let subagent_port = Arc::new(RecordingSubagentPort::default());
    let subagent_service = Arc::new(RuntimeSubagentService::with_port(subagent_port.clone()));

    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(RuntimeBoardService::new(board_service.clone())));
    router.register_service(timer_service.clone());
    router.register_service(subagent_service);

    let caps = swarm_caps();
    let mut grants = std::collections::HashMap::new();
    grants.insert("loom-swarm".to_string(), caps.clone());
    router.sync_generation(1, grants);

    let spec = ExtensionLoadSpec {
        id: "loom-swarm".to_string(),
        origin: ExtensionOrigin::extension("loom-swarm"),
        manifest: AbiManifest {
            id: "loom-swarm".to_string(),
            name: "loom-swarm".to_string(),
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
        config: json!({
            "verifier_ratio": 3,
            "monitor_silence_ms": 180,
            "default_workspace": "branch",
            "worker_model": "model-uniform",
            "monitor_enabled": true,
        }),
        consented_capabilities: None,
    };

    let adapter = LuaRuntimeAdapter::new();
    let router_dyn: Arc<dyn HostServiceRouter> = router.clone();
    let generation = Arc::new(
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

    let weak_gen = Arc::downgrade(&generation);
    let sink: TimerFiredSink = Arc::new(move |event, scope| {
        let weak_gen = weak_gen.clone();
        Box::pin(async move {
            if let Some(gen_arc) = weak_gen.upgrade() {
                let _ = gen_arc
                    .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(event, scope))
                    .await;
            }
        })
    });
    timer_service.set_sink(Some(sink));

    let scope = AbiExecutionScope::root("sess-swarm-1");
    let contributions = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(scope.clone()),
    );
    let swarm_tool = contributions
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "swarm")
        .expect("swarm tool registered")
        .tool
        .clone();

    let add_out = text_of(
        &swarm_tool
            .execute(
                json!({
                    "action": "add",
                    "name": "worker",
                    "n": 3,
                    "brief": "implement shard",
                }),
                swarm_tool_ctx("c-add"),
            )
            .await,
    );
    assert_eq!(add_out["worker_count"], 3);
    assert_eq!(add_out["verifier_count"], 0);
    assert_eq!(add_out["required_verifiers"], 1);
    assert_eq!(add_out["verifier_deficit"], 1);
    assert_eq!(
        add_out["groups"]["worker"],
        json!(["worker-1", "worker-2", "worker-3"])
    );

    let board_id = add_out["board_id"].as_str().unwrap().to_string();
    let spawns = subagent_port.spawns.lock().unwrap().clone();
    assert_eq!(spawns.len(), 3);
    for (idx, spawn) in spawns.iter().enumerate() {
        assert_eq!(spawn["name"], format!("worker-{}", idx + 1));
        assert_eq!(spawn["definition"], "swarm-worker");
        assert_eq!(spawn["model"], "model-uniform");
        assert_eq!(spawn["workspace"], "branch");
    }

    let posts = board_service
        .list_posts(&board_id, &Default::default())
        .await
        .unwrap();
    assert_eq!(posts.len(), 3);
    assert!(posts[0].body.contains("@worker-1"));
    assert!(posts[1].body.contains("@worker-2"));
    assert!(posts[2].body.contains("@worker-3"));

    // Reset the @monitor silence watchdog via board_posted before 180ms elapses.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let worker_post = board_service
        .post(
            &board_id,
            "worker-1".to_string(),
            "still working on shard 1".to_string(),
            vec![],
            None,
            BTreeMap::new(),
        )
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::BoardPosted {
                board_id: board_id.clone(),
                seq: worker_post.seq,
                sender: worker_post.sender,
                mentions: vec![],
            },
            scope.clone(),
        ))
        .await
        .unwrap();

    // At +110ms after the reset (210ms after add), the watchdog must NOT have fired yet.
    tokio::time::sleep(Duration::from_millis(110)).await;
    let mid_posts = board_service
        .list_posts(&board_id, &Default::default())
        .await
        .unwrap();
    assert!(
        !mid_posts
            .iter()
            .any(|p| p.sender == "monitor" && p.body.contains("silence watchdog")),
        "watchdog fired before silence window reset elapsed: {mid_posts:?}"
    );

    // Wait past the reset deadline and confirm the @monitor reminder posts.
    let mut saw_reminder = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let current = board_service
            .list_posts(&board_id, &Default::default())
            .await
            .unwrap();
        if let Some(reminder) = current
            .iter()
            .find(|p| p.sender == "monitor" && p.body.contains("@monitor silence watchdog"))
        {
            assert!(reminder.body.contains("@worker-1"), "{}", reminder.body);
            assert!(reminder.body.contains("@worker-2"), "{}", reminder.body);
            assert!(reminder.body.contains("@worker-3"), "{}", reminder.body);
            saw_reminder = true;
            break;
        }
    }
    assert!(
        saw_reminder,
        "expected @monitor silence watchdog reminder on board"
    );

    // Model switch on waiting worker preserves context and updates member state.
    let switch_out = text_of(
        &swarm_tool
            .execute(
                json!({
                    "action": "model",
                    "target": "worker-2",
                    "model": "model-strong",
                }),
                swarm_tool_ctx("c-model"),
            )
            .await,
    );
    assert_eq!(switch_out["ok"], true);
    assert_eq!(switch_out["model"], "model-strong");
    let switches = subagent_port.model_switches.lock().unwrap().clone();
    assert_eq!(switches.len(), 1);
    assert_eq!(switches[0]["child_session_id"], "sess-worker-2");
    assert_eq!(switches[0]["model"], "model-strong");
    assert_eq!(switches[0]["preserve_context"], true);

    // `post` tool action without explicit recipients works cleanly and posts to board.
    let post_out = text_of(
        &swarm_tool
            .execute(
                json!({
                    "action": "post",
                    "body": "coordinator status check @all",
                }),
                swarm_tool_ctx("c-post"),
            )
            .await,
    );
    assert_eq!(post_out["ok"], true);
    assert!(post_out["post"]["seq"].as_u64().unwrap() >= 4);

    // Kill refuses deletion when worktree merge reports conflict.
    subagent_port
        .conflict_targets
        .lock()
        .unwrap()
        .insert("worker-3".to_string(), vec!["src/lib.rs".to_string()]);
    let kill_out = text_of(
        &swarm_tool
            .execute(
                json!({
                    "action": "kill",
                    "target": "worker-3",
                }),
                swarm_tool_ctx("c-kill"),
            )
            .await,
    );
    assert_eq!(kill_out["ok"], false);
    assert_eq!(kill_out["killed_count"], 0);
    assert_eq!(kill_out["conflict_count"], 1);
    assert!(kill_out.get("killed").is_none());
    assert_eq!(
        kill_out["conflicts"][0]["conflicted_files"],
        json!(["src/lib.rs"])
    );
    let member3 = kill_out["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "worker-3")
        .unwrap();
    assert_eq!(member3["status"], "conflict");

    timer_service.cancel_all();
    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_verifier_ratio_respects_configurable_range_2_to_4() {
    let dir = tempdir().unwrap();
    let ext_dir = dir.path().join("loom-swarm");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("main.lua"), SWARM_MAIN_LUA).unwrap();

    for (ratio, workers, expected_verifiers) in [(2, 3, 2), (3, 3, 1), (4, 5, 2)] {
        let board_service = Arc::new(SharedBoardService::new(Arc::new(MemoryBoardStore::new())));
        let timer_service = Arc::new(LazyTimerService::new());
        let subagent_port = Arc::new(RecordingSubagentPort::default());
        let router = Arc::new(ScopedServiceRouter::new());
        router.register_service(Arc::new(RuntimeBoardService::new(board_service)));
        router.register_service(timer_service);
        router.register_service(Arc::new(RuntimeSubagentService::with_port(subagent_port)));

        let caps = swarm_caps();
        let mut grants = std::collections::HashMap::new();
        grants.insert("loom-swarm".to_string(), caps.clone());
        router.sync_generation(1, grants);

        let spec = ExtensionLoadSpec {
            id: "loom-swarm".to_string(),
            origin: ExtensionOrigin::extension("loom-swarm"),
            manifest: AbiManifest {
                id: "loom-swarm".to_string(),
                name: "loom-swarm".to_string(),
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
            root_dir: Some(ext_dir.clone()),
            config: json!({
                "verifier_ratio": ratio,
                "monitor_enabled": false,
            }),
            consented_capabilities: None,
        };
        let adapter = LuaRuntimeAdapter::new();
        let generation = adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps,
                router,
            ))
            .await
            .unwrap();
        let scope = AbiExecutionScope::root(format!("sess-ratio-{ratio}"));
        let tool = generation
            .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope))
            .entries
            .iter()
            .flat_map(|item| item.tools.iter())
            .find(|tc| tc.tool.name() == "swarm")
            .unwrap()
            .tool
            .clone();
        let out = text_of(
            &tool
                .execute(
                    json!({ "action": "add", "name": "w", "n": workers }),
                    swarm_tool_ctx("c"),
                )
                .await,
        );
        assert_eq!(
            out["required_verifiers"], expected_verifiers,
            "ratio={ratio} workers={workers} out={out}"
        );
        generation.shutdown(Duration::from_secs(1)).await.unwrap();
    }
}
