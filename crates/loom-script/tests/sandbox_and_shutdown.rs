use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ContentBlock, Message, PromptSection, SystemPrompt, ToolContext,
};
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
        .load_generation(1, &[spec], &caps(&[TOOL_REGISTER]), router)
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
                .load_generation(1, &[spec], &caps(&[TOOL_REGISTER, UI_REQUEST]), router)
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
        .load_generation(
            1,
            &[spec_a, spec_b],
            &caps(&[EVENT_SUBSCRIBE, HOOK_REGISTER]),
            Arc::clone(&router) as Arc<dyn HostServiceRouter>,
        )
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    generation
        .dispatch_lifecycle(
            LifecycleEvent::AgentSettled {
                branch: None,
                reason: None,
                error: None,
            },
            AbiExecutionScope::root("sess-refusal"),
        )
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
async fn compaction_and_system_prompt_middleware_unblock_on_vm_shutdown() {
    for point in ["compaction", "system_prompt"] {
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
        let spec = lua_spec(
            &dir,
            &format!("mw-{point}"),
            &script,
            &[MIDDLEWARE_REGISTER, UI_REQUEST],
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
                .load_generation(
                    1,
                    &[spec],
                    &caps(&[MIDDLEWARE_REGISTER, UI_REQUEST]),
                    router,
                )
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
            if point == "compaction" {
                mw.compaction(
                    vec![Message::user("hi")],
                    Box::new(|_| Box::pin(async { Ok("ok".to_string()) })),
                )
                .await
                .map(|_| ())
            } else {
                mw.system_prompt(
                    SystemPrompt {
                        sections: vec![PromptSection::new("sys", "sys", "sys")],
                    },
                    Box::new(|p| Box::pin(async move { Ok(p) })),
                )
                .await
                .map(|_| ())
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
        .expect("shutdown must cancel compaction/system_prompt middleware promptly")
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
