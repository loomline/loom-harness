use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, ToolContext, validate_tool_arguments};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BusEnvelope, COMMAND_REGISTER, CommandContext,
    EVENT_PUBLISH, EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER,
    HostServiceRouter, LifecycleEvent, RuntimeAdapter, STATE_WRITE, ServiceCall, ServiceError,
    SessionStartReason, TOOL_REGISTER, UI_REQUEST,
};
use loom_script::LuaRuntimeAdapter;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
struct RecordedCall {
    extension_id: String,
    generation: u64,
    service: String,
    method: String,
    params: Value,
}

#[derive(Default)]
struct RecordingRouter {
    calls: Mutex<Vec<RecordedCall>>,
}

impl RecordingRouter {
    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl HostServiceRouter for RecordingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push(RecordedCall {
            extension_id: call.extension_id.clone(),
            generation: call.generation,
            service: call.service.clone(),
            method: call.method.clone(),
            params: call.params.clone(),
        });
        Ok(json!({
            "ok": true,
            "service": call.service,
            "method": call.method,
            "params": call.params,
        }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec![
            "voice.tts".to_string(),
            "nested_tool".to_string(),
            "bus".to_string(),
        ]
    }
}

fn default_caps() -> BTreeSet<String> {
    [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        HOOK_REGISTER,
        EVENT_SUBSCRIBE,
        EVENT_PUBLISH,
        STATE_WRITE,
        UI_REQUEST,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn make_spec(id: &str, dir: &Path, entry: &str, script: &str) -> ExtensionLoadSpec {
    let ext_dir = dir.join(id);
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join(entry), script).unwrap();
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some(entry.to_string()),
            description: None,
            requires: default_caps().into_iter().collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: json!({}),
        consented_capabilities: None,
    }
}

fn tool_ctx(name: &str, cancel: CancellationToken) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel,
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

#[tokio::test]
async fn extensions_run_in_isolated_vms() {
    let dir = tempfile::tempdir().unwrap();
    let spec_a = make_spec(
        "ext_a",
        dir.path(),
        "main.lua",
        r#"
_G.shared = 1
loom.register_tool{
  name = "clobber",
  execute = function()
    _G.shared = 999
    loom = nil
    return "clobbered"
  end,
}
"#,
    );
    let spec_b = make_spec(
        "ext_b",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{
  name = "inspect",
  execute = function()
    return loom.json.encode({
      has_loom = type(loom) == "table",
      shared = _G.shared == nil and "nil" or tostring(_G.shared),
    })
  end,
}
"#,
    );

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec_a, spec_b],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let clobber = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "clobber")
        .unwrap()
        .tool
        .clone();
    let inspect = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "inspect")
        .unwrap()
        .tool
        .clone();

    let res_a = clobber
        .execute(json!({}), tool_ctx("clobber", CancellationToken::new()))
        .await;
    assert_eq!(text_of(&res_a), "clobbered");

    let res_b = inspect
        .execute(json!({}), tool_ctx("inspect", CancellationToken::new()))
        .await;
    let decoded: Value = serde_json::from_str(&text_of(&res_b)).unwrap();
    assert_eq!(decoded, json!({ "has_loom": true, "shared": "nil" }));

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn cancellation_token_aborts_infinite_lua_loop_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "spinner",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{
  name = "spin",
  execute = function()
    while true do end
  end,
}
"#,
    );
    let adapter = LuaRuntimeAdapter::new().with_callback_timeout(Duration::from_secs(30));
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    let spin = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "spin")
        .unwrap()
        .tool
        .clone();

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let start = Instant::now();
    let result = spin.execute(json!({}), tool_ctx("spin", cancel)).await;
    let elapsed = start.elapsed();
    assert!(
        result.is_error,
        "expected cancelled error result, got {result:?}"
    );
    assert!(
        text_of(&result).contains("cancelled"),
        "expected cancelled message, got {}",
        text_of(&result)
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "cancellation took too long: {elapsed:?}"
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn json_encode_decode_round_trips_in_isolated_vms() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
loom.register_tool{
  name = "roundtrip",
  execute = function()
    local encoded = loom.json.encode({ a = 1, b = { "x", "y" }, ok = true })
    local decoded = loom.json.decode(encoded)
    return loom.json.encode({ a = decoded.a, first = decoded.b[1], second = decoded.b[2], ok = decoded.ok })
  end,
}
"#;
    let spec = make_spec("json_ext", dir.path(), "main.lua", script);
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    assert!(generation.load_errors().is_empty());
    let tool = generation
        .contributions()
        .tools()
        .next()
        .unwrap()
        .tool
        .clone();
    let res = tool
        .execute(json!({}), tool_ctx("roundtrip", CancellationToken::new()))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&text_of(&res)).unwrap(),
        json!({ "a": 1, "first": "x", "second": "y", "ok": true })
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn loom_hello_example_loads_and_executes_with_normalized_required() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let hello_dir = manifest_dir
        .join("../../extensions/examples/loom-hello")
        .canonicalize()
        .unwrap();
    let spec = ExtensionLoadSpec {
        id: "loom-hello".to_string(),
        origin: ExtensionOrigin::extension("loom-hello"),
        manifest: AbiManifest {
            id: "loom-hello".to_string(),
            name: "loom-hello".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some("main.lua".to_string()),
            description: None,
            requires: default_caps().into_iter().collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(hello_dir),
        config: json!({}),
        consented_capabilities: None,
    };

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let echo = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "hello_echo")
        .expect("hello_echo tool registered")
        .tool
        .clone();

    let params = echo.parameters();
    assert_eq!(params.get("required"), Some(&json!([])));
    let validated = validate_tool_arguments("hello_echo", &params, json!({ "name": "loom" }))
        .expect("normalized schema should validate");
    let res = echo
        .execute(validated, tool_ctx("hello_echo", CancellationToken::new()))
        .await;
    assert!(!res.is_error, "{}", text_of(&res));
    assert_eq!(text_of(&res), "hello, loom");
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn read_only_consistency_enforced_in_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let conflict_spec = make_spec(
        "conflict",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{
  name = "bad_ro",
  read_only = true,
  annotations = { read_only_hint = false },
  execute = function() return "no" end,
}
"#,
    );
    let default_spec = make_spec(
        "default_ro",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{
  name = "ro_tool",
  read_only = true,
  execute = function() return "yes" end,
}
"#,
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![conflict_spec, default_spec],
            default_caps(),
            router,
        ))
        .await
        .unwrap();

    assert_eq!(generation.load_errors().len(), 1);
    assert_eq!(generation.load_errors()[0].extension_id, "conflict");
    assert!(
        generation.load_errors()[0]
            .message
            .contains("read_only_hint"),
        "{}",
        generation.load_errors()[0].message
    );
    let tools: Vec<_> = generation.contributions().tools().collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].tool.name(), "ro_tool");
    assert!(tools[0].tool.is_read_only());
    assert!(tools[0].tool.annotations().read_only_hint);
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn ctx_invoke_routes_through_host_service_router() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "voice_ext",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{
  name = "speak",
  execute = function(args, ctx)
    local out = ctx.invoke("voice.tts", "speak", { text = args.text })
    return loom.json.encode(out)
  end,
}
loom.register_slot("voice.hints", { wake_word = "loom" })
"#,
    );
    let router = Arc::new(RecordingRouter::default());
    let router_dyn: Arc<dyn HostServiceRouter> = router.clone();
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            7,
            vec![spec],
            default_caps(),
            router_dyn,
        ))
        .await
        .unwrap();
    assert!(generation.load_errors().is_empty());
    assert_eq!(
        generation.contributions().custom_slot("voice.hints"),
        vec![&json!({ "wake_word": "loom" })]
    );
    let speak = generation
        .contributions()
        .tools()
        .next()
        .unwrap()
        .tool
        .clone();
    let res = speak
        .execute(
            json!({ "text": "hi" }),
            tool_ctx("speak", CancellationToken::new()),
        )
        .await;
    assert!(!res.is_error, "{}", text_of(&res));
    let recorded = router.calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].extension_id, "voice_ext");
    assert_eq!(recorded[0].generation, 7);
    assert_eq!(recorded[0].service, "voice.tts");
    assert_eq!(recorded[0].method, "speak");
    assert_eq!(recorded[0].params, json!({ "text": "hi" }));
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_script_only_in_load_errors_never_in_contributions() {
    let dir = tempfile::tempdir().unwrap();
    let broken = make_spec(
        "broken",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{ name = "before_err", execute = function() return "x" end }
error("boom")
"#,
    );
    let good = make_spec(
        "good",
        dir.path(),
        "main.lua",
        r#"
loom.register_tool{ name = "ok_tool", execute = function() return "ok" end }
"#,
    );
    let adapter = LuaRuntimeAdapter::new();

    let preview = adapter
        .preview(&[broken.clone(), good.clone()], &default_caps())
        .await
        .unwrap();
    assert_eq!(preview.load_errors.len(), 1);
    assert_eq!(preview.load_errors[0].extension_id, "broken");
    let preview_tools: Vec<_> = preview
        .contributions
        .tools()
        .map(|t| t.tool.name().to_string())
        .collect();
    assert_eq!(preview_tools, vec!["ok_tool".to_string()]);

    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![broken, good],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    assert_eq!(generation.load_errors()[0].extension_id, "broken");
    let live_tools: Vec<_> = generation
        .contributions()
        .tools()
        .map(|t| t.tool.name().to_string())
        .collect();
    assert_eq!(live_tools, vec!["ok_tool".to_string()]);
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn post_mutation_lifecycle_events_and_bus_fire_handlers() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "events_ext",
        dir.path(),
        "main.lua",
        r#"
local seen = {}
loom.on("session_start", function(ev) seen[#seen + 1] = "start:" .. ev.reason end)
loom.on("session_forked", function(ev) seen[#seen + 1] = "fork:" .. ev.new_session_id end)
loom.on("session_tree_navigated", function(ev) seen[#seen + 1] = "tree:" .. ev.leaf_id end)
loom.on("agent_settled", function() seen[#seen + 1] = "settled" end)
loom.on("session_shutdown", function() seen[#seen + 1] = "shutdown" end)
loom.bus.subscribe("demo/ping", function(ev) seen[#seen + 1] = "bus:" .. ev.payload.msg end)
loom.register_command{
  name = "seen",
  description = "Report seen lifecycle events",
  output_mode = "display",
  execute = function() return loom.json.encode(seen) end,
}
"#,
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let scope = AbiExecutionScope::root("sess-1");
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                session_id: Some(scope.session_id.clone()),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionForked {
                new_session_id: "sess-fork-2".to_string(),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionTreeNavigated {
                leaf_id: "leaf-42".to_string(),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::AgentSettled {
                branch: None,
                reason: None,
                error: None,
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_bus(loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
            topic: "demo/ping".to_string(),
            payload: json!({ "msg": "pong" }),
            sender: "other".to_string(),
            generation: 1,
            scope: scope.clone(),
        }))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionShutdown {
                reason: loom_ext::abi::SessionShutdownReason::Shutdown,
            },
            scope.clone(),
        ))
        .await
        .unwrap();

    let cmd = generation
        .contributions()
        .commands()
        .next()
        .unwrap()
        .clone();
    let outcome = cmd
        .execute(
            "",
            CommandContext {
                scope,
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    let events: Value = serde_json::from_str(outcome.output.as_deref().unwrap()).unwrap();
    assert_eq!(
        events,
        json!([
            "start:initial",
            "fork:sess-fork-2",
            "tree:leaf-42",
            "settled",
            "bus:pong",
            "shutdown",
        ])
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn resource_discovery_accepts_empty_tables() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "res_ext",
        dir.path(),
        "main.lua",
        r#"
loom.on("resource_discovery", function()
  return { skills = {}, prompts = {}, themes = {} }
end)
"#,
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            default_caps(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let hook = generation
        .contributions()
        .resource_discovery_hooks()
        .next()
        .expect("resource_discovery hook registered")
        .clone();
    let discovered = hook
        .discover(
            json!({
                "workspace": dir.path().to_string_lossy(),
                "config_dir": dir.path().join(".loom").to_string_lossy(),
                "project_trusted": true,
            }),
            &AbiExecutionScope::root("sess-1"),
        )
        .await
        .expect("empty Lua tables should normalize to empty arrays");
    assert_eq!(discovered["skills"], json!([]));
    assert_eq!(discovered["prompts"], json!([]));
    assert_eq!(discovered["themes"], json!([]));
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
