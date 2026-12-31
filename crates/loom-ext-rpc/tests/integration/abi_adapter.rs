use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ExecutionMode, Message, ModelEvent, ModelParams,
    ModelRequest, PromptSection, ToolAnnotations, ToolCallPayload, ToolContext, ToolExposure,
    ToolGate, ToolSpec, ToolUpdateSender,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BusDispatchRequest, BusEnvelope,
    COMMAND_REGISTER, CONTEXT_READ, CommandContext, EVENT_SUBSCRIBE, ExtensionLoadSpec,
    ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, LifecycleDispatchRequest, LifecycleEvent,
    LoadGenerationRequest, MIDDLEWARE_REGISTER, MODEL_REQUEST, RuntimeAdapter, ServiceCall,
    ServiceError, SessionStartReason, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};

const STANDARD_CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    EVENT_SUBSCRIBE,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    CONTEXT_READ,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
    "custom:echo",
];

fn caps(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|s| (*s).to_string()).collect()
}

async fn load_gen(
    adapter: &RpcRuntimeAdapter,
    generation: u64,
    spec: ExtensionLoadSpec,
    host_caps: BTreeSet<String>,
    router: Arc<dyn HostServiceRouter>,
) -> Box<dyn loom_ext::abi::AdapterGeneration> {
    adapter
        .load_generation(LoadGenerationRequest::new(
            generation,
            vec![spec],
            host_caps,
            router,
        ))
        .await
        .expect("load_generation should succeed")
}

fn v2_spec(id: &str, requires: &[&str], extra_args: &[&str]) -> ExtensionLoadSpec {
    let mut args = vec!["--v2"];
    args.extend_from_slice(extra_args);
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": args,
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 300,
                    "max_stderr_line_bytes": 4096
                }
            }),
            entry: None,
            description: Some("V2 bidirectional RPC fixture".to_string()),
            requires: requires.iter().map(|s| (*s).to_string()).collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    }
}

type RecordedCall = (String, u64, AbiExecutionScope, String, String, Value);

struct RecordingRouter {
    calls: Mutex<Vec<RecordedCall>>,
    allow_custom: bool,
}

impl RecordingRouter {
    fn new(allow_custom: bool) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            allow_custom,
        }
    }

    fn take_calls(&self) -> Vec<RecordedCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl HostServiceRouter for RecordingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push((
            call.extension_id.clone(),
            call.generation,
            call.scope.clone(),
            call.service.clone(),
            call.method.clone(),
            call.params.clone(),
        ));
        if call.service == "custom" {
            if !self.allow_custom {
                return Err(ServiceError::CapabilityDenied {
                    capability: "custom:echo".to_string(),
                });
            }
            if call.method == "echo" {
                return Ok(json!({
                    "echo": call.params,
                    "seen_extension_id": call.extension_id,
                    "seen_generation": call.generation,
                    "seen_session_id": call.scope.session_id,
                }));
            }
        }
        Err(ServiceError::ServiceUnavailable {
            service: call.service,
        })
    }

    fn supports_service(&self, service: &str) -> bool {
        service == "custom"
    }

    fn service_names(&self) -> Vec<String> {
        vec!["custom".to_string()]
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn read_pid(path: &Path) -> Option<u32> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Some(pid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

#[tokio::test]
async fn full_lifecycle_tools_commands_hooks_middleware_bus_and_rpc_method() {
    let scope = AbiExecutionScope::root("sess-main").with_host_metadata("env", "test");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope.clone());
    let router = Arc::new(RecordingRouter::new(true));
    let spec = v2_spec("v2-full", STANDARD_CAPS, &[]);

    let generation = load_gen(&adapter, 7, spec, caps(STANDARD_CAPS), router).await;
    assert_eq!(generation.generation(), 7);
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let contributions = generation.contributions();
    // Tool call + read_only hint auto-derivation.
    let echo = contributions
        .tools()
        .find(|t| t.tool.name() == "echo")
        .unwrap()
        .tool
        .clone();
    assert!(echo.is_read_only());
    assert!(echo.annotations().read_only_hint);
    let echo_res = echo
        .execute(
            json!({ "text": "hello-v2" }),
            ToolContext {
                call_id: "c-echo".to_string(),
                tool_name: "echo".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!echo_res.is_error);
    assert_eq!(text_of(&echo_res), "hello-v2");
    assert_eq!(
        echo_res.structured_output().unwrap()["scope"]["session_id"],
        json!("sess-main")
    );

    // Streaming progress updates.
    let sleep_tool = contributions
        .tools()
        .find(|t| t.tool.name() == "sleep")
        .unwrap()
        .tool
        .clone();
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let sleep_res = sleep_tool
        .execute(
            json!({ "ms": 70 }),
            ToolContext {
                call_id: "c-sleep".to_string(),
                tool_name: "sleep".to_string(),
                cancel: CancellationToken::new(),
                updates: Some(ToolUpdateSender::new(tx)),
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!sleep_res.is_error);
    let mut progress_count = 0;
    while rx.try_recv().is_ok() {
        progress_count += 1;
    }
    assert!(progress_count > 0, "expected tool/progress updates");

    // Priority cancellation.
    let cancel_token = CancellationToken::new();
    let cancel_clone = cancel_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    let started = Instant::now();
    let cancelled_res = sleep_tool
        .execute(
            json!({ "ms": 5000 }),
            ToolContext {
                call_id: "c-cancel".to_string(),
                tool_name: "sleep".to_string(),
                cancel: cancel_token,
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(cancelled_res.is_error);
    assert_eq!(cancelled_res.error_kind_of(), Some(ErrorKind::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(1));

    // Command call.
    let ping_cmd = contributions
        .commands()
        .find(|c| c.spec().name == "ping")
        .unwrap()
        .clone();
    let outcome = ping_cmd
        .execute(
            "world",
            CommandContext {
                scope: scope.clone(),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.output.as_deref(), Some("pong:world"));

    // Hook: before_tool_call deny & rewrite, plus on_system_prompt (one contribution per handler).
    let hook = contributions
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::ToolBefore))
        .expect("before_tool_call hook")
        .hook
        .clone();
    let prompt_hook = contributions
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::PromptAssemble))
        .expect("on_system_prompt hook")
        .hook
        .clone();
    let test_spec = |name: &str| ToolSpec {
        name: name.to_string(),
        description: String::new(),
        parameters: json!({ "type": "object" }),
        timeout: None,
        execution_mode: ExecutionMode::Parallel,
        result_compactability: loom_core::ResultCompactability::Default,
        exposure: ToolExposure::Direct,
        namespace: None,
        default_active: true,
        annotations: ToolAnnotations::default(),
    };
    let mut blocked = ToolCallPayload {
        call_id: "h1".to_string(),
        tool_name: "blocked".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
        spec: test_spec("blocked"),
        origin: None,
        namespace: None,
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
        read_only: false,
    };
    let decision = hook
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut blocked)
        .await
        .unwrap();
    assert_eq!(
        decision,
        ToolGate::DenyToModel {
            reason: "blocked by v2 hook".to_string()
        }
    );
    let mut rewrite = ToolCallPayload {
        call_id: "h2".to_string(),
        tool_name: "rewrite_me".to_string(),
        arguments: json!({ "x": 1 }),
        cancel: CancellationToken::new(),
        spec: test_spec("rewrite_me"),
        origin: None,
        namespace: None,
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
        read_only: false,
    };
    let decision = hook
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut rewrite)
        .await
        .unwrap();
    assert_eq!(
        decision,
        ToolGate::Rewrite {
            arguments: json!({ "original": { "x": 1 }, "rewritten": true })
        }
    );
    assert_eq!(rewrite.tool_name, "rewritten");
    assert_eq!(rewrite.arguments["rewritten"], json!(true));

    let mut sections = vec![PromptSection::new("base", "Base", "hi")];
    prompt_hook
        .on_system_prompt(&loom_core::ReadonlyContext::default(), &mut sections)
        .await
        .unwrap();
    assert!(sections.iter().any(|s| s.id == "v2-hook"));

    // Middleware canonical ModelCallDecision::Proceed request patch.
    let mw = contributions.middlewares().next().unwrap().clone();
    assert_eq!(mw.id, "v2-mw");
    let req = ModelRequest {
        model: "rewrite".to_string(),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let mw_exec = loom_core::ExecutionRef::new("rpc-s1", "a", "i");
    let mw_ctrl = loom_core::ExecutionControl::default();
    let mw_ctx = loom_core::MiddlewareContext::new(
        &mw_exec,
        &mw_ctrl,
        None,
        loom_core::MiddlewarePoint::ModelCall,
        1,
    );
    let mut stream = mw
        .middleware
        .model_call(
            &mw_ctx,
            req,
            loom_core::Next::new(
                loom_core::MiddlewarePoint::ModelCall,
                "v2-mw",
                1,
                |r: ModelRequest| {
                    assert_eq!(r.model, "rewritten-model");
                    assert_eq!(r.system.as_deref(), Some("mw-system"));
                    Box::pin(async {
                        Box::pin(futures::stream::once(async {
                            ModelEvent::Message(Message::assistant_text("hello"))
                        })) as loom_core::ModelStream
                    })
                },
            ),
        )
        .await;
    let first = stream.next().await.unwrap();
    match first {
        ModelEvent::Message(msg) => {
            let text = msg
                .content
                .iter()
                .find_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .unwrap();
            assert_eq!(text, "hello");
        }
        other => panic!("unexpected model event: {other:?}"),
    }

    // Legacy `action: "rewrite"` + `wrap_response` payload must fail closed.
    let legacy_req = ModelRequest {
        model: "legacy_rewrite".to_string(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let mut legacy_stream = mw
        .middleware
        .model_call(
            &mw_ctx,
            legacy_req,
            loom_core::Next::new(loom_core::MiddlewarePoint::ModelCall, "v2-mw", 1, |_| {
                panic!("next must not run on legacy middleware response")
            }),
        )
        .await;
    match legacy_stream.next().await {
        Some(ModelEvent::Error(err)) => {
            assert_eq!(err.kind, loom_core::ErrorKind::InvalidRequest);
        }
        other => panic!("expected InvalidRequest for legacy rewrite, got {other:?}"),
    }

    // Lifecycle & bus delivery.
    generation
        .dispatch_lifecycle(LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                session_id: Some(scope.session_id.clone()),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_bus(BusDispatchRequest::new(BusEnvelope {
            topic: "test.topic".to_string(),
            payload: json!({ "k": 1 }),
            sender: "other".to_string(),
            generation: 7,
            scope: scope.clone(),
        }))
        .await
        .unwrap();
    generation
        .dispatch_bus(BusDispatchRequest::new(BusEnvelope {
            topic: "ignored.topic".to_string(),
            payload: json!({ "k": 2 }),
            sender: "other".to_string(),
            generation: 7,
            scope: scope.clone(),
        }))
        .await
        .unwrap();

    let lc_cmd = contributions
        .commands()
        .find(|c| c.spec().name == "lifecycle")
        .unwrap()
        .clone();
    let lc_out: Value = serde_json::from_str(
        &lc_cmd
            .execute(
                "",
                CommandContext {
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap()
            .output
            .unwrap(),
    )
    .unwrap();
    assert_eq!(lc_out.as_array().unwrap().len(), 1);
    assert_eq!(lc_out[0]["event"]["event"], json!("session_start"));

    let bus_cmd = contributions
        .commands()
        .find(|c| c.spec().name == "bus")
        .unwrap()
        .clone();
    let bus_out: Value = serde_json::from_str(
        &bus_cmd
            .execute(
                "",
                CommandContext {
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap()
            .output
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bus_out.as_array().unwrap().len(), 1);
    assert_eq!(bus_out[0]["topic"], json!("test.topic"));

    // Custom slots & namespaced RPC method.
    assert_eq!(
        contributions.custom_slot("badges"),
        vec![&json!({ "label": "v2" })]
    );
    let rpc_method = contributions.rpc_methods().next().unwrap().clone();
    assert_eq!(rpc_method.qualified_name(), "ext/v2-full/ping");
    let rpc_res = rpc_method
        .handler
        .invoke(ServiceCall {
            extension_id: "host".to_string(),
            generation: 7,
            scope,
            cancel: CancellationToken::new(),
            service: "v2-full".to_string(),
            method: "ping".to_string(),
            params: json!({ "n": 42 }),
            lease: None,
        })
        .await
        .unwrap();
    assert_eq!(rpc_res, json!({ "pong": { "n": 42 } }));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn bidirectional_service_invoke_enforces_authoritative_identity_and_denials() {
    let scope = AbiExecutionScope::root("sess-authoritative");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope);
    let spec = v2_spec("v2-bidir", STANDARD_CAPS, &[]);

    // Allowed host service, with plugin attempting to spoof id, generation, and scope.
    let router = Arc::new(RecordingRouter::new(true));
    let generation = load_gen(
        &adapter,
        13,
        spec.clone(),
        caps(STANDARD_CAPS),
        router.clone(),
    )
    .await;
    let call_service = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();
    let res = call_service
        .execute(
            json!({
                "service": "custom",
                "method": "echo",
                "params": { "msg": "hi" },
                "spoof_extension_id": "evil-ext",
                "spoof_generation": 999,
                "spoof_scope": { "session_id": "evil-session" }
            }),
            ToolContext {
                call_id: "bidir-1".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{:?}", res.error);
    let out = res.structured_output().unwrap();
    assert_eq!(out["seen_extension_id"], json!("v2-bidir"));
    assert_eq!(out["seen_generation"], json!(13));
    assert_eq!(out["seen_session_id"], json!("sess-authoritative"));
    let recorded = router.take_calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "v2-bidir");
    assert_eq!(recorded[0].1, 13);
    assert_eq!(recorded[0].2.session_id, "sess-authoritative");
    generation.shutdown(Duration::from_secs(1)).await.unwrap();

    // Denied capability fails closed with structured service error.
    let deny_router = Arc::new(RecordingRouter::new(false));
    let generation = load_gen(&adapter, 14, spec, caps(STANDARD_CAPS), deny_router).await;
    let call_service = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();
    let res = call_service
        .execute(
            json!({ "service": "custom", "method": "echo", "params": {} }),
            ToolContext {
                call_id: "bidir-deny".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(res.is_error);
    let err_data = &res.structured_output().unwrap()["service_error"];
    assert_eq!(err_data["code"], json!(-32001));
    assert_eq!(err_data["data"]["code"], json!("capability_denied"));
    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn capability_negotiation_never_fakes_standard_capabilities() {
    let adapter = RpcRuntimeAdapter::new();
    let router = Arc::new(RecordingRouter::new(true));
    let spec = v2_spec("v2-nocap", &[TOOL_REGISTER, "custom:echo"], &[]);

    // Empty host capabilities must fail closed.
    let generation = load_gen(&adapter, 1, spec.clone(), BTreeSet::new(), router.clone()).await;
    assert_eq!(generation.load_errors().len(), 1);
    assert!(generation.load_errors()[0].message.contains(TOOL_REGISTER));
    assert!(generation.contributions().is_empty());

    // `provider:register` is now supported by the RPC runtime when granted by host.
    let prov_spec = v2_spec(
        "v2-prov",
        &["provider:register"],
        &["--v2-init-mode", "provider-only"],
    );
    let generation = load_gen(&adapter, 2, prov_spec, caps(&["provider:register"]), router).await;
    assert!(
        generation.load_errors().is_empty(),
        "unexpected provider load error: {:?}",
        generation.load_errors()
    );
    assert_eq!(generation.contributions().providers().count(), 1);
    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn grandchild_inheriting_stdio_does_not_hang_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let grandchild_pid_path = dir.path().join("grandchild.pid");
    let grandchild_arg = grandchild_pid_path.to_string_lossy().into_owned();
    let adapter = RpcRuntimeAdapter::new();
    let router = Arc::new(RecordingRouter::new(true));
    let spec = v2_spec("v2-grandchild", STANDARD_CAPS, &[]);

    let generation = load_gen(&adapter, 1, spec, caps(STANDARD_CAPS), router).await;
    assert!(generation.load_errors().is_empty());
    let spawner = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "spawn_grandchild")
        .unwrap()
        .tool
        .clone();
    let res = spawner
        .execute(
            json!({ "pid_file": grandchild_arg }),
            ToolContext {
                call_id: "gc-1".to_string(),
                tool_name: "spawn_grandchild".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error);
    let gc_pid = read_pid(&grandchild_pid_path).expect("grandchild pid should be recorded");
    assert!(
        process_alive(gc_pid),
        "grandchild should be alive before shutdown"
    );

    let started = Instant::now();
    generation
        .shutdown(Duration::from_millis(500))
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown hung on grandchild FDs: {elapsed:?}"
    );
    let reaped_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < reaped_deadline && process_alive(gc_pid) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !process_alive(gc_pid),
        "grandchild should be killed on shutdown"
    );
}

#[tokio::test]
async fn megabyte_newline_free_stderr_flood_does_not_block_or_fail() {
    let adapter = RpcRuntimeAdapter::new();
    let router = Arc::new(RecordingRouter::new(true));
    let spec = v2_spec("v2-stderr", STANDARD_CAPS, &[]);

    let generation = load_gen(&adapter, 1, spec, caps(STANDARD_CAPS), router).await;
    assert!(generation.load_errors().is_empty());
    let spam = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "spam_stderr")
        .unwrap()
        .tool
        .clone();
    let res = spam
        .execute(
            json!({ "bytes": 4 * 1024 * 1024 }),
            ToolContext {
                call_id: "spam-1".to_string(),
                tool_name: "spam_stderr".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{:?}", res.error);
    assert!(text_of(&res).contains("wrote 4194304 stderr bytes"));

    // Transport remains healthy after the flood.
    let echo = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "echo")
        .unwrap()
        .tool
        .clone();
    let after = echo
        .execute(
            json!({ "text": "still-ok" }),
            ToolContext {
                call_id: "spam-after".to_string(),
                tool_name: "echo".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!after.is_error);
    assert_eq!(text_of(&after), "still-ok");

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn contradictory_read_only_annotation_is_rejected() {
    let adapter = RpcRuntimeAdapter::new();
    let router = Arc::new(RecordingRouter::new(true));
    let spec = v2_spec(
        "v2-contradict",
        STANDARD_CAPS,
        &["--v2-init-mode", "contradictory-read-only"],
    );
    let generation = load_gen(&adapter, 1, spec, caps(STANDARD_CAPS), router).await;
    assert_eq!(generation.load_errors().len(), 1);
    assert!(
        generation.load_errors()[0]
            .message
            .contains("inconsistent read-only metadata"),
        "unexpected error: {}",
        generation.load_errors()[0].message
    );
    assert!(generation.contributions().is_empty());
}

#[tokio::test]
async fn preview_collects_declarations_and_cleans_up_child_process() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("preview.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec("v2-preview", STANDARD_CAPS, &["--pid-file", &pid_arg]);

    let preview = adapter
        .preview(&[spec], &caps(STANDARD_CAPS))
        .await
        .unwrap();
    assert!(!preview.has_errors(), "{:?}", preview.load_errors);
    assert!(
        preview
            .contributions
            .tools()
            .any(|t| t.tool.name() == "echo")
    );
    assert!(
        preview
            .contributions
            .commands()
            .any(|c| c.spec().name == "ping")
    );
    assert_eq!(preview.contributions.hooks().count(), 8);
    assert_eq!(preview.contributions.middlewares().count(), 1);
    assert_eq!(preview.contributions.rpc_methods().count(), 1);

    let pid = read_pid(&pid_path).expect("preview child pid recorded");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && process_alive(pid) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!process_alive(pid), "preview child process should not leak");
}

#[tokio::test]
async fn preview_denies_service_invoke_with_canonical_capability_denied() {
    let mut all_caps: Vec<&str> = STANDARD_CAPS.to_vec();
    all_caps.push(loom_ext::abi::PROVIDER_REGISTER);
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec("v2-preview-deny", &all_caps, &["--init-mode", "hardening"]);
    let preview = adapter.preview(&[spec], &caps(&all_caps)).await.unwrap();
    assert_eq!(preview.load_errors.len(), 1);
    assert!(
        preview.load_errors[0]
            .message
            .contains("missing capability: preview:custom:init_ping"),
        "unexpected preview error: {}",
        preview.load_errors[0].message
    );
}

#[tokio::test]
async fn rpc_nested_tool_service_invoke_strips_depth_and_overwrites_parent_call_id() {
    let scope = AbiExecutionScope::root("sess-rpc-nested");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope);
    let spec = v2_spec("v2-nested-spoof", STANDARD_CAPS, &[]);
    let router = Arc::new(RecordingRouter::new(false));
    let generation = load_gen(&adapter, 1, spec, caps(STANDARD_CAPS), router.clone()).await;
    let call_service = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();

    let _ = call_service
        .execute(
            json!({
                "service": "nested_tool",
                "method": "execute",
                "params": {
                    "name": "inner",
                    "arguments": {},
                    "depth": 0,
                    "parent_call_id": "spoof-top",
                    "options": {
                        "depth": 0,
                        "parent_call_id": "spoof-opt"
                    }
                }
            }),
            ToolContext {
                call_id: "host-call-42".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 2,
                ..Default::default()
            },
        )
        .await;

    let calls = router.take_calls();
    assert_eq!(calls.len(), 1);
    let params = &calls[0].5;
    assert!(
        params.get("depth").is_none(),
        "leaked top-level depth: {params}"
    );
    assert!(
        params.get("parent_call_id").is_none(),
        "leaked top-level parent_call_id: {params}"
    );
    assert!(
        params["options"].get("depth").is_none(),
        "leaked options.depth: {params}"
    );
    assert_eq!(
        params["options"]["parent_call_id"],
        json!("host-call-42"),
        "expected host-verified parent_call_id, got: {params}"
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

struct ReentrantNestedRouter {
    tool: std::sync::OnceLock<std::sync::Arc<dyn loom_core::Tool>>,
    seen_parent_ids: Mutex<Vec<Value>>,
}

#[async_trait]
impl HostServiceRouter for ReentrantNestedRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == "nested_tool" && call.method == "execute" {
            let parent_id = call.params["options"]["parent_call_id"].clone();
            self.seen_parent_ids.lock().unwrap().push(parent_id.clone());
            let step = call.params["name"].as_str().unwrap_or("");
            if step == "step1" {
                let tool = self.tool.get().expect("tool installed").clone();
                // Simulate nested call `"call_1:nested-1"` at depth 1 while
                // ancestor `"call_1"` (depth 0) is still active and waiting.
                let inner = tool
                    .execute(
                        json!({
                            "service": "nested_tool",
                            "method": "execute",
                            "spoof_call_id": "call_1",
                            "params": {
                                "name": "step2",
                                "arguments": {},
                                "depth": 0,
                                "options": { "depth": 0, "parent_call_id": "call_1" }
                            }
                        }),
                        ToolContext {
                            call_id: "call_1:nested-1".to_string(),
                            tool_name: "call_service".to_string(),
                            cancel: CancellationToken::new(),
                            updates: None,
                            nested_depth: 1,
                            ..Default::default()
                        },
                    )
                    .await;
                return Ok(json!({ "inner_error": inner.is_error }));
            }
            return Ok(json!({ "ok": true }));
        }
        Err(ServiceError::ServiceUnavailable {
            service: call.service,
        })
    }

    fn supports_service(&self, service: &str) -> bool {
        service == "nested_tool"
    }

    fn service_names(&self) -> Vec<String> {
        vec!["nested_tool".to_string()]
    }
}

#[tokio::test]
async fn rpc_nested_tool_rejects_ancestor_call_id_spoofing() {
    let scope = AbiExecutionScope::root("sess-rpc-ancestor");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope);
    let spec = v2_spec("v2-nested-ancestor", STANDARD_CAPS, &[]);
    let router = Arc::new(ReentrantNestedRouter {
        tool: std::sync::OnceLock::new(),
        seen_parent_ids: Mutex::new(Vec::new()),
    });
    let generation = load_gen(&adapter, 1, spec, caps(STANDARD_CAPS), router.clone()).await;
    let call_service = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();
    assert!(router.tool.set(call_service.clone()).is_ok());

    let res = call_service
        .execute(
            json!({
                "service": "nested_tool",
                "method": "execute",
                "params": { "name": "step1", "arguments": {} }
            }),
            ToolContext {
                call_id: "call_1".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{:?}", res.error);

    let seen = router.seen_parent_ids.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![json!("call_1")],
        "spoofed ancestor call_id must fail closed instead of resolving via deepest-call heuristic"
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}
