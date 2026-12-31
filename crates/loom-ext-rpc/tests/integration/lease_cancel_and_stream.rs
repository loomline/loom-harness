use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ExecutionControl, ExecutionMode, ExecutionRef, Message,
    MiddlewareContext, MiddlewarePoint, ModelEvent, ModelParams, ModelRequest, Next,
    ToolAnnotations, ToolCallPayload, ToolContext, ToolExposure, ToolGate, ToolSpec,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BusEnvelope, COMMAND_REGISTER, CONTEXT_READ,
    CallLease, EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER,
    HostServiceRouter, LifecycleEvent, MIDDLEWARE_REGISTER, MODEL_REQUEST, PROVIDER_REGISTER,
    RuntimeAdapter, ServiceCall, ServiceError, SessionStartReason, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};
use tokio::sync::Notify;

const CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    EVENT_SUBSCRIBE,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    CONTEXT_READ,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
    PROVIDER_REGISTER,
    "custom:test",
];

fn hardening_spec() -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: "rpc-hardening".to_string(),
        origin: ExtensionOrigin::extension("rpc-hardening"),
        manifest: AbiManifest {
            id: "rpc-hardening".to_string(),
            name: "rpc-hardening".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": ["--v2", "--init-mode", "hardening"],
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 300,
                    "max_stderr_line_bytes": 4096
                }
            }),
            requires: CAPS.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    }
}

struct LeaseEnforcingRouter {
    valid_leases: Mutex<BTreeMap<String, (String, u64, String)>>,
    seen_phases: Mutex<Vec<(String, String)>>,
    block_started: Arc<Notify>,
    block_cancelled: Arc<Notify>,
    stream_gate: Arc<Notify>,
    stream_release: Arc<Notify>,
}

impl LeaseEnforcingRouter {
    fn register_lease(
        &self,
        token: &str,
        ext_id: &str,
        generation: u64,
        session_id: &str,
    ) -> CallLease {
        self.valid_leases.lock().unwrap().insert(
            token.to_string(),
            (ext_id.to_string(), generation, session_id.to_string()),
        );
        CallLease::new(token)
    }
}

#[async_trait]
impl HostServiceRouter for LeaseEnforcingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let Some(lease) = call.lease.as_ref() else {
            return Err(ServiceError::LeaseInvalid {
                reason: "call lease is required".to_string(),
            });
        };
        let valid = self
            .valid_leases
            .lock()
            .unwrap()
            .get(lease.as_str())
            .cloned();
        let Some((ext_id, generation, session_id)) = valid else {
            return Err(ServiceError::LeaseInvalid {
                reason: format!("unknown lease `{}`", lease.as_str()),
            });
        };
        if ext_id != call.extension_id
            || generation != call.generation
            || session_id != call.scope.session_id
        {
            return Err(ServiceError::LeaseInvalid {
                reason: "lease claims mismatch".to_string(),
            });
        }
        match call.method.as_str() {
            "init_ping" | "lifecycle_ping" | "bus_ping" => {
                self.seen_phases
                    .lock()
                    .unwrap()
                    .push((call.method, call.scope.session_id));
                Ok(json!({ "ok": true }))
            }
            "block" => {
                self.block_started.notify_one();
                call.cancel.cancelled().await;
                self.block_cancelled.notify_one();
                Err(ServiceError::Cancelled)
            }
            "release_stream" => {
                self.stream_gate.notify_one();
                self.stream_release.notified().await;
                Ok(json!({ "ok": true }))
            }
            other => Err(ServiceError::NotFound(other.to_string())),
        }
    }

    fn supports_service(&self, service: &str) -> bool {
        service == "custom"
    }

    fn service_names(&self) -> Vec<String> {
        vec!["custom".to_string()]
    }
}

fn text_of(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn rpc_extension_leases_cover_initialize_lifecycle_and_bus_and_features() {
    let block_started = Arc::new(Notify::new());
    let block_cancelled = Arc::new(Notify::new());
    let stream_gate = Arc::new(Notify::new());
    let stream_release = Arc::new(Notify::new());
    let router = Arc::new(LeaseEnforcingRouter {
        valid_leases: Mutex::new(BTreeMap::new()),
        seen_phases: Mutex::new(Vec::new()),
        block_started: Arc::clone(&block_started),
        block_cancelled: Arc::clone(&block_cancelled),
        stream_gate: Arc::clone(&stream_gate),
        stream_release: Arc::clone(&stream_release),
    });

    let scope = AbiExecutionScope::root("sess-rpc-lease");
    let setup_lease = router.register_lease("lease-init", "rpc-hardening", 3, "sess-rpc-lease");
    let setup_leases = BTreeMap::from([("rpc-hardening".to_string(), setup_lease)]);
    let host_caps: BTreeSet<String> = CAPS.iter().map(|s| (*s).to_string()).collect();

    let adapter = RpcRuntimeAdapter::new();
    let generation = adapter
        .load_generation(
            loom_ext::abi::LoadGenerationRequest::new(
                3,
                vec![hardening_spec()],
                host_caps.clone(),
                Arc::clone(&router) as Arc<dyn HostServiceRouter>,
            )
            .with_scope(scope.clone())
            .with_leases(setup_leases.clone()),
        )
        .await
        .expect("load_generation_with_leases should succeed");
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let gen_lease = router.register_lease("lease-gen", "rpc-hardening", 3, "sess-rpc-lease");
    let gen_leases = BTreeMap::from([("rpc-hardening".to_string(), gen_lease)]);
    generation.set_generation_leases(&gen_leases);

    let lifecycle_lease =
        router.register_lease("lease-lifecycle", "rpc-hardening", 3, "sess-rpc-lease");
    let lifecycle_leases = BTreeMap::from([("rpc-hardening".to_string(), lifecycle_lease)]);
    generation
        .dispatch_lifecycle(
            loom_ext::abi::LifecycleDispatchRequest::new(
                LifecycleEvent::SessionStart {
                    reason: SessionStartReason::Initial,
                    session_id: Some("sess-rpc-lease".to_string()),
                },
                scope.clone(),
            )
            .with_leases(lifecycle_leases.clone()),
        )
        .await
        .unwrap();

    let bus_lease = router.register_lease("lease-bus", "rpc-hardening", 3, "sess-rpc-lease");
    let bus_leases = BTreeMap::from([("rpc-hardening".to_string(), bus_lease)]);
    generation
        .dispatch_bus(
            loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
                topic: "demo/ping".to_string(),
                payload: json!({ "ok": true }),
                sender: "host".to_string(),
                generation: 3,
                scope: scope.clone(),
            })
            .with_leases(bus_leases.clone()),
        )
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let count = router.seen_phases.lock().unwrap().len();
        if count >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let seen = router.seen_phases.lock().unwrap().clone();
    assert!(
        seen.contains(&("init_ping".to_string(), "sess-rpc-lease".to_string())),
        "missing init_ping: {seen:?}"
    );
    assert!(
        seen.contains(&("lifecycle_ping".to_string(), "sess-rpc-lease".to_string())),
        "missing lifecycle_ping: {seen:?}"
    );
    assert!(
        seen.contains(&("bus_ping".to_string(), "sess-rpc-lease".to_string())),
        "missing bus_ping: {seen:?}"
    );

    let contribs = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(scope.clone())
            .with_leases(gen_leases.clone()),
    );

    // 1. Parent cancellation aborts in-flight inbound service/invoke.
    let blocking_tool = contribs
        .tools()
        .find(|t| t.tool.name() == "invoke_blocking")
        .unwrap()
        .tool
        .clone();
    let parent_cancel = CancellationToken::new();
    let tool_cancel = parent_cancel.clone();
    let tool_task = tokio::spawn(async move {
        blocking_tool
            .execute(
                json!({}),
                ToolContext {
                    call_id: "call-block-1".to_string(),
                    tool_name: "invoke_blocking".to_string(),
                    cancel: tool_cancel,
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), block_started.notified())
        .await
        .expect("inbound service/invoke should start");
    parent_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), block_cancelled.notified())
        .await
        .expect("parent cancellation must cancel inbound service/invoke");
    let _ = tokio::time::timeout(Duration::from_secs(2), tool_task)
        .await
        .unwrap()
        .unwrap();

    // 2. before_tool_call tool_name-only rewrite returns ToolGate::Rewrite.
    let hook = contribs.hooks().next().unwrap().hook.clone();
    let mut payload = ToolCallPayload {
        call_id: "tc-1".to_string(),
        tool_name: "rename_only_target".to_string(),
        arguments: json!({ "keep": 1 }),
        cancel: CancellationToken::new(),
        spec: ToolSpec {
            name: "rename_only_target".to_string(),
            description: "test".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
            result_compactability: loom_core::ResultCompactability::Default,
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: ToolAnnotations::default(),
        },
        origin: None,
        namespace: None,
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
        read_only: false,
    };
    let gate = hook
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut payload)
        .await
        .unwrap();
    assert_eq!(payload.tool_name, "renamed_target");
    assert_eq!(
        gate,
        ToolGate::Rewrite {
            arguments: json!({ "keep": 1 })
        }
    );

    // 3. RpcAbiMiddleware::model_call returns canonical ModelCallDecision::ShortCircuit.
    let mw = contribs.middlewares().next().unwrap().middleware.clone();
    let req = ModelRequest {
        model: "m".to_string(),
        system: None,
        messages: vec![Message::user("hi")],
        ephemeral_tail: Vec::new(),
        ephemeral_tail_meta: Vec::new(),
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: Default::default(),
        prompt_cache_key: None,
        skip_cache_write: false,
        retry_attempt: 0,
        overflow_compaction_attempt: 0,
        reprojection_attempt: 0,
    };
    let mw_exec = ExecutionRef::new("rpc-s1", "a", "i");
    let mw_ctrl = ExecutionControl::default();
    let mw_ctx = MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ModelCall, 1);
    let mut mw_stream = mw
        .model_call(
            &mw_ctx,
            req,
            Next::new(MiddlewarePoint::ModelCall, "rpc", 1, |_| {
                panic!("next must not run on short_circuit")
            }),
        )
        .await;
    let ev = mw_stream.next().await.unwrap();
    match ev {
        ModelEvent::Message(msg) => assert_eq!(text_of(&msg), "wrapped-via-proceed"),
        other => panic!("expected wrapped message, got {other:?}"),
    }

    // 4. provider/stream emits incremental events BEFORE stream request completes.
    let provider = contribs.providers().next().unwrap().provider.clone();
    let mut stream = provider.stream(ModelRequest {
        model: "m".to_string(),
        system: None,
        messages: vec![Message::user("hi")],
        ephemeral_tail: Vec::new(),
        ephemeral_tail_meta: Vec::new(),
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: Default::default(),
        prompt_cache_key: None,
        skip_cache_write: false,
        retry_attempt: 0,
        overflow_compaction_attempt: 0,
        reprojection_attempt: 0,
    });
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("first delta should arrive before stream completes")
        .unwrap();
    match first {
        ModelEvent::TextDelta { delta, .. } => assert_eq!(delta, "first-"),
        other => panic!("expected TextDelta('first-'), got {other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(2), stream_gate.notified())
        .await
        .expect("plugin should be waiting for release_stream");
    stream_release.notify_one();
    let second = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap();
    match second {
        ModelEvent::TextDelta { delta, .. } => assert_eq!(delta, "second"),
        other => panic!("expected TextDelta('second'), got {other:?}"),
    }
    let third = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(third, ModelEvent::BlockEnd { index: 0 }),
        "{third:?}"
    );
    assert!(stream.next().await.is_none());

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_dual_session_provider_streams_do_not_collide_on_call_id() {
    struct DualSessionRouter {
        seen_sessions: Mutex<Vec<String>>,
        release: Arc<Notify>,
        started: Arc<std::sync::atomic::AtomicUsize>,
        both_started: Arc<Notify>,
    }

    #[async_trait]
    impl HostServiceRouter for DualSessionRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            if call.method == "init_ping" {
                return Ok(json!({ "ok": true }));
            }
            if call.method == "release_stream" {
                self.seen_sessions
                    .lock()
                    .unwrap()
                    .push(call.scope.session_id);
                if self
                    .started
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    + 1
                    == 2
                {
                    self.both_started.notify_waiters();
                }
                self.release.notified().await;
                return Ok(json!({ "ok": true }));
            }
            Err(ServiceError::NotFound(call.method))
        }

        fn supports_service(&self, service: &str) -> bool {
            service == "custom"
        }

        fn service_names(&self) -> Vec<String> {
            vec!["custom".to_string()]
        }
    }

    let release = Arc::new(Notify::new());
    let both_started = Arc::new(Notify::new());
    let router = Arc::new(DualSessionRouter {
        seen_sessions: Mutex::new(Vec::new()),
        release: Arc::clone(&release),
        started: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        both_started: Arc::clone(&both_started),
    });
    let host_caps: BTreeSet<String> = CAPS.iter().map(|s| (*s).to_string()).collect();
    let scope_a = AbiExecutionScope::root("sess-a");
    let scope_b = AbiExecutionScope::root("sess-b");
    let generation = RpcRuntimeAdapter::new()
        .load_generation(
            loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![hardening_spec()],
                host_caps.clone(),
                Arc::clone(&router) as Arc<dyn HostServiceRouter>,
            )
            .with_scope(scope_a.clone())
            .with_leases(BTreeMap::new()),
        )
        .await
        .unwrap();

    let prov_a = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope_a))
        .providers()
        .next()
        .unwrap()
        .provider
        .clone();
    let prov_b = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope_b))
        .providers()
        .next()
        .unwrap()
        .provider
        .clone();

    let make_req = || ModelRequest {
        model: "m".to_string(),
        system: None,
        messages: vec![Message::user("hi")],
        ephemeral_tail: Vec::new(),
        ephemeral_tail_meta: Vec::new(),
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: Default::default(),
        prompt_cache_key: None,
        skip_cache_write: false,
        retry_attempt: 0,
        overflow_compaction_attempt: 0,
        reprojection_attempt: 0,
    };

    let task_a = tokio::spawn(async move {
        let mut s = prov_a.stream(make_req());
        let mut events = Vec::new();
        while let Some(ev) = s.next().await {
            events.push(ev);
        }
        events
    });
    let task_b = tokio::spawn(async move {
        let mut s = prov_b.stream(make_req());
        let mut events = Vec::new();
        while let Some(ev) = s.next().await {
            events.push(ev);
        }
        events
    });

    tokio::time::timeout(Duration::from_secs(3), both_started.notified())
        .await
        .expect("both concurrent streams should enter release_stream");
    release.notify_waiters();

    let events_a = tokio::time::timeout(Duration::from_secs(3), task_a)
        .await
        .unwrap()
        .unwrap();
    let events_b = tokio::time::timeout(Duration::from_secs(3), task_b)
        .await
        .unwrap()
        .unwrap();

    // Both streams must receive all 3 incremental events without collision.
    assert_eq!(events_a.len(), 3, "stream A events: {events_a:?}");
    assert_eq!(events_b.len(), 3, "stream B events: {events_b:?}");
    let mut seen = router.seen_sessions.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen, vec!["sess-a".to_string(), "sess-b".to_string()]);

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn bus_deliver_retains_notification_scope_across_sessions() {
    let router = Arc::new(LeaseEnforcingRouter {
        valid_leases: Mutex::new(BTreeMap::new()),
        seen_phases: Mutex::new(Vec::new()),
        block_started: Arc::new(Notify::new()),
        block_cancelled: Arc::new(Notify::new()),
        stream_gate: Arc::new(Notify::new()),
        stream_release: Arc::new(Notify::new()),
    });
    let host_caps: BTreeSet<String> = CAPS.iter().map(|s| (*s).to_string()).collect();
    let primary_scope = AbiExecutionScope::root("sess-rpc-lease");
    let other_scope = AbiExecutionScope::root("sess-other");
    let init_lease = router.register_lease("lease-init", "rpc-hardening", 7, "sess-rpc-lease");
    let other_bus_lease =
        router.register_lease("lease-bus-other", "rpc-hardening", 7, "sess-other");

    let generation = RpcRuntimeAdapter::new()
        .load_generation(
            loom_ext::abi::LoadGenerationRequest::new(
                7,
                vec![hardening_spec()],
                host_caps.clone(),
                Arc::clone(&router) as Arc<dyn HostServiceRouter>,
            )
            .with_scope(primary_scope.clone())
            .with_leases(BTreeMap::from([("rpc-hardening".to_string(), init_lease)])),
        )
        .await
        .unwrap();

    generation
        .dispatch_bus(
            loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
                topic: "demo/ping".to_string(),
                payload: json!({ "ok": true }),
                sender: "host".to_string(),
                generation: 7,
                scope: other_scope,
            })
            .with_leases(BTreeMap::from([(
                "rpc-hardening".to_string(),
                other_bus_lease,
            )])),
        )
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if router
            .seen_phases
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m == "bus_ping")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let seen = router.seen_phases.lock().unwrap().clone();
    assert!(
        seen.contains(&("bus_ping".to_string(), "sess-other".to_string())),
        "expected bus_ping to execute under sess-other, got {seen:?}"
    );

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_dual_session_tool_and_hook_calls_with_same_provider_call_id_stay_isolated() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DualBlockRouter {
        entered: AtomicUsize,
        both_entered: Arc<Notify>,
        release: Arc<Notify>,
        seen_sessions: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HostServiceRouter for DualBlockRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            if call.service == "custom" && call.method == "block" {
                self.seen_sessions
                    .lock()
                    .unwrap()
                    .push(call.scope.session_id.clone());
                if self.entered.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
                    self.both_entered.notify_waiters();
                }
                tokio::select! {
                    _ = self.release.notified() => Ok(json!({ "session": call.scope.session_id })),
                    _ = call.cancel.cancelled() => Err(ServiceError::Cancelled),
                }
            } else {
                Ok(json!({ "ok": true }))
            }
        }

        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            vec!["custom".to_string()]
        }
    }

    let both_entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let router = Arc::new(DualBlockRouter {
        entered: AtomicUsize::new(0),
        both_entered: Arc::clone(&both_entered),
        release: Arc::clone(&release),
        seen_sessions: Mutex::new(Vec::new()),
    });
    let host_caps: BTreeSet<String> = CAPS.iter().map(|s| (*s).to_string()).collect();
    let generation = RpcRuntimeAdapter::new()
        .load_generation(
            loom_ext::abi::LoadGenerationRequest::new(
                11,
                vec![hardening_spec()],
                host_caps.clone(),
                Arc::clone(&router) as Arc<dyn HostServiceRouter>,
            )
            .with_scope(AbiExecutionScope::root("sess-init")),
        )
        .await
        .unwrap();

    // 1. Concurrent dual-session RpcAbiTool calls with identical provider call_id.
    let contrib_a = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("sess-tool-a")),
    );
    let contrib_b = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("sess-tool-b")),
    );
    let tool_a = contrib_a
        .tools()
        .find(|t| t.tool.name() == "invoke_blocking")
        .unwrap()
        .tool
        .clone();
    let tool_b = contrib_b
        .tools()
        .find(|t| t.tool.name() == "invoke_blocking")
        .unwrap()
        .tool
        .clone();

    let ctx_a =
        loom_core::ToolContext::new("call_shared_1", "invoke_blocking", CancellationToken::new());
    let ctx_b =
        loom_core::ToolContext::new("call_shared_1", "invoke_blocking", CancellationToken::new());

    let ta = tokio::spawn(async move { tool_a.execute(json!({}), ctx_a).await });
    let tb = tokio::spawn(async move { tool_b.execute(json!({}), ctx_b).await });

    tokio::time::timeout(Duration::from_secs(3), both_entered.notified())
        .await
        .expect("both tool calls should enter block");
    release.notify_waiters();

    let res_a = tokio::time::timeout(Duration::from_secs(3), ta)
        .await
        .unwrap()
        .unwrap();
    let res_b = tokio::time::timeout(Duration::from_secs(3), tb)
        .await
        .unwrap()
        .unwrap();
    assert!(!res_a.is_error && !res_b.is_error);
    let mut tool_sessions = router.seen_sessions.lock().unwrap().clone();
    tool_sessions.sort();
    assert_eq!(
        tool_sessions,
        vec!["sess-tool-a".to_string(), "sess-tool-b".to_string()]
    );

    // 2. Concurrent dual-session RpcAbiHook before_tool_call with identical provider call_id.
    router.entered.store(0, Ordering::SeqCst);
    router.seen_sessions.lock().unwrap().clear();
    let hook_a = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            AbiExecutionScope::root("sess-hook-a"),
        ))
        .hooks()
        .next()
        .unwrap()
        .hook
        .clone();
    let hook_b = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
            AbiExecutionScope::root("sess-hook-b"),
        ))
        .hooks()
        .next()
        .unwrap()
        .hook
        .clone();

    let make_payload = || ToolCallPayload {
        call_id: "call_shared_1".to_string(),
        tool_name: "hook_blocking".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
        spec: ToolSpec {
            name: "hook_blocking".to_string(),
            description: "test".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
            result_compactability: loom_core::ResultCompactability::Default,
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: ToolAnnotations::default(),
        },
        origin: None,
        namespace: None,
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
        read_only: false,
    };

    let ha = tokio::spawn(async move {
        let mut payload = make_payload();
        hook_a
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut payload)
            .await
    });
    let hb = tokio::spawn(async move {
        let mut payload = make_payload();
        hook_b
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut payload)
            .await
    });

    tokio::time::timeout(Duration::from_secs(3), both_entered.notified())
        .await
        .expect("both hook calls should enter block");
    release.notify_waiters();

    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), ha)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        ToolGate::Allow
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), hb)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        ToolGate::Allow
    ));
    let mut hook_sessions = router.seen_sessions.lock().unwrap().clone();
    hook_sessions.sort();
    assert_eq!(
        hook_sessions,
        vec!["sess-hook-a".to_string(), "sess-hook-b".to_string()]
    );

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
