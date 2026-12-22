//! End-to-end proof of a 3-runtime `CompositeExtensionHost` running Native Rust,
//! real Lua (`LuaRuntimeAdapter`), and real out-of-process JSON-RPC v2
//! (`RpcRuntimeAdapter`) inside a single `EmbeddedSession`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, ModelEvent,
    Tool, ToolAnnotations, ToolContext, ToolResult,
};
use loom_embed::{
    CompositeExtensionHost, EmbeddingBuilder, MemoryApiKeyStore, ModelCapabilities, ModelCatalog,
    ModelInfo, RuntimeConfig,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BusEnvelope, BusService, CommandContext,
    ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, SERVICE_BUS,
    SERVICE_INPUT_ADMISSION, SERVICE_SESSION_CONTROL, SERVICE_UI, ServiceCall, ServiceError,
    ServiceHandler, SessionStartReason, ToolContribution,
};
use loom_ext::{
    COMMAND_REGISTER, EVENT_PUBLISH, EVENT_SUBSCRIBE, HOOK_REGISTER, STATE_WRITE, TOOL_REGISTER,
    UI_REQUEST,
};
use loom_ext_host::{
    InMemoryExtensionSource, LazyBusService, NativeExtension, ScopedServiceRouter,
    StaticRustAdapter,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use loom_script::LuaRuntimeAdapter;
use loom_subagent::ChildExtensionIsolation;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

const VOICE_TTS_SERVICE: &str = "voice.tts";
const VOICE_SPEAK_CAP: &str = "voice:speak";
const VOICE_TRIGGER_SLOT: &str = "voice_triggers";

const RPC_V2_SCRIPT: &str = r#"
import json
import os
import queue
import sys
import threading

out_lock = threading.Lock()
pending_lock = threading.Lock()
pending = {}
next_id = 200
bus_log = os.environ.get("LOOM_TEST_BUS_LOG", "")

def append_log(path, obj):
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(obj) + "\n")
        fh.flush()

def send(msg):
    line = json.dumps(msg) + "\n"
    with out_lock:
        sys.stdout.write(line)
        sys.stdout.flush()

def invoke_host(method, params):
    global next_id
    q = queue.Queue(maxsize=1)
    with pending_lock:
        next_id += 1
        req_id = next_id
        pending[req_id] = q
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    return q.get(timeout=5.0)

def handle_tool(req_id, params):
    call_id = params.get("call_id", "")
    name = params.get("name", "")
    args = params.get("args") or {}
    if name == "rpc_speak":
        resp = invoke_host("service/invoke", {
            "service": "voice.tts",
            "method": "speak",
            "params": {"text": args.get("text", "")},
            "call_id": call_id,
        })
    elif name == "rpc_call_service":
        resp = invoke_host("service/invoke", {
            "service": args.get("service", ""),
            "method": args.get("method", ""),
            "params": args.get("params") or {},
            "call_id": call_id,
        })
    else:
        send({"jsonrpc": "2.0", "id": req_id, "error": {
            "code": -32601,
            "message": f"unknown tool {name}",
        }})
        return
    if "error" in resp:
        err = resp["error"]
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "content": err.get("message", "service error"),
            "is_error": True,
            "structured_output": {"service_error": err},
        }})
    else:
        res = resp.get("result")
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "content": json.dumps(res),
            "structured_output": res,
        }})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg:
        resp_id = msg.get("id")
        with pending_lock:
            q = pending.pop(resp_id, None)
        if q is not None:
            q.put(msg)
        continue
    method = msg["method"]
    params = msg.get("params") or {}
    if "id" not in msg:
        if method == "bus/deliver":
            append_log(bus_log, params)
        elif method == "shutdown":
            sys.exit(0)
        continue
    req_id = msg["id"]
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "protocol_version": 1,
            "api_version": 1,
            "tools": [
                {
                    "name": "rpc_speak",
                    "description": "Speak via host voice.tts from RPC",
                    "parameters": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"]
                    },
                    "read_only": False
                },
                {
                    "name": "rpc_call_service",
                    "description": "Invoke host service from RPC",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "service": {"type": "string"},
                            "method": {"type": "string"},
                            "params": {"type": "object"}
                        },
                        "required": ["service", "method"]
                    },
                    "read_only": False
                }
            ],
            "commands": [],
            "events": [],
            "hooks": [],
            "middlewares": [],
            "bus_topics": ["voice/state"],
            "custom_slots": {
                "voice_triggers": [{"phrase": "hey loom rpc", "source": "rpc"}]
            },
            "rpc_methods": []
        }})
    elif method == "tool/call":
        threading.Thread(target=handle_tool, args=(req_id, params), daemon=True).start()
    else:
        send({"jsonrpc": "2.0", "id": req_id, "error": {
            "code": -32601,
            "message": f"method not found: {method}",
        }})
"#;

const LUA_VOICE_SCRIPT: &str = r#"
local last_bus = nil

loom.bus.subscribe("voice/state", function(event, ctx)
  local payload = event.payload or {}
  last_bus = {
    topic = event.topic,
    generation = event.generation,
    phase = payload.phase,
  }
end)

loom.register_slot("voice_triggers", { phrase = "hey loom lua", source = "lua" })

loom.register_tool{
  name = "lua_speak",
  description = "Speak via host voice.tts service from isolated Lua",
  schema = {
    type = "object",
    properties = {
      text = { type = "string" },
    },
    required = { "text" },
  },
  read_only = false,
  execute = function(args, ctx)
    local out = ctx.invoke("voice.tts", "speak", { text = args.text })
    return loom.json.encode(out)
  end,
}

loom.register_tool{
  name = "lua_call_service",
  description = "Invoke an arbitrary host service from isolated Lua",
  schema = {
    type = "object",
    properties = {
      service = { type = "string" },
      method = { type = "string" },
      params = { type = "object" },
    },
    required = { "service", "method" },
  },
  read_only = false,
  execute = function(args, ctx)
    local out = ctx.invoke(args.service, args.method, args.params or {})
    return loom.json.encode(out)
  end,
}

loom.register_command{
  name = "lua_bus_state",
  description = "Return the last bus envelope delivered to lua-voice",
  execute = function()
    if last_bus == nil then
      return "none"
    end
    return loom.json.encode(last_bus)
  end,
}
"#;

const LUA_HOOK_SCRIPT: &str = r#"
loom.on("on_system_prompt", function(event, ctx)
  local sections = event.sections or {}
  sections[#sections + 1] = {
    id = "lua-isolated-hook",
    title = "Lua Hook",
    body = "lua-isolated-hook-marker",
  }
  return { sections = sections }
end)

loom.register_tool{
  name = "lua_note",
  description = "Return a note from isolated Lua",
  schema = {
    type = "object",
    properties = {
      text = { type = "string" },
    },
    required = { "text" },
  },
  read_only = true,
  annotations = {
    read_only_hint = true,
    destructive_hint = false,
    idempotent_hint = true,
    open_world_hint = false,
  },
  execute = function(args)
    return "note:" .. args.text
  end,
}
"#;

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "composite-model",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            pricing: None,
        },
    ));
    catalog
}

fn base_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("composite-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    }
}

fn memory_keys() -> Arc<MemoryApiKeyStore> {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "offline-key");
    keys
}

type SpokenRecord = (String, u64, String, String);

struct VoiceTtsService {
    spoken: Arc<Mutex<Vec<SpokenRecord>>>,
}

impl VoiceTtsService {
    fn new() -> Self {
        Self {
            spoken: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn calls(&self) -> Vec<SpokenRecord> {
        self.spoken.lock().unwrap().clone()
    }
}

#[async_trait]
impl ServiceHandler for VoiceTtsService {
    fn service_name(&self) -> &str {
        VOICE_TTS_SERVICE
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(VOICE_SPEAK_CAP)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let text = call
            .params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.spoken.lock().unwrap().push((
            call.extension_id.clone(),
            call.generation,
            call.scope.session_id.clone(),
            text.clone(),
        ));
        Ok(json!({
            "spoken": text,
            "extension_id": call.extension_id,
            "generation": call.generation,
            "session_id": call.scope.session_id,
        }))
    }
}

struct GatedStubService {
    name: &'static str,
    capability_by_method: Vec<(&'static str, &'static str)>,
}

#[async_trait]
impl ServiceHandler for GatedStubService {
    fn service_name(&self) -> &str {
        self.name
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        self.capability_by_method
            .iter()
            .find(|(m, _)| *m == method)
            .map(|(_, cap)| *cap)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true, "service": call.service, "method": call.method }))
    }
}

struct NativeSpeakTool {
    extension_id: String,
    generation: u64,
    scope: AbiExecutionScope,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl Tool for NativeSpeakTool {
    fn name(&self) -> &str {
        "native_speak"
    }

    fn description(&self) -> &str {
        "Speak via host voice.tts from native Rust"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        })
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let call = ServiceCall {
            extension_id: self.extension_id.clone(),
            generation: self.generation,
            scope: self.scope.clone(),
            cancel: ctx.cancel,
            service: VOICE_TTS_SERVICE.to_string(),
            method: "speak".to_string(),
            params: args,
        };
        match self.router.invoke(call).await {
            Ok(val) => ToolResult::text(val.to_string()),
            Err(err) => ToolResult::error(err.to_string()),
        }
    }
}

struct NativeVoiceExt {
    scope: AbiExecutionScope,
    bus_events: Arc<Mutex<Vec<BusEnvelope>>>,
}

#[async_trait]
impl NativeExtension for NativeVoiceExt {
    fn id(&self) -> &str {
        "native-voice"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("native-voice")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "native-voice".to_string(),
            name: "native-voice".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            runtime_config: json!({}),
            entry: None,
            description: Some("Native Rust voice extension".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                VOICE_SPEAK_CAP.to_string(),
            ],
            optional_requires: vec!["bus:publish".to_string()],
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(1, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new("native-voice", self.origin());
        contribution.tools.push(ToolContribution::new(
            self.origin(),
            Arc::new(NativeSpeakTool {
                extension_id: "native-voice".to_string(),
                generation,
                scope: self.scope.clone(),
                router,
            }),
        ));
        contribution.push_custom_slot(
            VOICE_TRIGGER_SLOT,
            json!({ "phrase": "hey loom native", "source": "native" }),
        );
        Ok(contribution)
    }

    async fn on_bus(
        &self,
        envelope: BusEnvelope,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.bus_events.lock().unwrap().push(envelope);
        Ok(())
    }
}

fn loom_hello_spec() -> ExtensionLoadSpec {
    let root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extensions/examples/loom-hello");
    assert!(
        root.join("main.lua").is_file(),
        "expected shipped loom-hello example at {}",
        root.display()
    );
    ExtensionLoadSpec {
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
            description: Some("Shipped loom-hello example".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                COMMAND_REGISTER.to_string(),
                STATE_WRITE.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                EVENT_PUBLISH.to_string(),
                UI_REQUEST.to_string(),
            ],
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(root),
        config: json!({}),
        consented_capabilities: None,
    }
}

fn lua_spec(id: &str, dir: &Path, script: &str, requires: Vec<&str>) -> ExtensionLoadSpec {
    let ext_dir = dir.join(id);
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("main.lua"), script).unwrap();
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some("main.lua".to_string()),
            description: None,
            requires: requires.into_iter().map(str::to_string).collect(),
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

fn rpc_spec(script_path: &Path, bus_log: &Path) -> ExtensionLoadSpec {
    let mut env = BTreeMap::new();
    env.insert(
        "LOOM_TEST_BUS_LOG".to_string(),
        bus_log.to_string_lossy().into_owned(),
    );
    ExtensionLoadSpec {
        id: "rpc-voice".to_string(),
        origin: ExtensionOrigin::extension("rpc-voice"),
        manifest: AbiManifest {
            id: "rpc-voice".to_string(),
            name: "rpc-voice".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": ["python3", "-u", script_path.to_string_lossy()],
                "env": env,
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 1000,
                    "max_stderr_line_bytes": 4096
                }
            }),
            entry: None,
            description: Some("RPC voice plugin".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                VOICE_SPEAK_CAP.to_string(),
            ],
            optional_requires: vec![
                "turn:request".to_string(),
                "ui:request".to_string(),
                "ui:descriptor".to_string(),
                "ui:resource".to_string(),
                "bus:publish".to_string(),
            ],
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

fn find_tool_result(events: &[AgentEvent], name: &str) -> (bool, String) {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error,
                ..
            } if tool_name == name => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                Some((*is_error, text))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing ToolExecutionEnd for `{name}`"))
}

#[tokio::test]
async fn three_runtime_composite_native_lua_hello_and_rpc_with_services_reload_and_isolation() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    let worktree = dir.path().join("child-wt");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();

    let rpc_script = dir.path().join("rpc_voice.py");
    let rpc_bus_log = dir.path().join("rpc_bus.jsonl");
    std::fs::write(&rpc_script, RPC_V2_SCRIPT).unwrap();

    let root_scope = AbiExecutionScope::root("three-runtime-session")
        .with_workspace(workspace.clone())
        .with_host_metadata("host_role", "voice-coordinator");

    let tts = Arc::new(VoiceTtsService::new());
    let bus = Arc::new(LazyBusService::new());
    let router = Arc::new(ScopedServiceRouter::new());
    router.set_scope_policy_resolver(Arc::new(|scope| {
        if scope.is_subagent() {
            ChildExtensionIsolation::child_scope_policy(false)
        } else {
            loom_ext::abi::ScopePolicy::root_unrestricted()
        }
    }));

    let native_ext = Arc::new(NativeVoiceExt {
        scope: root_scope.clone(),
        bus_events: Arc::new(Mutex::new(Vec::new())),
    });
    let static_adapter = Arc::new(StaticRustAdapter::new().with_extension(native_ext.clone()));
    let lua_adapter = Arc::new(LuaRuntimeAdapter::new());
    let rpc_adapter = Arc::new(
        RpcRuntimeAdapter::new()
            .with_default_scope(root_scope.clone())
            .with_workspace(&workspace),
    );

    let host_caps = [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        STATE_WRITE,
        EVENT_SUBSCRIBE,
        EVENT_PUBLISH,
        UI_REQUEST,
        VOICE_SPEAK_CAP,
        "session:control",
        "turn:request",
        "ui:descriptor",
        "ui:resource",
        "bus:publish",
    ];
    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(static_adapter.clone())
            .with_adapter(lua_adapter)
            .with_adapter(rpc_adapter)
            .with_capabilities(host_caps)
            .with_router(router.clone())
            .with_lazy_bus(bus.clone())
            .with_service(tts.clone())
            .with_service(Arc::new(GatedStubService {
                name: SERVICE_SESSION_CONTROL,
                capability_by_method: vec![("compact", "session:control")],
            }))
            .with_service(Arc::new(GatedStubService {
                name: SERVICE_INPUT_ADMISSION,
                capability_by_method: vec![("request_input", "turn:request")],
            }))
            .with_service(Arc::new(GatedStubService {
                name: SERVICE_UI,
                capability_by_method: vec![
                    ("show", "ui:request"),
                    ("set_descriptor", "ui:descriptor"),
                    ("declare_resource", "ui:resource"),
                ],
            }))
            .with_drain_timeout(Duration::from_secs(2))
            .build(),
    );

    let mut specs = static_adapter.extension_specs();
    specs.push(loom_hello_spec());
    specs.push(lua_spec(
        "lua-voice",
        dir.path(),
        LUA_VOICE_SCRIPT,
        vec![
            TOOL_REGISTER,
            COMMAND_REGISTER,
            EVENT_SUBSCRIBE,
            VOICE_SPEAK_CAP,
        ],
    ));
    specs.push(rpc_spec(&rpc_script, &rpc_bus_log));
    let source = InMemoryExtensionSource::new(specs);

    let gen1 = composite
        .load(&source, root_scope.clone())
        .await
        .expect("3-runtime load gen 1");
    assert_eq!(gen1.generation, 1);
    assert!(gen1.load_errors.is_empty(), "{:?}", gen1.load_errors);
    assert_eq!(
        composite
            .contributions()
            .custom_slot(VOICE_TRIGGER_SLOT)
            .len(),
        3,
        "expected custom_slot contributions from native, lua, and rpc"
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("t-native", "native_speak", json!({ "text": "native-hi" })),
            ContentBlock::tool_call("t-hello", "hello_echo", json!({ "name": "composite" })),
            ContentBlock::tool_call("t-lua", "lua_speak", json!({ "text": "lua-hi" })),
            ContentBlock::tool_call("t-rpc", "rpc_speak", json!({ "text": "rpc-hi" })),
            ContentBlock::tool_call(
                "t-lua-deny",
                "lua_call_service",
                json!({ "service": "session_control", "method": "compact", "params": {} }),
            ),
            ContentBlock::tool_call(
                "t-rpc-deny",
                "rpc_call_service",
                json!({ "service": "session_control", "method": "compact", "params": {} }),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "all runtimes completed",
        ))],
    ]));

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".composite-state")
        .with_config_dir(&config_dir)
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider)
        .with_composite_host(composite.clone())
        .build_session()
        .expect("3-runtime embedded session");

    let mut events = Vec::new();
    let reason = session
        .run_prompt_with_events("exercise all three runtimes", &mut |event| {
            events.push(event.clone());
        })
        .await
        .expect("3-runtime turn");
    assert_eq!(reason, AgentEndReason::Completed);

    let (native_err, native_text) = find_tool_result(&events, "native_speak");
    assert!(!native_err, "{native_text}");
    assert!(native_text.contains("native-hi"), "{native_text}");

    let (hello_err, hello_text) = find_tool_result(&events, "hello_echo");
    assert!(!hello_err, "{hello_text}");
    assert_eq!(hello_text, "hello, composite");

    let (lua_err, lua_text) = find_tool_result(&events, "lua_speak");
    assert!(!lua_err, "{lua_text}");
    assert!(lua_text.contains("lua-hi"), "{lua_text}");

    let (rpc_err, rpc_text) = find_tool_result(&events, "rpc_speak");
    assert!(!rpc_err, "{rpc_text}");
    assert!(rpc_text.contains("rpc-hi"), "{rpc_text}");

    // Both Lua and RPC must fail closed on ungranted session_control capability.
    let (lua_deny_err, lua_deny_text) = find_tool_result(&events, "lua_call_service");
    assert!(
        lua_deny_err,
        "lua ungranted call must fail: {lua_deny_text}"
    );
    assert!(
        lua_deny_text.contains("session:control") || lua_deny_text.contains("capability"),
        "{lua_deny_text}"
    );

    let (rpc_deny_err, rpc_deny_text) = find_tool_result(&events, "rpc_call_service");
    assert!(
        rpc_deny_err,
        "rpc ungranted call must fail: {rpc_deny_text}"
    );
    assert!(
        rpc_deny_text.contains("session:control") || rpc_deny_text.contains("capability"),
        "{rpc_deny_text}"
    );

    let tts_calls = tts.calls();
    assert_eq!(tts_calls.len(), 3, "{tts_calls:?}");
    assert!(tts_calls.iter().any(|(ext, generation, _, text)| {
        ext == "native-voice" && *generation == 1 && text == "native-hi"
    }));
    assert!(tts_calls.iter().any(|(ext, generation, _, text)| {
        ext == "lua-voice" && *generation == 1 && text == "lua-hi"
    }));
    assert!(tts_calls.iter().any(|(ext, generation, _, text)| {
        ext == "rpc-voice" && *generation == 1 && text == "rpc-hi"
    }));

    // Publish on gen 1 and reload to gen 2; confirm bus delivery drains to gen 1.
    router
        .invoke(ServiceCall {
            extension_id: "native-voice".to_string(),
            generation: 1,
            scope: root_scope.clone(),
            cancel: CancellationToken::new(),
            service: SERVICE_BUS.to_string(),
            method: "publish".to_string(),
            params: json!({
                "topic": "voice/state",
                "payload": { "phase": "drain-check" }
            }),
        })
        .await
        .expect("publish bus event on gen 1");

    // Drain gen-1 bus deliveries directly so Lua's gen-1 handler state can be
    // inspected before reload replaces the active VM.
    bus.drain(1, Duration::from_secs(2))
        .await
        .expect("drain gen 1");

    let lua_bus_cmd = composite
        .contributions()
        .commands()
        .find(|cmd| cmd.spec().name == "lua_bus_state")
        .cloned()
        .expect("lua_bus_state command");
    let lua_bus_out = lua_bus_cmd
        .execute(
            "",
            CommandContext {
                scope: root_scope.clone(),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect("lua_bus_state executes");
    assert!(
        lua_bus_out
            .output
            .as_deref()
            .unwrap_or_default()
            .contains("drain-check"),
        "expected lua-voice to receive gen-1 bus event: {lua_bus_out:?}"
    );

    let gen2 = composite
        .reload(&source, root_scope.clone(), SessionStartReason::Reload)
        .await
        .expect("3-phase reload to gen 2");
    assert_eq!(gen2.generation, 2);
    assert!(gen2.load_errors.is_empty(), "{:?}", gen2.load_errors);

    let native_bus = native_ext.bus_events.lock().unwrap().clone();
    assert_eq!(native_bus.len(), 1);
    assert_eq!(native_bus[0].generation, 1);
    assert_eq!(native_bus[0].payload["phase"], json!("drain-check"));

    let rpc_bus_text = std::fs::read_to_string(&rpc_bus_log).unwrap_or_default();
    assert!(
        rpc_bus_text.contains("drain-check"),
        "expected RPC plugin to receive drained gen-1 bus event: {rpc_bus_text:?}"
    );

    // Subagent isolation across runtimes using ChildExtensionIsolation.
    let child_scope = ChildExtensionIsolation::derive_child_scope(
        &root_scope,
        "child-wt-1",
        Some(worktree.clone()),
    );
    assert_eq!(child_scope.workspace.as_deref(), Some(worktree.as_path()));
    assert_eq!(
        child_scope.parent_session_id.as_deref(),
        Some("three-runtime-session")
    );
    assert!(child_scope.host_metadata.is_empty());

    let child_policy = ChildExtensionIsolation::child_scope_policy(false);
    assert!(!child_policy.is_allowed("session:control"));
    assert!(!child_policy.is_allowed("event:publish"));
    for (service, method, expected_cap) in [
        (SERVICE_INPUT_ADMISSION, "request_input", "turn:request"),
        (SERVICE_UI, "show", "ui:request"),
        (SERVICE_UI, "set_descriptor", "ui:descriptor"),
        (SERVICE_UI, "declare_resource", "ui:resource"),
        (SERVICE_BUS, "publish", "bus:publish"),
    ] {
        let err = router
            .invoke(ServiceCall {
                extension_id: "rpc-voice".to_string(),
                generation: 2,
                scope: child_scope.clone(),
                cancel: CancellationToken::new(),
                service: service.to_string(),
                method: method.to_string(),
                params: json!({}),
            })
            .await
            .expect_err("child scope must fail closed");
        match err {
            ServiceError::ScopeDenied { capability, .. } => {
                assert_eq!(capability, expected_cap);
            }
            other => panic!("expected ScopeDenied({expected_cap}), got {other:?}"),
        }
    }

    let child_tts = router
        .invoke(ServiceCall {
            extension_id: "rpc-voice".to_string(),
            generation: 2,
            scope: child_scope,
            cancel: CancellationToken::new(),
            service: VOICE_TTS_SERVICE.to_string(),
            method: "speak".to_string(),
            params: json!({ "text": "child-ok" }),
        })
        .await
        .expect("allowed custom service succeeds for child scope");
    assert_eq!(child_tts["session_id"], json!("child-wt-1"));

    composite.shutdown(root_scope).await.expect("shutdown");
}

#[tokio::test]
async fn lua_adapter_isolated_tool_and_hook_in_composite_session() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let scope = AbiExecutionScope::root("lua-hook-session").with_workspace(workspace.clone());
    let lua_adapter = Arc::new(LuaRuntimeAdapter::new());
    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(lua_adapter)
            .with_capabilities([TOOL_REGISTER, HOOK_REGISTER])
            .build(),
    );
    let source = InMemoryExtensionSource::new(vec![lua_spec(
        "lua-hook-ext",
        dir.path(),
        LUA_HOOK_SCRIPT,
        vec![TOOL_REGISTER, HOOK_REGISTER],
    )]);
    let report = composite
        .load(&source, scope.clone())
        .await
        .expect("load lua hook ext");
    assert_eq!(report.generation, 1);
    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c-note", "lua_note", json!({ "text": "ok" })),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".lua-hook-state")
        .with_config_dir(&config_dir)
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider.clone())
        .with_composite_host(composite.clone())
        .build_session()
        .expect("lua hook session");

    let mut events = Vec::new();
    let reason = session
        .run_prompt_with_events("run lua hook and tool", &mut |event| {
            events.push(event.clone());
        })
        .await
        .expect("turn succeeds");
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(
        system.contains("lua-isolated-hook-marker"),
        "expected Lua on_system_prompt marker in system prompt: {system}"
    );
    let (is_err, text) = find_tool_result(&events, "lua_note");
    assert!(!is_err);
    assert_eq!(text, "note:ok");

    composite.shutdown(scope).await.expect("shutdown");
}
