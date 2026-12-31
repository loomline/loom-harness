//! End-to-end microkernel secondary-host proofs without `loom-coding-agent` or
//! `loom-script`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::BackendRequest;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, ModelEvent,
    PermissionMode, Tool, ToolAnnotations, ToolContext, ToolResult,
};
use loom_embed::{
    EmbeddingBuilder, ExtensionHostOption, MemoryApiKeyStore, ModelCapabilities, ModelCatalog,
    ModelInfo, RuntimeConfig,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BusEnvelope, COMMAND_REGISTER,
    CallLeaseClaims, EVENT_PUBLISH, EVENT_SUBSCRIBE, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HostCapabilities, HostServiceRouter, LifecycleEvent, SERVICE_BUS,
    SERVICE_INPUT_ADMISSION, SERVICE_SESSION_CONTROL, SERVICE_UI, ServiceCall, ServiceError,
    ServiceHandler, SessionStartReason, TOOL_REGISTER,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, LazyBusService, NativeExtension,
    ScopedServiceRouter, StaticRustAdapter,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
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
next_id = 100
bus_log = os.environ.get("LOOM_TEST_BUS_LOG", "")
lifecycle_log = os.environ.get("LOOM_TEST_LIFECYCLE_LOG", "")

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
    call_lease = params.get("call_lease")
    name = params.get("name", "")
    args = params.get("args") or {}
    if name == "rpc_speak":
        resp = invoke_host("service/invoke", {
            "service": "voice.tts",
            "method": "speak",
            "params": {"text": args.get("text", "")},
            "call_id": call_id,
            "call_lease": call_lease,
        })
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
    elif name == "rpc_call_service":
        resp = invoke_host("service/invoke", {
            "service": args.get("service", ""),
            "method": args.get("method", ""),
            "params": args.get("params") or {},
            "call_id": call_id,
            "call_lease": call_lease,
        })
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
    else:
        send({"jsonrpc": "2.0", "id": req_id, "error": {
            "code": -32601,
            "message": f"unknown tool {name}",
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
        elif method == "lifecycle/notify":
            append_log(lifecycle_log, params)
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
                    "description": "Speak via host voice.tts service from RPC",
                    "parameters": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"]
                    },
                    "read_only": False
                },
                {
                    "name": "rpc_call_service",
                    "description": "Invoke an arbitrary host service from RPC",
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

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "voice-model",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

fn base_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("voice-model".to_string()),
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
        "Speak text via host voice.tts service"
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
            lease: None,
        };
        match self.router.invoke(call).await {
            Ok(value) => ToolResult::text(value.to_string()),
            Err(error) => ToolResult::error(error.to_string()),
        }
    }
}

struct VoiceNativeExtension {
    id: String,
    scope: AbiExecutionScope,
    bus_events: Arc<Mutex<Vec<BusEnvelope>>>,
    lifecycle_events: Arc<Mutex<Vec<(u64, LifecycleEvent)>>>,
}

impl VoiceNativeExtension {
    fn new(id: impl Into<String>, scope: AbiExecutionScope) -> Self {
        Self {
            id: id.into(),
            scope,
            bus_events: Arc::new(Mutex::new(Vec::new())),
            lifecycle_events: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl NativeExtension for VoiceNativeExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: self.id.clone(),
            name: self.id.clone(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            runtime_config: json!({}),
            entry: None,
            description: Some("Voice native extension".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                VOICE_SPEAK_CAP.to_string(),
            ],
            optional_requires: vec!["event:publish".to_string()],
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
        let mut contribution = ExtensionContribution::new(&self.id, self.origin());
        contribution
            .tools
            .push(loom_ext::abi::ToolContribution::new(
                self.origin(),
                Arc::new(NativeSpeakTool {
                    extension_id: self.id.clone(),
                    generation,
                    scope: self.scope.clone(),
                    router,
                }),
            ));
        contribution.push_custom_slot(
            VOICE_TRIGGER_SLOT,
            json!({ "phrase": "hey loom", "source": "native" }),
        );
        Ok(contribution)
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        _scope: AbiExecutionScope,
        generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.lifecycle_events
            .lock()
            .unwrap()
            .push((generation, event));
        Ok(())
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

fn rpc_spec(
    script_path: &std::path::Path,
    bus_log: &std::path::Path,
    lc_log: &std::path::Path,
) -> ExtensionLoadSpec {
    let mut env = BTreeMap::new();
    env.insert(
        "LOOM_TEST_BUS_LOG".to_string(),
        bus_log.to_string_lossy().into_owned(),
    );
    env.insert(
        "LOOM_TEST_LIFECYCLE_LOG".to_string(),
        lc_log.to_string_lossy().into_owned(),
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
                COMMAND_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                VOICE_SPEAK_CAP.to_string(),
            ],
            optional_requires: vec![
                "session:control".to_string(),
                "turn:request".to_string(),
                "ui:request".to_string(),
                "ui:descriptor".to_string(),
                "ui:resource".to_string(),
                "event:publish".to_string(),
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

fn tool_texts(events: &[AgentEvent], expected_tool: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error: false,
                ..
            } if tool_name == expected_tool => Some(
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn zero_extension_workspace_less_in_memory_host() {
    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("hello from memory"),
    )]]));

    let builder = EmbeddingBuilder::in_memory()
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(store.clone())
        .with_blob_store(blobs)
        .with_api_key_store(memory_keys())
        .with_provider(provider);

    assert!(builder.is_in_memory());
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Disabled
    ));

    let mut session = builder.build_session().expect("in-memory session");
    assert!(session.workspace().as_os_str().is_empty());
    assert!(session.session().extension_controller().is_none());
    assert!(session.session().composite_host().is_none());

    let reason = session.run_prompt("ping").await.expect("turn succeeds");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.session().extension_controller().is_none());

    let server_config = builder.try_server_config().expect("server config");
    assert!(!server_config.capabilities.extensions);
    assert!(!server_config.capabilities.ui_descriptors);
    assert!(!server_config.capabilities.ui_rich_documents);
    assert!(!server_config.capabilities.ui_resources);
    assert!(server_config.workspace.is_none());
    assert!(server_config.ignored_search_names.is_empty());
}

#[tokio::test]
async fn non_coding_voice_domain_host_with_custom_mode_service_and_slot() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("voice-ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let scope = AbiExecutionScope::root("voice-session").with_workspace(workspace.clone());
    let tts = Arc::new(VoiceTtsService::new());
    let native_ext = Arc::new(VoiceNativeExtension::new("voice-native", scope.clone()));
    let static_adapter = Arc::new(StaticRustAdapter::new().with_extension(native_ext.clone()));
    let host_caps = HostCapabilities::standard().with_capability(VOICE_SPEAK_CAP);
    assert!(!host_caps.supports("mode:plan"));

    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(static_adapter.clone())
            .with_capabilities(host_caps.tokens().iter().map(str::to_string))
            .with_service(tts.clone())
            .build(),
    );
    let source = InMemoryExtensionSource::new(static_adapter.extension_specs());
    let report = composite
        .load(&source, scope)
        .await
        .expect("load native ext");
    assert_eq!(report.generation, 1);
    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);
    assert_eq!(
        composite.contributions().custom_slot(VOICE_TRIGGER_SLOT),
        vec![&json!({ "phrase": "hey loom", "source": "native" })]
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-tts", "native_speak", json!({ "text": "ready" })),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("spoken"))],
    ]));

    let builder = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".voice-state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider)
        .with_composite_host(composite.clone())
        .with_custom_permission_modes(["hands_free"]);

    let server_config = builder.try_server_config().expect("server config");
    assert!(
        server_config
            .capabilities
            .permission_modes
            .contains(&"hands_free".to_string())
    );

    let mut session = builder.build_session().expect("voice session");
    session
        .session_mut()
        .set_permission_mode(PermissionMode::new("hands_free"))
        .expect("custom hands_free mode must switch cleanly");
    assert_eq!(session.session().permission_mode().as_str(), "hands_free");

    let err = session
        .session_mut()
        .set_permission_mode(PermissionMode::new("unknown_mode"))
        .expect_err("unregistered mode must fail closed");
    assert!(err.message.contains("unknown_mode"), "{err}");

    // Custom modes default to fail-closed permission gating without a host
    // policy/broker; switch back to bypass to exercise the voice.tts tool call.
    session
        .session_mut()
        .set_permission_mode(PermissionMode::new("bypass"))
        .expect("switch back to bypass");

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("announce ready")
                .with_on_event(&mut |event| events.push(event.clone())),
        )
        .await
        .expect("voice turn");
    assert_eq!(reason, AgentEndReason::Completed);
    let native_out = tool_texts(&events, "native_speak");
    assert_eq!(native_out.len(), 1);
    assert!(native_out[0].contains("ready"), "{native_out:?}");
    assert_eq!(
        tts.calls(),
        vec![(
            "voice-native".to_string(),
            1,
            session.session().session_id().to_string(),
            "ready".to_string(),
        )]
    );

    let factory = builder.session_factory().expect("session factory");
    let mut backend = factory(BackendRequest {
        session_id: None,
        model: None,
        cwd: Some(workspace.display().to_string()),
        profile: None,
        capabilities: server_config.capabilities.clone(),
    })
    .expect("backend created");
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("hands_free")
        .await
        .expect("switch backend to hands_free");
    let info = backend.session_info();
    let serialized = serde_json::to_value(&info).unwrap();
    assert!(serialized.get("plan").is_none(), "{serialized}");
    assert!(serialized.get("plan_mode").is_none(), "{serialized}");
    assert_eq!(serialized["permission_mode"], json!("hands_free"));

    backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("default")
        .await
        .expect("switch back to default");
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("hands_free")
        .await
        .expect("switch back to hands_free");
    assert_eq!(
        backend.session_info().permission_mode.as_deref(),
        Some("hands_free")
    );
}

#[tokio::test]
async fn multi_runtime_native_and_rpc_composite_with_reload_and_subagent_isolation() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let worktree = dir.path().join("child-worktree");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();

    let script_path = dir.path().join("voice_plugin.py");
    let bus_log = dir.path().join("rpc_bus.jsonl");
    let lc_log = dir.path().join("rpc_lifecycle.jsonl");
    std::fs::write(&script_path, RPC_V2_SCRIPT).unwrap();

    let root_scope = AbiExecutionScope::root("composite-session")
        .with_workspace(workspace.clone())
        .with_host_metadata("voice_profile", "studio");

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

    let native_ext = Arc::new(VoiceNativeExtension::new(
        "voice-native",
        root_scope.clone(),
    ));
    let static_adapter = Arc::new(StaticRustAdapter::new().with_extension(native_ext.clone()));
    let rpc_adapter = Arc::new(
        RpcRuntimeAdapter::new()
            .with_default_scope(root_scope.clone())
            .with_workspace(&workspace),
    );

    let host_caps = [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        EVENT_SUBSCRIBE,
        EVENT_PUBLISH,
        VOICE_SPEAK_CAP,
        "session:control",
        "turn:request",
        "ui:request",
        "ui:descriptor",
        "ui:resource",
        "event:publish",
    ];
    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(static_adapter.clone())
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
                    ("set_descriptor", "ui:request"),
                    ("declare_resource", "ui:resource"),
                ],
            }))
            .with_drain_timeout(Duration::from_secs(2))
            .build(),
    );

    let mut specs = static_adapter.extension_specs();
    specs.push(rpc_spec(&script_path, &bus_log, &lc_log));
    let source = InMemoryExtensionSource::new(specs);

    let gen1 = composite
        .load(&source, root_scope.clone())
        .await
        .expect("composite load gen 1");
    assert_eq!(gen1.generation, 1);
    assert!(gen1.load_errors.is_empty(), "{:?}", gen1.load_errors);
    assert_eq!(
        composite
            .contributions()
            .custom_slot(VOICE_TRIGGER_SLOT)
            .len(),
        2
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "native_speak", json!({ "text": "from-native" })),
            ContentBlock::tool_call("c2", "rpc_speak", json!({ "text": "from-rpc" })),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("both done"))],
    ]));

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".voice-state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider)
        .with_composite_host(composite.clone())
        .build_session()
        .expect("composite session");

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("speak on both")
                .with_on_event(&mut |event| events.push(event.clone())),
        )
        .await
        .expect("composite turn");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(tool_texts(&events, "native_speak").len(), 1);
    assert_eq!(tool_texts(&events, "rpc_speak").len(), 1);

    let live_session_id = session.session().session_id().to_string();
    let calls = tts.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls.iter().any(|(ext, generation, sid, text)| {
            ext == "voice-native"
                && *generation == 1
                && sid == &live_session_id
                && text == "from-native"
        }),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|(ext, generation, sid, text)| {
            ext == "rpc-voice" && *generation == 1 && sid == &live_session_id && text == "from-rpc"
        }),
        "{calls:?}"
    );

    // Publish on gen 1 using the committed grants and reload to gen 2;
    // LazyBusService::drain must deliver the gen-1 envelope before gen 2
    // replaces active handlers.
    let invoke_leased = |ext_id: &str,
                         generation: u64,
                         scope: AbiExecutionScope,
                         service: &str,
                         method: &str,
                         params: Value| {
        let router = router.clone();
        let ext_id = ext_id.to_string();
        let service = service.to_string();
        let method = method.to_string();
        async move {
            let cancel = CancellationToken::new();
            let guard = router.leases().mint_guarded(
                CallLeaseClaims {
                    extension_id: ext_id.clone(),
                    generation,
                    session_id: scope.session_id.clone(),
                    invocation_id: "test-invoke".to_string(),
                    operation_id: None,
                    scope: scope.clone(),
                },
                None,
                cancel.clone(),
            );
            router
                .invoke(ServiceCall {
                    extension_id: ext_id,
                    generation,
                    scope,
                    cancel,
                    service,
                    method,
                    params,
                    lease: Some(guard.lease().clone()),
                })
                .await
        }
    };
    invoke_leased(
        "voice-native",
        1,
        root_scope.clone(),
        SERVICE_BUS,
        "publish",
        json!({
            "topic": "voice/state",
            "payload": { "phase": "pre-reload" }
        }),
    )
    .await
    .expect("publish bus event on gen 1");

    let gen2 = composite
        .reload(&source, root_scope.clone(), SessionStartReason::Reload)
        .await
        .expect("3-phase reload to gen 2");
    assert_eq!(gen2.generation, 2);
    assert!(gen2.load_errors.is_empty(), "{:?}", gen2.load_errors);

    let native_bus = native_ext.bus_events.lock().unwrap().clone();
    assert_eq!(native_bus.len(), 1, "expected drained gen-1 bus event");
    assert_eq!(native_bus[0].generation, 1);
    assert_eq!(native_bus[0].topic, "voice/state");

    let rpc_bus_text = std::fs::read_to_string(&bus_log).unwrap_or_default();
    assert!(
        rpc_bus_text.contains("pre-reload"),
        "expected RPC plugin to receive drained gen-1 bus event: {rpc_bus_text:?}"
    );

    // Stale generation 1 service call must fail closed after reload.
    let stale_err = router
        .invoke(ServiceCall {
            extension_id: "voice-native".to_string(),
            generation: 1,
            scope: root_scope.clone(),
            cancel: CancellationToken::new(),
            service: VOICE_TTS_SERVICE.to_string(),
            method: "speak".to_string(),
            params: json!({ "text": "stale" }),
            lease: None,
        })
        .await
        .expect_err("stale gen-1 call must fail");
    assert!(matches!(
        stale_err,
        ServiceError::StaleGeneration {
            expected: 2,
            actual: 1
        }
    ));

    // Worktree subagent scope isolation via ChildExtensionIsolation + ScopedServiceRouter.
    let child_scope = ChildExtensionIsolation::derive_child_scope(
        &root_scope,
        "child-wt-1",
        Some(worktree.clone()),
    );
    assert_eq!(child_scope.workspace.as_deref(), Some(worktree.as_path()));
    assert_eq!(
        child_scope.parent_session_id.as_deref(),
        Some("composite-session")
    );
    assert!(child_scope.host_metadata.is_empty());

    // Verify the committed gen-2 grants still deny restricted capabilities under
    // the child scope policy.
    for (service, method, expected_cap) in [
        (SERVICE_SESSION_CONTROL, "compact", "session:control"),
        (SERVICE_INPUT_ADMISSION, "request_input", "turn:request"),
        (SERVICE_UI, "show", "ui:request"),
        (SERVICE_UI, "set_descriptor", "ui:request"),
        (SERVICE_UI, "declare_resource", "ui:resource"),
        (SERVICE_BUS, "publish", "event:publish"),
    ] {
        let err = invoke_leased(
            "rpc-voice",
            2,
            child_scope.clone(),
            service,
            method,
            json!({}),
        )
        .await
        .expect_err("child scope must be denied");
        match err {
            ServiceError::ScopeDenied { capability, .. } => {
                assert_eq!(capability, expected_cap);
            }
            other => panic!("expected ScopeDenied({expected_cap}), got {other:?}"),
        }
    }

    // Allowed host capability still succeeds for the child scope.
    let child_tts = invoke_leased(
        "rpc-voice",
        2,
        child_scope,
        VOICE_TTS_SERVICE,
        "speak",
        json!({ "text": "from-child" }),
    )
    .await
    .expect("allowed custom service succeeds for child");
    assert_eq!(child_tts["session_id"], json!("child-wt-1"));

    composite.shutdown(root_scope).await.expect("shutdown");
}
