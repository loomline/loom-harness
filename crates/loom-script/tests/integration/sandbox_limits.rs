use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelAttemptContext, ModelEvent, ToolContext,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
    PROVIDER_REGISTER, RuntimeAdapter, ServiceCall, ServiceError, TOOL_REGISTER,
};
use loom_script::isolated::LuaRuntimeAdapter;
use serde_json::{Value, json};
use tempfile::TempDir;

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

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
async fn isolated_vm_omits_coroutine_and_terminates_infinite_loop_on_timeout_and_cancel() {
    let dir = TempDir::new().unwrap();
    let script = r#"
loom.register_tool({
  name = "check_coroutine",
  description = "asserts coroutine global is nil",
  parameters = { type = "object", properties = {} },
  execute = function(_, _ctx)
    return { content = tostring(coroutine == nil) }
  end
})
loom.register_tool({
  name = "spin",
  description = "infinite loop",
  parameters = { type = "object", properties = {} },
  execute = function(_, _ctx)
    while true do end
  end
})
"#;
    let spec = lua_spec(&dir, "coro-ext", script, &[TOOL_REGISTER]);
    let generation = LuaRuntimeAdapter::new()
        .with_callback_timeout(Duration::from_millis(120))
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(&[TOOL_REGISTER]),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let check = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "check_coroutine")
        .unwrap()
        .tool
        .clone();
    let check_res = check
        .execute(
            json!({}),
            ToolContext {
                call_id: "c-coro".into(),
                tool_name: "check_coroutine".into(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(!check_res.is_error, "{check_res:?}");
    assert_eq!(text_of(&check_res), "true");

    let spin = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "spin")
        .unwrap()
        .tool
        .clone();

    let timeout_res = spin
        .execute(
            json!({}),
            ToolContext {
                call_id: "c-timeout".into(),
                tool_name: "spin".into(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(timeout_res.is_error, "{timeout_res:?}");
    assert!(
        text_of(&timeout_res).contains("timed out"),
        "expected timeout error, got: {}",
        text_of(&timeout_res)
    );

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move {
        spin.execute(
            json!({}),
            ToolContext {
                call_id: "c-cancel".into(),
                tool_name: "spin".into(),
                cancel,
                ..Default::default()
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel_trigger.cancel();
    let cancel_res = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("spin must stop on cancel")
        .unwrap();
    assert!(cancel_res.is_error, "{cancel_res:?}");
    assert!(
        text_of(&cancel_res).contains("cancelled"),
        "expected cancelled error, got: {}",
        text_of(&cancel_res)
    );
    assert!(started.elapsed() < Duration::from_secs(1));

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn in_flight_lua_provider_stream_cancels_promptly() {
    let dir = TempDir::new().unwrap();
    let script = r#"
loom.register_provider({
  name = "spin_prov",
  models = { { id = "m1", provider = "spin_prov" } },
  stream = function(_req, emit)
    emit({ type = "text_delta", index = 0, delta = "started" })
    while true do end
  end
})
"#;
    let spec = lua_spec(&dir, "stream-cancel-ext", script, &[PROVIDER_REGISTER]);
    let generation = LuaRuntimeAdapter::new()
        .with_callback_timeout(Duration::from_secs(30))
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(&[PROVIDER_REGISTER]),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let provider = generation
        .contributions()
        .providers()
        .next()
        .unwrap()
        .provider
        .clone();
    let cancel = CancellationToken::new();
    let request = loom_core::ModelRequest {
        model: "m1".into(),
        messages: vec![Message::user("hi")],
        attempt: ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };

    let started = Instant::now();
    let mut stream = provider.stream(request);
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("initial delta arrives")
        .expect("stream still open");
    assert!(matches!(first, ModelEvent::TextDelta { .. }));

    cancel.cancel();
    let second = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("stream must cancel promptly well before 30s timeout")
        .expect("error event emitted on cancel");
    assert!(
        matches!(second, ModelEvent::Error(ref e) if e.message.contains("cancelled")),
        "expected cancellation error event, got {second:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "stream cancel took {:?}",
        started.elapsed()
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
