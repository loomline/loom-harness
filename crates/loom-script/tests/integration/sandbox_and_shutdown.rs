use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, Message, ToolContext};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, EVENT_SUBSCRIBE, ExtensionLoadSpec,
    ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, LifecycleEvent, MIDDLEWARE_REGISTER,
    RuntimeAdapter, SERVICE_INPUT_ADMISSION, SERVICE_UI, ServiceCall, ServiceError, TOOL_REGISTER,
    TURN_REQUEST, UI_REQUEST,
};
use loom_script::isolated::LuaRuntimeAdapter;
use serde_json::{Value, json};
use tempfile::TempDir;

fn lua_spec(dir: &TempDir, id: &str, script: &str, requires: &[&str]) -> ExtensionLoadSpec {
    let root = dir.path().join(id);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("main.lua"), script).unwrap();
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            entry: Some("main.lua".to_string()),
            requires: requires.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: Some(root),
        config: Value::Null,
        consented_capabilities: None,
    }
}

fn caps(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|s| (*s).to_string()).collect()
}

struct HangingUiRouter {
    wait_started: Arc<tokio::sync::Notify>,
    ignore_cancel: bool,
    calls: AtomicUsize,
}

#[async_trait]
impl HostServiceRouter for HangingUiRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if call.service == SERVICE_UI && call.method == "show" {
            return Ok(json!({ "handle": "ui-1" }));
        }
        if call.service == SERVICE_UI && call.method == "wait" {
            self.wait_started.notify_one();
            if self.ignore_cancel {
                std::future::pending::<()>().await;
            } else {
                call.cancel.cancelled().await;
            }
            return Err(ServiceError::Cancelled);
        }
        if call.service == SERVICE_INPUT_ADMISSION && call.method == "request_input" {
            return Err(ServiceError::CapabilityDenied {
                capability: TURN_REQUEST.to_string(),
            });
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, service: &str) -> bool {
        matches!(service, SERVICE_UI | SERVICE_INPUT_ADMISSION)
    }

    fn service_names(&self) -> Vec<String> {
        vec![SERVICE_UI.to_string(), SERVICE_INPUT_ADMISSION.to_string()]
    }
}

struct RefusalRecorderRouter {
    results: Mutex<Vec<String>>,
}

#[async_trait]
impl HostServiceRouter for RefusalRecorderRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == SERVICE_INPUT_ADMISSION && call.method == "request_input" {
            return Err(ServiceError::CapabilityDenied {
                capability: TURN_REQUEST.to_string(),
            });
        }
        if call.service == "record" {
            let msg = call
                .params
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            self.results.lock().unwrap().push(msg);
            return Ok(json!({ "ok": true }));
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, service: &str) -> bool {
        matches!(service, SERVICE_INPUT_ADMISSION | "record")
    }

    fn service_names(&self) -> Vec<String> {
        vec![SERVICE_INPUT_ADMISSION.to_string(), "record".to_string()]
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

#[tokio::test]
async fn sandbox_blocks_dangerous_stdlib_while_preserving_time_helpers() {
    let dir = TempDir::new().unwrap();
    let script = r#"
loom.register_tool({
  name = "probe",
  description = "probe sandbox",
  parameters = { type = "object", properties = {} },
  execute = function(_, _ctx)
    local req_ok, req_os = pcall(require, "os")
    local req_os_exec = req_ok and type(req_os) == "table" and req_os.execute ~= nil
    local out = {
      io_nil = io == nil,
      debug_nil = debug == nil,
      loadfile_nil = loadfile == nil,
      dofile_nil = dofile == nil,
      os_execute_nil = os.execute == nil,
      os_remove_nil = os.remove == nil,
      os_getenv_nil = os.getenv == nil,
      pkg_loadlib_nil = package.loadlib == nil,
      pkg_cpath_empty = package.cpath == "",
      req_os_execute_nil = not req_os_exec,
      has_time = type(os.time()) == "number",
      has_date = type(os.date("%Y")) == "string",
      has_clock = type(os.clock()) == "number",
      has_difftime = type(os.difftime(10, 5)) == "number",
    }
    return { content = loom.json.encode(out) }
  end
})
"#;
    let spec = lua_spec(&dir, "sandbox-ext", script, &[TOOL_REGISTER]);
    let router = Arc::new(HangingUiRouter {
        wait_started: Arc::new(tokio::sync::Notify::new()),
        ignore_cancel: false,
        calls: AtomicUsize::new(0),
    });
    let generation = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(&[TOOL_REGISTER]),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let tool = generation
        .contributions()
        .tools()
        .next()
        .unwrap()
        .tool
        .clone();
    let res = tool
        .execute(
            json!({}),
            ToolContext {
                call_id: "c1".into(),
                tool_name: "probe".into(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{res:?}");
    let parsed: Value = serde_json::from_str(&text_of(&res)).unwrap();
    for key in [
        "io_nil",
        "debug_nil",
        "loadfile_nil",
        "dofile_nil",
        "os_execute_nil",
        "os_remove_nil",
        "os_getenv_nil",
        "pkg_loadlib_nil",
        "pkg_cpath_empty",
        "req_os_execute_nil",
        "has_time",
        "has_date",
        "has_clock",
        "has_difftime",
    ] {
        assert_eq!(parsed[key], json!(true), "expected {key} == true: {parsed}");
    }
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn shutdown_while_blocked_in_wait_ui_returns_promptly_without_deadlock() {
    for ignore_cancel in [false, true] {
        let dir = TempDir::new().unwrap();
        let script = r#"
loom.register_tool({
  name = "waiter",
  description = "blocks in wait_ui",
  parameters = { type = "object", properties = {} },
  execute = function(_, ctx)
    ctx.wait_ui("ui-1")
    return "done"
  end
})
"#;
        let spec = lua_spec(&dir, "wait-ext", script, &[TOOL_REGISTER, UI_REQUEST]);
        let wait_started = Arc::new(tokio::sync::Notify::new());
        let router = Arc::new(HangingUiRouter {
            wait_started: Arc::clone(&wait_started),
            ignore_cancel,
            calls: AtomicUsize::new(0),
        });
        let generation = Arc::new(
            LuaRuntimeAdapter::new()
                .with_callback_timeout(Duration::from_secs(30))
                .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                    1,
                    vec![spec],
                    caps(&[TOOL_REGISTER, UI_REQUEST]),
                    router,
                ))
                .await
                .unwrap(),
        );
        let tool = generation
            .contributions()
            .tools()
            .next()
            .unwrap()
            .tool
            .clone();
        let task = tokio::spawn(async move {
            tool.execute(
                json!({}),
                ToolContext {
                    call_id: "c-wait".into(),
                    tool_name: "waiter".into(),
                    cancel: CancellationToken::new(),
                    ..Default::default()
                },
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(3), wait_started.notified())
            .await
            .expect("tool should enter wait_ui");

        let started = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(3),
            generation.shutdown(Duration::from_millis(500)),
        )
        .await
        .expect("shutdown must not deadlock while VM is blocked in wait_ui")
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));

        let res = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("blocked tool call must unwind on shutdown")
            .unwrap();
        assert!(res.is_error, "{res:?}");
    }
}

#[tokio::test]
async fn settled_refusal_targets_only_refusing_extension() {
    let dir = TempDir::new().unwrap();
    let script_a = r#"
loom.on("agent_settled", function(_ev, _ctx)
  return {
    action = "continue",
    input = {
      idempotency_key = "req-a",
      input = "hello"
    }
  }
end)
loom.on("extension_input_result", function(ev, ctx)
  ctx.invoke("record", "push", { msg = "ext-a:" .. tostring(ev.request_id) })
end)
"#;
    let script_b = r#"
loom.on("extension_input_result", function(ev, ctx)
  ctx.invoke("record", "push", { msg = "ext-b:" .. tostring(ev.request_id) })
end)
"#;
    let spec_a = lua_spec(&dir, "ext-a", script_a, &[EVENT_SUBSCRIBE]);
    let spec_b = lua_spec(&dir, "ext-b", script_b, &[EVENT_SUBSCRIBE]);
    let router = Arc::new(RefusalRecorderRouter {
        results: Mutex::new(Vec::new()),
    });
    let generation = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec_a, spec_b],
            caps(&[EVENT_SUBSCRIBE, HOOK_REGISTER]),
            Arc::clone(&router) as Arc<dyn HostServiceRouter>,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::AgentSettled {
                branch: None,
                reason: None,
                error: None,
            },
            AbiExecutionScope::root("sess-refusal"),
        ))
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !router.results.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(40)).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let recorded = router.results.lock().unwrap().clone();
    assert_eq!(recorded, vec!["ext-a:req-a".to_string()]);
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn model_and_tool_middleware_unblock_on_vm_shutdown() {
    for point in ["model_call", "tool_call"] {
        let dir = TempDir::new().unwrap();
        let script = format!(
            r#"
loom.register_middleware({{
  name = "mw-{point}",
  {point} = function(_input, ctx)
    ctx.wait_ui("ui-1")
    return nil
  end
}})
"#
        );
        let req_cap = if point == "model_call" {
            loom_ext::abi::MODEL_REQUEST
        } else {
            loom_ext::abi::TOOL_INTERCEPT
        };
        let spec = lua_spec(
            &dir,
            &format!("mw-{point}"),
            &script,
            &[MIDDLEWARE_REGISTER, req_cap, UI_REQUEST],
        );
        let wait_started = Arc::new(tokio::sync::Notify::new());
        let router = Arc::new(HangingUiRouter {
            wait_started: Arc::clone(&wait_started),
            ignore_cancel: true,
            calls: AtomicUsize::new(0),
        });
        let generation = Arc::new(
            LuaRuntimeAdapter::new()
                .with_callback_timeout(Duration::from_secs(30))
                .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                    1,
                    vec![spec],
                    caps(&[MIDDLEWARE_REGISTER, req_cap, UI_REQUEST]),
                    router,
                ))
                .await
                .unwrap(),
        );
        let mw = generation
            .contributions()
            .middlewares()
            .next()
            .unwrap()
            .middleware
            .clone();
        let task = tokio::spawn(async move {
            use futures::StreamExt;
            let exec = loom_core::ExecutionRef::new("s1", "a", "i");
            let ctrl = loom_core::ExecutionControl::default();
            if point == "model_call" {
                let ctx = loom_core::MiddlewareContext::new(
                    &exec,
                    &ctrl,
                    None,
                    loom_core::MiddlewarePoint::ModelCall,
                    1,
                );
                let mut stream = mw
                    .model_call(
                        &ctx,
                        loom_core::ModelRequest {
                            model: "m".into(),
                            messages: vec![Message::user("hi")],
                            ..Default::default()
                        },
                        loom_core::Next::new(
                            loom_core::MiddlewarePoint::ModelCall,
                            "mw",
                            1,
                            |_| panic!("next must not run"),
                        ),
                    )
                    .await;
                match stream.next().await {
                    Some(loom_core::ModelEvent::Error(e)) => Err(e),
                    _ => Ok(()),
                }
            } else {
                let ctx = loom_core::MiddlewareContext::new(
                    &exec,
                    &ctrl,
                    None,
                    loom_core::MiddlewarePoint::ToolCall,
                    1,
                );
                let res = mw
                    .tool_call(
                        &ctx,
                        loom_core::ToolCallContext::new(
                            "c1",
                            "t1",
                            json!({}),
                            CancellationToken::new(),
                        ),
                        loom_core::Next::new(loom_core::MiddlewarePoint::ToolCall, "mw", 1, |_| {
                            panic!("next must not run")
                        }),
                    )
                    .await;
                if let Some(e) = res.error {
                    Err(e)
                } else {
                    Ok(())
                }
            }
        });

        tokio::time::timeout(Duration::from_secs(3), wait_started.notified())
            .await
            .expect("middleware should enter wait_ui");
        tokio::time::timeout(
            Duration::from_secs(3),
            generation.shutdown(Duration::from_millis(500)),
        )
        .await
        .expect("shutdown must cancel model_call/tool_call middleware promptly")
        .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            outcome.is_err(),
            "expected cancellation error, got {outcome:?}"
        );
    }
}

#[tokio::test]
async fn sandbox_blocks_host_require_bytecode_load_string_dump_and_oversized_alloc() {
    let dir = TempDir::new().unwrap();
    let outside = dir.path().join("host_secret.lua");
    fs::write(&outside, "return 'host-escaped'").unwrap();
    let outside_dir = dir.path().to_string_lossy().replace('\\', "\\\\");
    let script = format!(
        r#"
loom.register_tool({{
  name = "probe_escape",
  description = "probe sandbox escapes",
  parameters = {{ type = "object", properties = {{}} }},
  execute = function(_, _ctx)
    package.path = "{outside_dir}/?.lua"
    local req_ok, _ = pcall(require, "host_secret")
    local bc_fn, bc_err = load("\x1bLua\x54\x00")
    local mode_b_fn, mode_b_err = load("return 1", "x", "b")
    local mode_bt_fn, mode_bt_err = load("return 1", "x", "bt")
    local text_fn, text_err = load("return 2 + 2")
    local text_ok = text_fn ~= nil and text_fn() == 4
    local alloc_ok, alloc_err = pcall(string.rep, "a", 128 * 1024 * 1024)
    local out = {{
      searchpath_nil = package.searchpath == nil,
      searcher_2_nil = package.searchers[2] == nil,
      require_blocked = not req_ok,
      string_dump_nil = string.dump == nil,
      bytecode_blocked = bc_fn == nil and type(bc_err) == "string",
      mode_b_blocked = mode_b_fn == nil and type(mode_b_err) == "string",
      mode_bt_blocked = mode_bt_fn == nil and type(mode_bt_err) == "string",
      text_load_works = text_ok and text_err == nil,
      oversized_alloc_blocked = not alloc_ok and type(alloc_err) == "string",
    }}
    return {{ content = loom.json.encode(out) }}
  end
}})
"#
    );
    let spec = lua_spec(&dir, "escape-ext", &script, &[TOOL_REGISTER]);
    let router = Arc::new(HangingUiRouter {
        wait_started: Arc::new(tokio::sync::Notify::new()),
        ignore_cancel: false,
        calls: AtomicUsize::new(0),
    });
    let generation = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(&[TOOL_REGISTER]),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let tool = generation
        .contributions()
        .tools()
        .next()
        .unwrap()
        .tool
        .clone();
    let res = tool
        .execute(
            json!({}),
            ToolContext {
                call_id: "c-esc".into(),
                tool_name: "probe_escape".into(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{res:?}");
    let parsed: Value = serde_json::from_str(&text_of(&res)).unwrap();
    for key in [
        "searchpath_nil",
        "searcher_2_nil",
        "require_blocked",
        "string_dump_nil",
        "bytecode_blocked",
        "mode_b_blocked",
        "mode_bt_blocked",
        "text_load_works",
        "oversized_alloc_blocked",
    ] {
        assert_eq!(parsed[key], json!(true), "expected {key} == true: {parsed}");
    }

    // Also verify default package.path starts empty on a fresh VM.
    let path_check_script = r#"
loom.register_tool({
  name = "check_path",
  description = "check package.path",
  parameters = { type = "object", properties = {} },
  execute = function(_, _ctx)
    return { content = tostring(package.path) }
  end
})
"#;
    let spec2 = lua_spec(&dir, "path-ext", path_check_script, &[TOOL_REGISTER]);
    let router2 = Arc::new(HangingUiRouter {
        wait_started: Arc::new(tokio::sync::Notify::new()),
        ignore_cancel: false,
        calls: AtomicUsize::new(0),
    });
    let gen2 = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec2],
            caps(&[TOOL_REGISTER]),
            router2,
        ))
        .await
        .unwrap();
    let tool2 = gen2.contributions().tools().next().unwrap().tool.clone();
    let res2 = tool2
        .execute(
            json!({}),
            ToolContext {
                call_id: "c-path".into(),
                tool_name: "check_path".into(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(!res2.is_error, "{res2:?}");
    assert_eq!(text_of(&res2), "");
    gen2.shutdown(Duration::from_millis(200)).await.unwrap();
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn shutdown_cancels_in_flight_set_state_call() {
    struct BlockingSessionLogRouter {
        started: Arc<tokio::sync::Notify>,
        cancelled: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl HostServiceRouter for BlockingSessionLogRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            if call.service == loom_ext::abi::SERVICE_SESSION_LOG && call.method == "set_state" {
                self.started.notify_one();
                call.cancel.cancelled().await;
                self.cancelled.notify_one();
                return Err(ServiceError::Cancelled);
            }
            Ok(json!({ "ok": true }))
        }

        fn supports_service(&self, service: &str) -> bool {
            service == loom_ext::abi::SERVICE_SESSION_LOG
        }

        fn service_names(&self) -> Vec<String> {
            vec![loom_ext::abi::SERVICE_SESSION_LOG.to_string()]
        }
    }

    let dir = TempDir::new().unwrap();
    let script = r#"
loom.register_tool({
  name = "state_writer",
  description = "blocks in loom.set_state",
  parameters = { type = "object", properties = {} },
  execute = function(_, _ctx)
    loom.set_state({ key = "k", value = { ok = true } })
    return "done"
  end
})
"#;
    let spec = lua_spec(&dir, "state-ext", script, &[TOOL_REGISTER]);
    let started = Arc::new(tokio::sync::Notify::new());
    let cancelled = Arc::new(tokio::sync::Notify::new());
    let router = Arc::new(BlockingSessionLogRouter {
        started: Arc::clone(&started),
        cancelled: Arc::clone(&cancelled),
    });
    let generation = Arc::new(
        LuaRuntimeAdapter::new()
            .with_callback_timeout(Duration::from_secs(30))
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps(&[TOOL_REGISTER]),
                router,
            ))
            .await
            .unwrap(),
    );
    let tool = generation
        .contributions()
        .tools()
        .next()
        .unwrap()
        .tool
        .clone();
    let task = tokio::spawn(async move {
        tool.execute(
            json!({}),
            ToolContext {
                call_id: "c-state".into(),
                tool_name: "state_writer".into(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("tool should enter set_state");
    tokio::time::timeout(
        Duration::from_secs(3),
        generation.shutdown(Duration::from_millis(500)),
    )
    .await
    .expect("shutdown must cancel blocked set_state call")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), cancelled.notified())
        .await
        .expect("set_state router call must observe cancellation");
    let res = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert!(res.is_error, "{res:?}");
}

#[tokio::test]
async fn set_generation_leases_applies_to_lifecycle_and_bus_without_explicit_maps() {
    use loom_ext::abi::{BusEnvelope, CallLease, SessionStartReason};
    use std::collections::BTreeMap;

    struct LeaseCheckingRouter {
        expected: String,
        seen: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HostServiceRouter for LeaseCheckingRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            let Some(lease) = call.lease.as_ref() else {
                return Err(ServiceError::LeaseInvalid {
                    reason: "missing lease".to_string(),
                });
            };
            if lease.as_str() != self.expected {
                return Err(ServiceError::LeaseInvalid {
                    reason: format!("unexpected lease `{}`", lease.as_str()),
                });
            }
            if call.service == "record" {
                let tag = call
                    .params
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.seen.lock().unwrap().push(tag);
            }
            Ok(json!({ "ok": true }))
        }

        fn supports_service(&self, service: &str) -> bool {
            service == "record"
        }

        fn service_names(&self) -> Vec<String> {
            vec!["record".to_string()]
        }
    }

    let dir = TempDir::new().unwrap();
    let script = r#"
loom.on("session_start", function(_ev, ctx)
  ctx.invoke("record", "push", { tag = "lifecycle" })
end)
loom.bus.subscribe("demo/ping", function(_ev, ctx)
  ctx.invoke("record", "push", { tag = "bus" })
end)
"#;
    let spec = lua_spec(&dir, "lease-ext", script, &[EVENT_SUBSCRIBE]);
    let router = Arc::new(LeaseCheckingRouter {
        expected: "gen-lease-1".to_string(),
        seen: Mutex::new(Vec::new()),
    });
    let generation = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(&[EVENT_SUBSCRIBE]),
            Arc::clone(&router) as Arc<dyn HostServiceRouter>,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let leases = BTreeMap::from([("lease-ext".to_string(), CallLease::new("gen-lease-1"))]);
    generation.set_generation_leases(&leases);

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                session_id: Some("sess-gen".to_string()),
            },
            AbiExecutionScope::root("sess-gen"),
        ))
        .await
        .unwrap();
    generation
        .dispatch_bus(loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
            topic: "demo/ping".to_string(),
            payload: json!({ "n": 1 }),
            sender: "host".to_string(),
            generation: 1,
            scope: AbiExecutionScope::root("sess-gen"),
        }))
        .await
        .unwrap();

    let seen = router.seen.lock().unwrap().clone();
    assert_eq!(seen, vec!["lifecycle".to_string(), "bus".to_string()]);
    assert!(
        generation.take_runtime_errors().is_empty(),
        "expected no runtime errors"
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
