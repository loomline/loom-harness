use loom_layout::WorkspaceLayout;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, LoomError, ToolCallContext, ToolContext,
};
use loom_ext::{
    ExtensionEvent, ExtensionUiAction, ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest,
    ExtensionUiResponse, UiDocument, UiNode,
};
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::json;
use tempfile::TempDir;

fn ext_dir(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("extensions")
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = ext_dir(workspace);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn write_package(workspace: &Path, name: &str, requires: &str, source: &str) {
    let root = ext_dir(workspace).join(name);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("manifest.toml"),
        format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nrequires = [{requires}]\nentry = \"main.lua\"\n"
        ),
    )
    .unwrap();
    std::fs::write(root.join("main.lua"), source).unwrap();
}

#[derive(Default)]
struct BrokerLog {
    shows: Vec<ExtensionUiRequest>,
    updates: Vec<(ExtensionUiHandle, UiDocument)>,
    closes: Vec<(ExtensionUiHandle, Option<String>)>,
    waits: Vec<ExtensionUiHandle>,
}

struct MockUiBroker {
    log: Mutex<BrokerLog>,
    response: ExtensionUiResponse,
    fail_show: Option<String>,
}

impl MockUiBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(BrokerLog::default()),
            response: ExtensionUiResponse {
                action: ExtensionUiAction::Submitted,
                values: [
                    ("target".to_string(), json!("prod")),
                    ("confirm".to_string(), json!(true)),
                ]
                .into_iter()
                .collect(),
            },
            fail_show: None,
        })
    }

    fn failing_show(message: &str) -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(BrokerLog::default()),
            response: ExtensionUiResponse {
                action: ExtensionUiAction::Cancelled,
                values: Default::default(),
            },
            fail_show: Some(message.to_string()),
        })
    }
}

#[async_trait]
impl ExtensionUiBroker for MockUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let mut log = self.log.lock().unwrap();
        if let Some(message) = &self.fail_show {
            return Err(LoomError::new(ErrorKind::Internal, message.clone()));
        }
        let handle = ExtensionUiHandle {
            request_id: format!("req-{}", log.shows.len() + 1),
            extension: request.extension.clone(),
            generation: request.generation,
        };
        log.shows.push(request);
        Ok(handle)
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .updates
            .push((handle.clone(), document));
        Ok(())
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .closes
            .push((handle.clone(), reason));
        Ok(())
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.log.lock().unwrap().waits.push(handle.clone());
        // Exercises the helper runtime's timer as a real broker wait does.
        tokio::time::sleep(Duration::from_millis(1)).await;
        Ok(self.response.clone())
    }
}

fn host_with_broker(
    source: &str,
    broker: Option<Arc<dyn ExtensionUiBroker>>,
) -> (TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let mut options = ExtensionOptions::default().with_workspace_trusted(true);
    if let Some(broker) = broker {
        options = options.with_ui_broker(broker);
    }
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    (dir, host)
}

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

const LIFECYCLE_SCRIPT: &str = r#"
loom.register_command{
  name = "deploy",
  execute = function(args, ctx)
    local handle = ctx.show_ui{
      title = "Deploy",
      body = {
        {
          type = "select",
          id = "target",
          label = "Target",
          options = { "staging", "prod" },
          default = "staging",
        },
        { type = "confirm", id = "confirm", label = "Proceed?" },
      },
    }
    ctx.update_ui(handle, {
      title = "Deploying",
      body = { { type = "text", text = "updated" } },
    })
    ctx.close_ui(handle, "done")
    local response = ctx.wait_ui(handle)
    return response.action
      .. ":" .. tostring(response.values.target)
      .. ":" .. tostring(response.values.confirm)
      .. ":" .. handle.request_id
      .. ":" .. tostring(handle.generation)
  end,
}
loom.register_command{
  name = "confirm",
  execute = function(args, ctx)
    local response = ctx.request_ui{ body = {} }
    return response.action .. ":" .. tostring(response.values.target)
  end,
}
loom.register_command{
  name = "close_default",
  execute = function(args, ctx)
    local handle = ctx.show_ui{ body = {} }
    ctx.close_ui(handle)
    return handle.request_id
  end,
}
"#;

#[tokio::test]
async fn lua_command_requests_ui_and_values_roundtrip() {
    let broker = MockUiBroker::new();
    let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
    let (_dir, host) = host_with_broker(LIFECYCLE_SCRIPT, Some(broker_dyn));
    let set = host.current();

    let info = set
        .extensions()
        .into_iter()
        .find(|info| info.name == "ext")
        .expect("loose extension metadata");
    assert!(
        info.capabilities.contains(&"ui:request".to_string()),
        "loose scripts must receive ui:request: {:?}",
        info.capabilities
    );

    let output = set.run_command("deploy", "").await.unwrap();
    assert_eq!(output.as_deref(), Some("submitted:prod:true:req-1:1"));
    let output = set.run_command("confirm", "").await.unwrap();
    assert_eq!(output.as_deref(), Some("submitted:prod"));
    let output = set.run_command("close_default", "").await.unwrap();
    assert_eq!(output.as_deref(), Some("req-3"));
    assert!(set.take_runtime_errors().is_empty());

    let log = broker.log.lock().unwrap();
    assert_eq!(log.shows.len(), 3);
    assert_eq!(
        log.shows[0],
        ExtensionUiRequest {
            extension: "ext".to_string(),
            generation: 1,
            document: UiDocument {
                title: Some("Deploy".to_string()),
                body: vec![
                    UiNode::Select {
                        id: "target".to_string(),
                        label: "Target".to_string(),
                        options: vec!["staging".to_string(), "prod".to_string()],
                        default: Some("staging".to_string()),
                    },
                    UiNode::Confirm {
                        id: "confirm".to_string(),
                        label: "Proceed?".to_string(),
                        default: None,
                    },
                ],
            },
        }
    );
    assert_eq!(
        log.shows[1].document,
        UiDocument {
            title: None,
            body: vec![]
        }
    );
    assert_eq!(
        log.shows[2].document,
        UiDocument {
            title: None,
            body: vec![]
        }
    );

    assert_eq!(log.updates.len(), 1);
    assert_eq!(
        log.updates[0].1,
        UiDocument {
            title: Some("Deploying".to_string()),
            body: vec![UiNode::Text {
                text: "updated".to_string(),
                link: None,
            }],
        }
    );
    assert_eq!(
        log.closes,
        vec![
            (
                ExtensionUiHandle {
                    request_id: "req-1".to_string(),
                    extension: "ext".to_string(),
                    generation: 1,
                },
                Some("done".to_string()),
            ),
            (
                ExtensionUiHandle {
                    request_id: "req-3".to_string(),
                    extension: "ext".to_string(),
                    generation: 1,
                },
                None,
            ),
        ]
    );
    assert_eq!(
        log.waits,
        vec![
            ExtensionUiHandle {
                request_id: "req-1".to_string(),
                extension: "ext".to_string(),
                generation: 1,
            },
            ExtensionUiHandle {
                request_id: "req-2".to_string(),
                extension: "ext".to_string(),
                generation: 1,
            },
        ]
    );
}

#[tokio::test]
async fn lua_tool_hook_and_event_contexts_expose_ui() {
    let source = r#"
loom.register_tool{
  name = "ui_tool",
  execute = function(args, ctx)
    return "tool:" .. ctx.request_ui{ title = "tool", body = {} }.values.target
  end,
}
loom.on("before_tool_call", function(ev, ctx)
  if ev.tool_name == "ui_tool" then
    ctx.request_ui{ title = "hook", body = {} }
  end
end)
loom.on("agent_start", function(ev, ctx)
  ctx.request_ui{ title = "event", body = {} }
end)
"#;
    let broker = MockUiBroker::new();
    let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
    let (_dir, host) = host_with_broker(source, Some(broker_dyn));
    let set = host.current();

    let hooks = set.hooks();
    assert_eq!(hooks.len(), 2, "transform hook plus event dispatch hook");
    let mut call = ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: "ui_tool".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
    };
    for hook in &hooks {
        hook.before_tool_call(&mut call).await.unwrap();
    }

    let tool = set.tools()[0].clone();
    let result = tool.execute(json!({}), tool_ctx("ui_tool")).await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(text_of(&result), "tool:prod");

    set.snapshot()
        .notify_event(&ExtensionEvent::AgentStart)
        .await
        .unwrap();
    assert!(set.take_runtime_errors().is_empty());

    let log = broker.log.lock().unwrap();
    let titles: Vec<Option<String>> = log
        .shows
        .iter()
        .map(|request| request.document.title.clone())
        .collect();
    assert_eq!(
        titles,
        vec![
            Some("hook".to_string()),
            Some("tool".to_string()),
            Some("event".to_string()),
        ]
    );
    assert_eq!(log.waits.len(), 3);
}

#[tokio::test]
async fn lua_ui_failures_surface_capability_broker_and_document_errors() {
    let no_broker_source = r#"
loom.register_command{
  name = "ask",
  execute = function(args, ctx)
    return ctx.request_ui{ body = {} }.values.target
  end,
}
loom.register_command{
  name = "bad_document",
  execute = function(args, ctx)
    local ok, err = pcall(function()
      return ctx.request_ui{ body = { { type = "bogus" } } }
    end)
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#;
    let (_dir, host) = host_with_broker(no_broker_source, None);
    let set = host.current();
    let error = set.run_command("ask", "").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert!(
        error.message.contains("has no UI broker"),
        "{}",
        error.message
    );
    assert!(error.message.contains("request_ui"), "{}", error.message);
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "command:ask");

    let output = set.run_command("bad_document", "").await.unwrap();
    let output = output.unwrap();
    assert!(output.contains("invalid UI document"), "{output}");

    let broker = MockUiBroker::new();
    let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "ui_pkg",
        "\"command:register\"",
        r#"
loom.register_command{
  name = "pkg_ask",
  execute = function(args, ctx)
    return ctx.request_ui{ body = {} }.values.target
  end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_ui_broker(broker_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    let info = set
        .extensions()
        .into_iter()
        .find(|info| info.name == "ui_pkg")
        .expect("package metadata");
    assert_eq!(info.capabilities, vec!["command:register".to_string()]);
    let error = set.run_command("pkg_ask", "").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert!(
        error.message.contains("missing capability: ui:request"),
        "{}",
        error.message
    );
    assert!(broker.log.lock().unwrap().shows.is_empty());

    let failing_source = r#"
loom.register_command{
  name = "fail",
  execute = function(args, ctx)
    return ctx.request_ui{ body = {} }.values.target
  end,
}
"#;
    let broker = MockUiBroker::failing_show("broker rejected the request");
    let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
    let (_dir, host) = host_with_broker(failing_source, Some(broker_dyn));
    let set = host.current();
    let error = set.run_command("fail", "").await.unwrap_err();
    assert!(
        error
            .message
            .contains("request_ui: broker rejected the request"),
        "{}",
        error.message
    );
    assert!(broker.log.lock().unwrap().shows.is_empty());
}

#[tokio::test]
async fn stale_lua_context_ui_calls_are_rejected() {
    let source = r#"
loom.register_tool{
  name = "stale_ui",
  execute = function(args, ctx)
    local handle = { request_id = "req-1", extension = "ext", generation = 1 }
    local ops = {
      show = function() return ctx.show_ui{ body = {} } end,
      update = function() return ctx.update_ui(handle, { body = {} }) end,
      close = function() return ctx.close_ui(handle, "late") end,
      wait = function() return ctx.wait_ui(handle) end,
      request = function() return ctx.request_ui{ body = {} } end,
    }
    local ok, err = pcall(ops[args.op])
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#;
    let broker = MockUiBroker::new();
    let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_ui_broker(broker_dyn)
            .with_workspace_trusted(true),
    );
    let set_v1 = host.current();
    let old_tool = set_v1.tools()[0].clone();

    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"fresh\", execute = function() return \"v2\" end }\n",
    );
    assert!(host.reload_if_changed());
    assert_eq!(host.current().generation(), 2);

    for op in ["show", "update", "close", "wait", "request"] {
        let result = old_tool
            .execute(json!({"op": op}), tool_ctx("stale_ui"))
            .await;
        assert!(!result.is_error, "{op}: {}", text_of(&result));
        let text = text_of(&result);
        assert!(
            text.contains("stale extension generation"),
            "{op}: expected stale error, got {text}"
        );
        assert!(!text.contains("unexpected success"), "{op}: {text}");
    }
    let log = broker.log.lock().unwrap();
    assert!(log.shows.is_empty());
    assert!(log.updates.is_empty());
    assert!(log.closes.is_empty());
    assert!(log.waits.is_empty());
}
