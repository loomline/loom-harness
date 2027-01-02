use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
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
    HOOK_REGISTER, HostServiceRouter, LifecycleEvent, RuntimeAdapter, SERVICE_SESSION_LOG,
    SERVICE_UI, SESSION_HANDOFF, SESSION_READ, STATE_WRITE, SUBAGENT_CONTROL, SUBAGENT_REGISTER,
    ServiceCall, ServiceError, ServiceHandler, TOOL_INTERCEPT, TOOL_REGISTER, UI_REQUEST,
};
use loom_ext_host::{DefaultInputAdmissionService, ScopedServiceRouter};
use loom_runtime::{
    RuntimeBoardService, RuntimeMilestoneArtifactsService, RuntimeSessionControlService,
    SessionHandoffCallback,
};
use loom_script::LuaRuntimeAdapter;
use loom_testing::MemoryBlobStore;
use serde_json::{Value, json};
use tempfile::tempdir;

const TEAMWORK_MAIN_LUA: &str = include_str!("../../../../extensions/loom-teamwork/main.lua");

fn teamwork_caps() -> BTreeSet<String> {
    [
        COMMAND_REGISTER,
        TOOL_REGISTER,
        HOOK_REGISTER,
        TOOL_INTERCEPT,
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

fn tool_ctx(call_id: &str) -> ToolContext {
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

#[derive(Default)]
struct FakeUiService {
    next_wait: Mutex<Vec<Result<Value, ServiceError>>>,
    calls: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl ServiceHandler for FakeUiService {
    fn service_name(&self) -> &str {
        SERVICE_UI
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(UI_REQUEST)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls
            .lock()
            .unwrap()
            .push((call.method.clone(), call.params.clone()));
        match call.method.as_str() {
            "show" => Ok(json!({ "request_id": "req-phase-1" })),
            "wait" => self
                .next_wait
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Ok(json!({ "action": "submitted", "action_id": "approve" }))),
            "close" => Ok(json!({ "closed": true })),
            other => Err(ServiceError::InvalidParams(format!(
                "unexpected ui.{other}"
            ))),
        }
    }
}

struct ScopedSessionReadService {
    entries: Arc<Mutex<HashMap<String, Vec<Value>>>>,
}

#[async_trait]
impl ServiceHandler for ScopedSessionReadService {
    fn service_name(&self) -> &str {
        SERVICE_SESSION_LOG
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(SESSION_READ)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.method != "read_entries" {
            return Err(ServiceError::InvalidParams(format!(
                "unexpected {}",
                call.method
            )));
        }
        let entries = self
            .entries
            .lock()
            .unwrap()
            .get(&call.scope.session_id)
            .cloned()
            .unwrap_or_default();
        Ok(json!({ "entries": entries }))
    }
}

async fn load_teamwork_with_services(
    ui: Arc<FakeUiService>,
    entries: Arc<Mutex<HashMap<String, Vec<Value>>>>,
) -> (tempfile::TempDir, Arc<dyn loom_ext::abi::AdapterGeneration>) {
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
    let handoff_cb: SessionHandoffCallback =
        Arc::new(|_scope, _params| Box::pin(async { Ok(json!({ "new_session_id": "succ-1" })) }));
    let control_service = Arc::new(
        RuntimeSessionControlService::new(Arc::new(DefaultInputAdmissionService::new()))
            .with_handoff_callback(handoff_cb),
    );

    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(RuntimeBoardService::new(board_service)));
    router.register_service(Arc::new(RuntimeMilestoneArtifactsService::new(
        milestone_store,
    )));
    router.register_service(control_service);
    router.register_service(ui);
    router.register_service(Arc::new(ScopedSessionReadService { entries }));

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
        config: json!({ "allow_worker_write_bash": false }),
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
    (dir, generation)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_interactive_approve_phase_handles_request_id_and_closes_on_error() {
    let ui = Arc::new(FakeUiService::default());
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let (_dir, generation) = load_teamwork_with_services(Arc::clone(&ui), entries).await;

    let scope = AbiExecutionScope::root("sess-interactive-1");
    let tool = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();

    text_of(
        &tool
            .execute(
                json!({ "action": "init", "slug": "ui-check", "request": "verify UI approval" }),
                tool_ctx("c-init"),
            )
            .await,
    );

    // Wait failure must close the handle and leave phase at interview.
    ui.next_wait
        .lock()
        .unwrap()
        .push(Err(ServiceError::Internal("wait aborted".to_string())));
    let wait_err = err_of(
        &tool
            .execute(
                json!({ "action": "approve_phase", "interactive": true }),
                tool_ctx("c-approve-err"),
            )
            .await,
    );
    assert!(wait_err.contains("ui.wait failed"), "{wait_err}");
    {
        let calls = ui.calls.lock().unwrap();
        let close_call = calls
            .iter()
            .find(|(method, _)| method == "close")
            .expect("ui.close must be called on wait failure");
        assert_eq!(close_call.1["handle"]["request_id"], "req-phase-1");
    }

    // Subsequent submitted approval succeeds using request_id.
    ui.calls.lock().unwrap().clear();
    ui.next_wait
        .lock()
        .unwrap()
        .push(Ok(json!({ "action": "submitted", "action_id": "approve" })));
    let approved = text_of(
        &tool
            .execute(
                json!({ "action": "approve_phase", "interactive": true }),
                tool_ctx("c-approve-ok"),
            )
            .await,
    );
    assert_eq!(approved["phase"], "execution");
    let calls = ui.calls.lock().unwrap();
    assert!(calls.iter().any(|(method, params)| {
        method == "wait" && params["handle"]["request_id"] == "req-phase-1"
    }));
    assert!(!calls.iter().any(|(method, _)| method == "close"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_before_tool_call_normalizes_workspace_absolute_paths_and_fails_closed() {
    let ui = Arc::new(FakeUiService::default());
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let (dir, generation) = load_teamwork_with_services(ui, entries).await;
    let ws = dir.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let root_scope = AbiExecutionScope::root("sess-abs-1").with_workspace(ws.clone());
    let tool = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(root_scope))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();

    text_of(
        &tool
            .execute(
                json!({ "action": "init", "slug": "abs-paths", "request": "test abs normalization" }),
                tool_ctx("c-init"),
            )
            .await,
    );
    text_of(
        &tool
            .execute(json!({ "action": "approve_phase" }), tool_ctx("c-approve"))
            .await,
    );
    text_of(
        &tool
            .execute(
                json!({ "action": "assign_files", "agent_id": "worker-a", "files": ["src/owned.rs"] }),
                tool_ctx("c-assign-a"),
            )
            .await,
    );
    text_of(
        &tool
            .execute(
                json!({ "action": "assign_files", "agent_id": "worker-b", "files": ["src/other.rs"] }),
                tool_ctx("c-assign-b"),
            )
            .await,
    );

    let mut scope_a = AbiExecutionScope::root("sess-abs-1").with_workspace(ws.clone());
    scope_a.agent_id = Some("worker-a".to_string());
    let hook_a = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope_a))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .unwrap()
        .hook
        .clone();

    let mut scope_b = AbiExecutionScope::root("sess-abs-1").with_workspace(ws.clone());
    scope_b.agent_id = Some("worker-b".to_string());
    let hook_b = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope_b))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .unwrap()
        .hook
        .clone();

    let file_edit = ToolAnnotations {
        file_edit_hint: true,
        path_arg: Some("path".to_string()),
        ..Default::default()
    };

    // Owner allowed using workspace-absolute path.
    let mut call_owner = tool_call_payload(
        "edit",
        json!({ "path": format!("{ws_str}/src/../src/owned.rs") }),
        file_edit.clone(),
    );
    assert!(matches!(
        hook_a
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call_owner)
            .await
            .unwrap(),
        ToolGate::Allow
    ));

    // Non-owner blocked using workspace-absolute path.
    let mut call_non_owner = tool_call_payload(
        "write",
        json!({ "path": format!("{ws_str}/src/owned.rs") }),
        file_edit.clone(),
    );
    match hook_b
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call_non_owner)
        .await
        .unwrap()
    {
        ToolGate::DenyToModel { reason } => assert!(reason.contains("worker-a"), "{reason}"),
        other => panic!("expected DenyToModel for non-owner absolute path, got {other:?}"),
    }

    // Owned worker fails closed on out-of-workspace absolute path.
    let mut call_outside = tool_call_payload("write", json!({ "path": "/etc/passwd" }), file_edit);
    match hook_a
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call_outside)
        .await
        .unwrap()
    {
        ToolGate::DenyToModel { reason } => assert!(
            reason.contains("outside workspace") || reason.contains("unowned"),
            "{reason}"
        ),
        other => panic!("expected DenyToModel for out-of-workspace path, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_resets_on_session_switch_and_rehydrates_on_return() {
    let ui = Arc::new(FakeUiService::default());
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let (_dir, generation) = load_teamwork_with_services(ui, Arc::clone(&entries)).await;

    let scope_a = AbiExecutionScope::root("sess-tw-a");
    let scope_b = AbiExecutionScope::root("sess-tw-b");
    let tool = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            scope_a.clone(),
        ))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();

    text_of(
        &tool
            .execute(
                json!({ "action": "init", "slug": "proj-a", "request": "Session A work" }),
                tool_ctx("c-init-a"),
            )
            .await,
    );
    text_of(
        &tool
            .execute(
                json!({ "action": "approve_phase" }),
                tool_ctx("c-approve-a"),
            )
            .await,
    );
    text_of(
        &tool
            .execute(
                json!({ "action": "assign_files", "agent_id": "worker-a", "files": ["src/a.rs"] }),
                tool_ctx("c-assign-a"),
            )
            .await,
    );

    entries.lock().unwrap().insert(
        "sess-tw-a".to_string(),
        vec![json!({
            "type": "state",
            "key": "loom:teamwork:state",
            "revision": 3,
            "value": {
                "initialized": true,
                "phase": "execution",
                "slug": "proj-a",
                "project_dir": ".loom/teamwork/proj-a",
                "board_id": "teamwork-proj-a",
                "integrity_mode": "development",
                "template": "default",
                "allow_worker_write_bash": false,
                "approved_by": "user",
                "milestones": ["request"],
                "ownership": [
                    { "agent_id": "worker-a", "files": ["src/a.rs"] }
                ]
            }
        })],
    );

    // Switch to Session B -> module state must reset with zero leaked ownership or board_id.
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                session_id: Some("sess-tw-b".to_string()),
                reason: loom_ext::abi::SessionStartReason::Switch,
            },
            scope_b,
        ))
        .await
        .unwrap();
    let status_b = text_of(
        &tool
            .execute(json!({ "action": "status" }), tool_ctx("c-status-b"))
            .await,
    );
    assert_eq!(status_b["initialized"], false);
    assert!(status_b["board_id"].is_null(), "{status_b}");
    assert!(
        status_b["ownership"]
            .as_object()
            .is_none_or(|m| m.is_empty())
            || status_b["ownership"]
                .as_array()
                .is_some_and(|a| a.is_empty()),
        "{status_b}"
    );

    // Switch back to Session A -> persisted ownership and board_id rehydrate cleanly.
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                session_id: Some("sess-tw-a".to_string()),
                reason: loom_ext::abi::SessionStartReason::Switch,
            },
            scope_a,
        ))
        .await
        .unwrap();
    let status_a = text_of(
        &tool
            .execute(json!({ "action": "status" }), tool_ctx("c-status-a"))
            .await,
    );
    assert_eq!(status_a["initialized"], true);
    assert_eq!(status_a["phase"], "execution");
    assert_eq!(status_a["board_id"], "teamwork-proj-a");
    assert_eq!(status_a["ownership"]["worker-a"], json!(["src/a.rs"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_denies_sibling_prefix_traversal_and_invalid_agent_id() {
    let ui = Arc::new(FakeUiService::default());
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let (dir, generation) = load_teamwork_with_services(ui, entries).await;
    let ws = dir.path().join("my-workspace");
    fs::create_dir_all(&ws).unwrap();

    let root_scope = AbiExecutionScope::root("sess-trav-1").with_workspace(ws.clone());
    let tool = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(root_scope))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();

    text_of(
        &tool
            .execute(
                json!({ "action": "init", "slug": "trav-check", "request": "traversal guards" }),
                tool_ctx("c-init"),
            )
            .await,
    );
    text_of(
        &tool
            .execute(json!({ "action": "approve_phase" }), tool_ctx("c-approve"))
            .await,
    );

    // assign_files must reject path-traversal agent_id values.
    let bad_agent = err_of(
        &tool
            .execute(
                json!({
                    "action": "assign_files",
                    "agent_id": "../../../../src",
                    "files": ["src/owned.rs"]
                }),
                tool_ctx("c-bad-agent"),
            )
            .await,
    );
    assert!(
        bad_agent.contains("agent_id") || bad_agent.contains("invalid"),
        "expected invalid agent_id error, got: {bad_agent}"
    );

    text_of(
        &tool
            .execute(
                json!({ "action": "assign_files", "agent_id": "worker-a", "files": ["src/owned.rs"] }),
                tool_ctx("c-assign-a"),
            )
            .await,
    );

    let mut scope_unassigned = AbiExecutionScope::root("sess-trav-1").with_workspace(ws);
    scope_unassigned.agent_id = Some("worker-unassigned".to_string());
    let hook_unassigned = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            scope_unassigned,
        ))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .unwrap()
        .hook
        .clone();

    let file_edit = ToolAnnotations {
        file_edit_hint: true,
        path_arg: Some("path".to_string()),
        ..Default::default()
    };
    let mut call = tool_call_payload(
        "write",
        json!({ "path": "../my-workspace/src/owned.rs" }),
        file_edit,
    );
    match hook_unassigned
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
        .await
        .unwrap()
    {
        ToolGate::DenyToModel { reason } => {
            assert!(!reason.is_empty(), "expected non-empty deny reason");
        }
        other => {
            panic!("expected DenyToModel for unassigned ../<workspace>/<owned_file>, got {other:?}")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_rejects_or_sanitizes_poisoned_persisted_state_on_rehydrate() {
    let ui = Arc::new(FakeUiService::default());
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let (_dir, generation) = load_teamwork_with_services(ui, Arc::clone(&entries)).await;

    entries.lock().unwrap().insert(
        "sess-poisoned".to_string(),
        vec![json!({
            "type": "state",
            "key": "loom:teamwork:state",
            "revision": 1,
            "value": {
                "initialized": true,
                "phase": "bogus-phase",
                "slug": "poison",
                "project_dir": "../../etc/evil",
                "board_id": "teamwork-poison",
                "integrity_mode": "development",
                "template": "default",
                "allow_worker_write_bash": false,
                "milestones": ["request"],
                "ownership": [
                    { "agent_id": "../../../../src", "files": ["src/owned.rs"] }
                ]
            }
        })],
    );

    let scope = AbiExecutionScope::root("sess-poisoned");
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                session_id: Some("sess-poisoned".to_string()),
                reason: loom_ext::abi::SessionStartReason::Resume,
            },
            scope.clone(),
        ))
        .await
        .unwrap();

    let tool = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();
    let status = text_of(
        &tool
            .execute(json!({ "action": "status" }), tool_ctx("c-status-poison"))
            .await,
    );
    assert_ne!(status["phase"], "bogus-phase", "{status}");
    if let Some(proj_dir) = status["project_dir"].as_str() {
        assert!(
            !proj_dir.contains(".."),
            "poisoned project_dir leaked: {status}"
        );
    }
    if let Some(ownership) = status["ownership"].as_object() {
        assert!(
            !ownership.contains_key("../../../../src"),
            "poisoned agent_id leaked: {status}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teamwork_denies_root_clamped_absolute_and_relative_traversal_for_non_owner() {
    let ui = Arc::new(FakeUiService::default());
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let (dir, generation) = load_teamwork_with_services(ui, entries).await;
    let ws = dir.path().join("my-workspace");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let ws_without_slash = ws_str.trim_start_matches('/').to_string();
    let climb = "../".repeat(ws.components().count() + 2);

    let root_scope = AbiExecutionScope::root("sess-clamp-1").with_workspace(ws.clone());
    let tool = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(root_scope))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "teamwork")
        .unwrap()
        .tool
        .clone();

    text_of(
        &tool
            .execute(
                json!({ "action": "init", "slug": "clamp-check", "request": "root clamp guards" }),
                tool_ctx("c-init"),
            )
            .await,
    );
    text_of(
        &tool
            .execute(json!({ "action": "approve_phase" }), tool_ctx("c-approve"))
            .await,
    );
    text_of(
        &tool
            .execute(
                json!({ "action": "assign_files", "agent_id": "worker-a", "files": ["src/auth.rs"] }),
                tool_ctx("c-assign-a"),
            )
            .await,
    );

    let mut scope_unassigned = AbiExecutionScope::root("sess-clamp-1").with_workspace(ws);
    scope_unassigned.agent_id = Some("worker-unassigned".to_string());
    let hook_unassigned = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            scope_unassigned,
        ))
        .entries
        .iter()
        .flat_map(|e| e.hooks.iter())
        .next()
        .unwrap()
        .hook
        .clone();

    let file_edit = ToolAnnotations {
        file_edit_hint: true,
        path_arg: Some("path".to_string()),
        ..Default::default()
    };

    for candidate in [
        format!("/../{ws_without_slash}/src/auth.rs"),
        format!("{climb}{ws_without_slash}/src/auth.rs"),
    ] {
        let mut call = tool_call_payload("write", json!({ "path": candidate }), file_edit.clone());
        match hook_unassigned
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
            .await
            .unwrap()
        {
            ToolGate::DenyToModel { reason } => {
                assert!(
                    reason.contains("worker-a"),
                    "expected exclusive ownership denial for {candidate}, got: {reason}"
                );
            }
            other => {
                panic!("expected DenyToModel for root-clamped path `{candidate}`, got {other:?}")
            }
        }
    }
}
