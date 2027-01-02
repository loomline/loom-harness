use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_collab::{MemoryBoardStore, SharedBoardService};
use loom_core::{CancellationToken, ContentBlock, ToolContext};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BOARD_READ, BOARD_WRITE, COMMAND_REGISTER,
    EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin, LifecycleEvent, RuntimeAdapter,
    SERVICE_SESSION_LOG, SESSION_READ, STATE_WRITE, SUBAGENT_CONTROL, SUBAGENT_REGISTER,
    ServiceCall, ServiceError, ServiceHandler, TIMER_SCHEDULE, TOOL_REGISTER,
};
use loom_ext_host::{LazyTimerService, ScopedServiceRouter};
use loom_runtime::{RuntimeBoardService, RuntimeSubagentService, SubagentControlPort};
use loom_script::LuaRuntimeAdapter;
use serde_json::{Value, json};
use tempfile::tempdir;

const SWARM_MAIN_LUA: &str = include_str!("../../../../extensions/loom-swarm/main.lua");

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
struct StubSubagentPort;

#[async_trait]
impl SubagentControlPort for StubSubagentPort {
    async fn spawn(
        &self,
        _scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("child");
        Ok(json!({ "child_session_id": format!("sess-{name}") }))
    }

    async fn send_message(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
        Ok(json!({ "delivered": true }))
    }

    async fn stop(
        &self,
        _scope: &AbiExecutionScope,
        _params: Value,
    ) -> Result<Value, ServiceError> {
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
        _params: Value,
    ) -> Result<Value, ServiceError> {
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
        let list = self
            .entries
            .lock()
            .unwrap()
            .get(&call.scope.session_id)
            .cloned()
            .unwrap_or_default();
        Ok(json!({ "entries": list }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_resets_on_session_switch_and_rehydrates_on_return() {
    let dir = tempdir().unwrap();
    let ext_dir = dir.path().join("loom-swarm");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("main.lua"), SWARM_MAIN_LUA).unwrap();

    let board_service = Arc::new(SharedBoardService::new(Arc::new(MemoryBoardStore::new())));
    let timer_service = Arc::new(LazyTimerService::new());
    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(RuntimeBoardService::new(board_service)));
    router.register_service(timer_service);
    router.register_service(Arc::new(RuntimeSubagentService::with_port(Arc::new(
        StubSubagentPort,
    ))));

    let entries_by_session: Arc<Mutex<HashMap<String, Vec<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    router.register_service(Arc::new(ScopedSessionReadService {
        entries: Arc::clone(&entries_by_session),
    }));

    let caps = swarm_caps();
    let mut grants = HashMap::new();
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
        config: json!({ "monitor_enabled": false }),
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
    assert!(generation.load_errors().is_empty());

    let scope_a = AbiExecutionScope::root("sess-a");
    let scope_b = AbiExecutionScope::root("sess-b");
    let tool_a = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            scope_a.clone(),
        ))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "swarm")
        .unwrap()
        .tool
        .clone();

    let add_a = text_of(
        &tool_a
            .execute(
                json!({ "action": "add", "name": "alpha", "n": 2, "brief": "A work" }),
                swarm_tool_ctx("c-add-a"),
            )
            .await,
    );
    let board_a = add_a["board_id"].as_str().unwrap().to_string();
    assert_eq!(add_a["worker_count"], 2);
    entries_by_session.lock().unwrap().insert(
        "sess-a".to_string(),
        vec![json!({
            "type": "state",
            "key": "loom:swarm:state",
            "revision": 1,
            "value": {
                "title": "swarm-a",
                "board_id": board_a,
                "members": [
                    { "name": "alpha-1", "role": "worker", "definition": "swarm-worker", "child_session_id": "sess-alpha-1", "status": "waiting", "group": "alpha" },
                    { "name": "alpha-2", "role": "worker", "definition": "swarm-worker", "child_session_id": "sess-alpha-2", "status": "waiting", "group": "alpha" },
                ],
                "groups": { "alpha": ["alpha-1", "alpha-2"] },
            }
        })],
    );

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                session_id: Some("sess-b".to_string()),
                reason: loom_ext::abi::SessionStartReason::Switch,
            },
            scope_b.clone(),
        ))
        .await
        .unwrap();
    let tool_b = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope_b))
        .entries
        .iter()
        .flat_map(|item| item.tools.iter())
        .find(|tc| tc.tool.name() == "swarm")
        .unwrap()
        .tool
        .clone();
    let status_b = text_of(
        &tool_b
            .execute(json!({ "action": "status" }), swarm_tool_ctx("c-status-b"))
            .await,
    );
    assert_eq!(status_b["board_id"], "swarm-sess-b");
    assert_eq!(status_b["worker_count"], 0);
    assert!(
        status_b["members"].as_array().is_some_and(Vec::is_empty)
            || status_b["members"]
                .as_object()
                .is_some_and(|m| m.is_empty()),
        "expected empty members after session switch, got: {status_b}"
    );

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                session_id: Some("sess-a".to_string()),
                reason: loom_ext::abi::SessionStartReason::Switch,
            },
            scope_a,
        ))
        .await
        .unwrap();
    let status_a = text_of(
        &tool_a
            .execute(json!({ "action": "status" }), swarm_tool_ctx("c-status-a"))
            .await,
    );
    assert_eq!(status_a["board_id"], board_a);
    assert_eq!(status_a["worker_count"], 2);
    assert_eq!(status_a["members"].as_array().unwrap().len(), 2);

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_sanitizes_poisoned_board_id_on_session_start_rehydration() {
    let dir = tempdir().unwrap();
    let ext_dir = dir.path().join("loom-swarm");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("main.lua"), SWARM_MAIN_LUA).unwrap();

    let board_service = Arc::new(SharedBoardService::new(Arc::new(MemoryBoardStore::new())));
    let timer_service = Arc::new(LazyTimerService::new());
    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(RuntimeBoardService::new(board_service)));
    router.register_service(timer_service);
    router.register_service(Arc::new(RuntimeSubagentService::with_port(Arc::new(
        StubSubagentPort,
    ))));

    let entries_by_session: Arc<Mutex<HashMap<String, Vec<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    entries_by_session.lock().unwrap().insert(
        "sess-poison".to_string(),
        vec![json!({
            "type": "state",
            "key": "loom:swarm:state",
            "revision": 1,
            "value": {
                "title": "swarm-poison",
                "board_id": "../../other/board!@#",
                "members": [],
                "groups": {},
            }
        })],
    );
    router.register_service(Arc::new(ScopedSessionReadService {
        entries: Arc::clone(&entries_by_session),
    }));

    let caps = swarm_caps();
    let mut grants = HashMap::new();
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
        config: json!({ "monitor_enabled": false }),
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
    assert!(generation.load_errors().is_empty());

    let scope = AbiExecutionScope::root("sess-poison");
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                session_id: Some("sess-poison".to_string()),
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
        .find(|tc| tc.tool.name() == "swarm")
        .unwrap()
        .tool
        .clone();
    let status = text_of(
        &tool
            .execute(json!({ "action": "status" }), swarm_tool_ctx("c-status"))
            .await,
    );
    let board_id = status["board_id"].as_str().unwrap();
    assert!(
        board_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'),
        "expected sanitized board_id, got: {board_id}"
    );
    assert!(!board_id.contains(".."), "{board_id}");
    assert!(!board_id.contains('/'), "{board_id}");

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}
