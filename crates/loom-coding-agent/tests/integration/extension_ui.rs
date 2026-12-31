use crate::app_server_support;
use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::app_server_support::{create_session, spawn_server};
use async_trait::async_trait;
use futures::stream;
use loom_app_server::{
    ExtensionUiBroker as HostUiBroker, ExtensionUiHandle as HostUiHandle,
    ExtensionUiRequest as HostUiRequest,
};
use loom_coding_agent::config::Config;
use loom_coding_agent::repl::run_repl_with_lines_mode;
use loom_coding_agent::session::CodingSession;
use loom_core::{CancellationToken, ContentBlock, ErrorKind, LoomError, ToolContext};
use loom_protocol::ui::{
    ExtensionUiAction as WireAction, ExtensionUiResponse as WireUiResponse,
    UiDocument as WireUiDocument,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn project_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

#[derive(Default)]
struct BrokerLog {
    shows: Vec<HostUiRequest>,
    updates: Vec<(HostUiHandle, WireUiDocument)>,
    closes: Vec<(HostUiHandle, Option<String>)>,
    waits: Vec<HostUiHandle>,
}

struct MockUiBroker {
    log: Mutex<BrokerLog>,
    response: WireUiResponse,
}

impl MockUiBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(BrokerLog::default()),
            response: WireUiResponse {
                action: WireAction::Submitted,
                action_id: None,
                values: [
                    ("target".to_string(), json!("prod")),
                    ("confirm".to_string(), json!(true)),
                ]
                .into_iter()
                .collect(),
            },
        })
    }
}

#[async_trait]
impl HostUiBroker for MockUiBroker {
    async fn show(&self, request: HostUiRequest) -> Result<HostUiHandle, LoomError> {
        let mut log = self.log.lock().unwrap();
        let handle = HostUiHandle {
            request_id: format!("wire-{}", log.shows.len() + 1),
            session_id: request.session_id.clone(),
            extension: request.extension.clone(),
            generation: request.generation,
        };
        log.shows.push(request);
        Ok(handle)
    }

    async fn update(
        &self,
        handle: &HostUiHandle,
        document: WireUiDocument,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .updates
            .push((handle.clone(), document));
        Ok(())
    }

    async fn close(&self, handle: &HostUiHandle, reason: Option<String>) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .closes
            .push((handle.clone(), reason));
        Ok(())
    }

    async fn wait(&self, handle: &HostUiHandle) -> Result<WireUiResponse, LoomError> {
        self.log.lock().unwrap().waits.push(handle.clone());
        Ok(self.response.clone())
    }
}

const UI_SCRIPT: &str = r#"
loom.register_command{
  name = "ask",
  execute = function(args, ctx)
    local response = ctx.request_ui{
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
    return response.action
      .. ":" .. tostring(response.values.target)
      .. ":" .. tostring(response.values.confirm)
  end,
}
loom.register_command{
  name = "lifecycle",
  execute = function(args, ctx)
    local handle = ctx.show_ui{ title = "Working", body = {} }
    ctx.update_ui(handle, {
      title = "Updated",
      body = { { type = "text", text = "step" } },
    })
    ctx.close_ui(handle, "done")
    local response = ctx.wait_ui(handle)
    return handle.request_id .. ":" .. response.action
  end,
}
"#;

#[tokio::test]
async fn lua_command_requests_ui_through_broker_installed_after_session_creation() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui.lua", UI_SCRIPT);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(project_config())
        .provider(provider)
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    let broker = MockUiBroker::new();
    // Installation happens after the extension host and contexts exist.
    session.set_extension_ui_broker(Some(broker.clone() as Arc<dyn HostUiBroker>));

    let output = session.run_command("ask", "").await.unwrap();
    assert_eq!(output, "submitted:prod:true");
    let output = session.run_command("lifecycle", "").await.unwrap();
    assert_eq!(output, "wire-2:submitted");
    assert!(session.take_extension_errors().is_empty());

    let log = broker.log.lock().unwrap();
    assert_eq!(log.shows.len(), 2);
    assert_eq!(log.shows[0].session_id, session_id);
    assert_eq!(log.shows[0].extension, "ui");
    assert_eq!(log.shows[0].generation, 1);
    assert_eq!(
        serde_json::to_value(&log.shows[0].document).unwrap(),
        json!({
            "title": "Deploy",
            "body": [
                {
                    "type": "select",
                    "id": "target",
                    "label": "Target",
                    "options": ["staging", "prod"],
                    "default": "staging"
                },
                {"type": "confirm", "id": "confirm", "label": "Proceed?"}
            ]
        })
    );
    assert_eq!(
        serde_json::to_value(&log.shows[1].document).unwrap(),
        json!({"title": "Working", "body": []})
    );

    assert_eq!(log.updates.len(), 1);
    let wire_handle = HostUiHandle {
        request_id: "wire-2".to_string(),
        session_id: session_id.clone(),
        extension: "ui".to_string(),
        generation: 1,
    };
    assert_eq!(log.updates[0].0, wire_handle);
    assert_eq!(
        serde_json::to_value(&log.updates[0].1).unwrap(),
        json!({"title": "Updated", "body": [{"type": "text", "text": "step"}]})
    );
    assert_eq!(
        log.closes,
        vec![(wire_handle.clone(), Some("done".to_string()))]
    );
    assert_eq!(
        log.waits,
        vec![
            HostUiHandle {
                request_id: "wire-1".to_string(),
                session_id: session_id.clone(),
                extension: "ui".to_string(),
                generation: 1,
            },
            wire_handle,
        ]
    );
}

#[tokio::test]
async fn lua_ui_without_broker_fails_immediately() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui.lua", UI_SCRIPT);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(project_config())
        .provider(provider)
        .build()
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(5), session.run_command("ask", ""))
        .await
        .expect("missing broker must fail without hanging")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert!(error.message.contains("no UI broker"), "{}", error.message);

    // Clearing an installed broker returns the session to fail-closed mode.
    let broker = MockUiBroker::new();
    session.set_extension_ui_broker(Some(broker.clone() as Arc<dyn HostUiBroker>));
    assert_eq!(
        session.run_command("ask", "").await.unwrap(),
        "submitted:prod:true"
    );
    session.set_extension_ui_broker(None);
    let error = tokio::time::timeout(Duration::from_secs(5), session.run_command("ask", ""))
        .await
        .expect("cleared broker must fail without hanging")
        .unwrap_err();
    assert!(error.message.contains("no UI broker"), "{}", error.message);
}

fn tool_text(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn stale_extension_tool_after_reload_cannot_use_ui() {
    let (_dir, workspace) = make_workspace();
    let tool_script = |name: &str| {
        format!(
            r#"
loom.register_tool{{
  name = "{name}",
  description = "UI tool",
  schema = {{ type = "object", properties = {{}} }},
  execute = function(args, ctx)
    local response = ctx.request_ui{{ title = "{name}", body = {{}} }}
    return response.action
  end,
}}
"#
        )
    };
    write_script(&workspace, "ui.lua", &tool_script("stale_ui"));
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(project_config())
        .provider(provider)
        .build()
        .unwrap();
    let broker = MockUiBroker::new();
    session.set_extension_ui_broker(Some(broker.clone() as Arc<dyn HostUiBroker>));
    let old_tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "stale_ui")
        .cloned()
        .expect("old extension tool");

    write_script(&workspace, "ui.lua", &tool_script("fresh_ui"));
    assert!(session.reload_extensions());
    assert_eq!(session.extension_infos().0, 2);

    let old_result = old_tool.execute(json!({}), tool_ctx("stale_ui")).await;
    assert!(old_result.is_error, "{}", tool_text(&old_result));
    let text = tool_text(&old_result);
    assert!(
        text.contains("stale extension generation"),
        "expected stale generation error, got {text}"
    );

    let new_tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "fresh_ui")
        .cloned()
        .expect("reloaded extension tool");
    let new_result = new_tool.execute(json!({}), tool_ctx("fresh_ui")).await;
    assert!(!new_result.is_error, "{}", tool_text(&new_result));
    assert_eq!(tool_text(&new_result), "submitted");

    let log = broker.log.lock().unwrap();
    assert_eq!(log.shows.len(), 1);
    assert_eq!(log.shows[0].extension, "ui");
    assert_eq!(log.shows[0].generation, 2);
    assert_eq!(log.shows[0].document.title.as_deref(), Some("fresh_ui"));
}

#[tokio::test]
async fn package_without_ui_capability_cannot_request_ui() {
    let (_dir, workspace) = make_workspace();
    let root = workspace.join(".loom").join("extensions").join("ui_pkg");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("manifest.toml"),
        "name = \"ui_pkg\"\nversion = \"0.1.0\"\nrequires = [\"command:register\"]\nentry = \"main.lua\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("main.lua"),
        r#"
loom.register_command{
  name = "pkg_ask",
  execute = function(args, ctx)
    return ctx.request_ui{ body = {} }.values.target
  end,
}
"#,
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(project_config())
        .provider(provider)
        .build()
        .unwrap();
    let broker = MockUiBroker::new();
    session.set_extension_ui_broker(Some(broker.clone() as Arc<dyn HostUiBroker>));

    let error = session.run_command("pkg_ask", "").await.unwrap_err();
    assert!(
        error.message.contains("missing capability: ui:request"),
        "{}",
        error.message
    );
    assert!(broker.log.lock().unwrap().shows.is_empty());
}

async fn initialize_with_extension_ui(client: &mut app_server_support::Client, enabled: bool) {
    let params = if enabled {
        json!({
            "client_info": {"name": "coding-agent-test", "version": "0.1.0"},
            "protocol_version": 1,
            "capabilities": {"extension_ui": true}
        })
    } else {
        json!({
            "client_info": {"name": "coding-agent-test", "version": "0.1.0"},
            "protocol_version": 1
        })
    };
    client.call("initialize", params).await;
}

const SERVER_UI_SCRIPT: &str = r#"
loom.register_command{
  name = "prompt",
  execute = function(args, ctx)
    local handle = ctx.show_ui{
      title = "Confirm",
      body = {
        {
          type = "select",
          id = "choice",
          label = "Choice",
          options = { "a", "b" },
        },
      },
    }
    ctx.update_ui(handle, {
      title = "Updated",
      body = { { type = "text", text = "waiting" } },
    })
    local response = ctx.wait_ui(handle)
    return response.action
      .. ":" .. tostring(response.values.choice)
      .. ":" .. handle.request_id
  end,
}
"#;

#[tokio::test]
async fn app_server_command_flow_uses_real_protocol_ui_broker() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui.lua", SERVER_UI_SCRIPT);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut client, _handle) = spawn_server(&workspace, project_config(), Some(provider));
    initialize_with_extension_ui(&mut client, true).await;
    let session_id = create_session(&mut client).await;

    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "prompt", "arguments": ""}),
        )
        .await;

    let show = loop {
        let frame = client.read_raw().await;
        if frame.get("method").and_then(Value::as_str) == Some("extension/ui/show") {
            break frame;
        }
    };
    assert_eq!(show["params"]["session_id"], session_id);
    assert_eq!(show["params"]["extension"], "ui");
    assert_eq!(show["params"]["generation"], 1);
    assert_eq!(
        show["params"]["document"],
        json!({
            "title": "Confirm",
            "body": [{
                "type": "select",
                "id": "choice",
                "label": "Choice",
                "options": ["a", "b"]
            }]
        })
    );
    let request_id = show["params"]["request_id"]
        .as_str()
        .expect("show request id")
        .to_string();

    let update = client.read_raw().await;
    assert_eq!(
        update.get("method").and_then(Value::as_str),
        Some("extension/ui/update")
    );
    assert_eq!(update["params"]["request_id"], request_id);
    assert_eq!(update["params"]["document"]["title"], "Updated");

    let resolve = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted",
                "values": {"choice": "b"}
            }),
        )
        .await;
    assert_eq!(resolve["request_id"], request_id);
    assert_eq!(resolve["resolved"], true);

    let result = match client.wait_response(command_id).await {
        Ok(result) => result,
        Err(error) => panic!("command/run failed: {error}"),
    };
    assert_eq!(result["output"], format!("submitted:b:{request_id}"));
}

#[tokio::test]
async fn app_server_without_extension_ui_capability_fails_command() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui.lua", SERVER_UI_SCRIPT);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut client, _handle) = spawn_server(&workspace, project_config(), Some(provider));
    initialize_with_extension_ui(&mut client, false).await;
    let session_id = create_session(&mut client).await;

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_err(
            "command/run",
            json!({"session_id": session_id, "name": "prompt", "arguments": ""}),
        ),
    )
    .await
    .expect("unsupported capability must not hang");
    assert_eq!(error["data"]["kind"], "tool_error");
    let message = error["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("does not support extension UI"),
        "{message}"
    );
    assert!(
        !client
            .inbox
            .iter()
            .any(|message| message.get("method").and_then(Value::as_str)
                == Some("extension/ui/show"))
    );
}

#[derive(Clone)]
struct ReplBuf(Rc<RefCell<Vec<u8>>>);

impl ReplBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).into_owned()
    }
}

impl Write for ReplBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn run_repl_ui(inputs: &[&str]) -> String {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui.lua", UI_SCRIPT);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&workspace)
        .config(project_config())
        .provider(provider)
        .build()
        .unwrap();
    let out = ReplBuf::new();
    let lines: Vec<String> = inputs.iter().map(|line| (*line).to_string()).collect();
    tokio::time::timeout(
        Duration::from_secs(5),
        run_repl_with_lines_mode(session, stream::iter(lines), out.clone(), false),
    )
    .await
    .expect("REPL extension UI must not hang")
    .unwrap();
    out.contents()
}

#[tokio::test]
async fn repl_command_renders_text_ui_and_returns_values() {
    let output = run_repl_ui(&["/ask", "2", "y", "/quit"]).await;
    assert!(output.contains("── Deploy ──"), "{output}");
    assert!(output.contains("1) staging (default)"), "{output}");
    assert!(output.contains("2) prod"), "{output}");
    assert!(
        output.contains("Target [1-2, default: staging]"),
        "{output}"
    );
    assert!(output.contains("Proceed? [y/N]"), "{output}");
    assert!(output.contains("submitted:prod:true"), "{output}");
    assert!(!output.contains("error:"), "{output}");
}

#[tokio::test]
async fn repl_cancel_token_cancels_extension_ui() {
    let output = run_repl_ui(&["/ask", ":cancel", "/quit"]).await;
    assert!(output.contains("(extension UI cancelled)"), "{output}");
    assert!(output.contains("cancelled:nil:nil"), "{output}");
    assert!(!output.contains("error:"), "{output}");
}

#[tokio::test]
async fn repl_eof_cancels_extension_ui_without_hanging() {
    let output = run_repl_ui(&["/ask"]).await;
    assert!(
        output.contains("(extension UI cancelled: end of input)"),
        "{output}"
    );
    assert!(output.contains("cancelled:nil:nil"), "{output}");
}
