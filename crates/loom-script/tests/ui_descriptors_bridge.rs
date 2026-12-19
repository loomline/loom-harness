use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, ErrorKind, LoomError, ToolContext};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, ExecutionScope, ExtensionUiBroker, ExtensionUiHandle,
    ExtensionUiRequest, ExtensionUiResponse, Generation, UiDescriptor, UiDescriptorSink,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiSlot,
};
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::json;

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
struct SinkLog {
    descriptors: Vec<(String, Generation, UiDescriptor)>,
    removed: Vec<(String, Generation, String)>,
    renders: Vec<(String, Generation, UiRenderDescriptor)>,
    render_removed: Vec<(String, Generation, UiRenderKind, String)>,
    cleared: Vec<(String, Generation)>,
}

struct RecordingSink {
    log: Mutex<SinkLog>,
    fail: Option<String>,
}

impl RecordingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(SinkLog::default()),
            fail: None,
        })
    }

    fn failing(message: &str) -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(SinkLog::default()),
            fail: Some(message.to_string()),
        })
    }

    fn check_fail(&self) -> Result<(), LoomError> {
        match &self.fail {
            Some(message) => Err(LoomError::new(ErrorKind::Internal, message.clone())),
            None => Ok(()),
        }
    }
}

impl UiDescriptorSink for RecordingSink {
    fn set_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiDescriptor,
    ) -> Result<(), LoomError> {
        self.check_fail()?;
        self.log
            .lock()
            .unwrap()
            .descriptors
            .push((extension.to_string(), generation, descriptor));
        Ok(())
    }

    fn remove_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        id: &str,
    ) -> Result<bool, LoomError> {
        self.check_fail()?;
        self.log
            .lock()
            .unwrap()
            .removed
            .push((extension.to_string(), generation, id.to_string()));
        Ok(true)
    }

    fn set_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError> {
        self.check_fail()?;
        self.log
            .lock()
            .unwrap()
            .renders
            .push((extension.to_string(), generation, descriptor));
        Ok(())
    }

    fn remove_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, LoomError> {
        self.check_fail()?;
        self.log.lock().unwrap().render_removed.push((
            extension.to_string(),
            generation,
            kind,
            custom_type.to_string(),
        ));
        Ok(false)
    }

    fn clear(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.check_fail()?;
        self.log
            .lock()
            .unwrap()
            .cleared
            .push((extension.to_string(), generation));
        Ok(())
    }
}

#[derive(Default)]
struct ResourceLog {
    declared: Vec<UiResourceDeclaration>,
    withdrawn: Vec<String>,
}

struct MockResourceBroker {
    log: Mutex<ResourceLog>,
}

impl MockResourceBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(ResourceLog::default()),
        })
    }
}

#[async_trait]
impl ExtensionUiBroker for MockResourceBroker {
    async fn show(&self, _request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "show unused"))
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: loom_ext::UiDocument,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "update unused"))
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "close unused"))
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "wait unused"))
    }

    async fn declare_resource(&self, declaration: UiResourceDeclaration) -> Result<(), LoomError> {
        self.log.lock().unwrap().declared.push(declaration);
        Ok(())
    }

    async fn withdraw_resource(&self, uri: &str) -> Result<(), LoomError> {
        self.log.lock().unwrap().withdrawn.push(uri.to_string());
        Ok(())
    }
}

/// Broker that keeps the default (unsupported) resource methods.
struct PlainBroker;

#[async_trait]
impl ExtensionUiBroker for PlainBroker {
    async fn show(&self, _request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "show unused"))
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: loom_ext::UiDocument,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "update unused"))
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "close unused"))
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "wait unused"))
    }
}

fn load_with(
    source: &str,
    sink: Option<Arc<RecordingSink>>,
    broker: Option<Arc<dyn ExtensionUiBroker>>,
) -> (tempfile::TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let mut options = ExtensionOptions::default().with_workspace_trusted(true);
    if let Some(sink) = sink {
        options = options.with_ui_descriptor_sink(sink);
    }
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

const SCRIPT: &str = r#"
loom.register_command{
  name = "run",
  execute = function()
    local results = {}
    local ok, err = pcall(function()
      results[#results + 1] = tostring(loom.ui.descriptor{
        id = "build-status",
        slot = "status",
        text = "building",
        title = "Build",
        detail = "step 2",
        level = "warning",
        progress = { current = 2, total = 5 },
        custom_type = "build_status",
        ephemeral = true,
      })
      results[#results + 1] = tostring(loom.ui.render_descriptor{
        kind = "entry",
        custom_type = "build_card",
        fallback_text = "Build card",
        title = "Card",
        label = "build",
        accent = "blue",
        structured_content = { ok = true, count = 2 },
      })
      results[#results + 1] = tostring(loom.ui.remove_descriptor("build-status"))
      results[#results + 1] = tostring(loom.ui.remove_render_descriptor("entry", "build_card"))
      results[#results + 1] = tostring(loom.ui.clear_descriptors())
    end)
    if not ok then return "error: " .. tostring(err) end
    return table.concat(results, ",")
  end,
}
loom.register_command{
  name = "invalid",
  execute = function(args)
    local cases = {
      unknown = function()
        loom.ui.descriptor{ id = "x", slot = "status", text = "t", extra = 1 }
      end,
      spoof = function()
        loom.ui.descriptor{ id = "x", slot = "status", text = "t", extension = "evil" }
      end,
      slot = function()
        loom.ui.descriptor{ id = "x", slot = "bogus", text = "t" }
      end,
      empty_text = function()
        loom.ui.descriptor{ id = "x", slot = "status", text = "" }
      end,
      zero_total = function()
        loom.ui.descriptor{
          id = "x", slot = "status", text = "t", progress = { current = 0, total = 0 },
        }
      end,
      over_total = function()
        loom.ui.descriptor{
          id = "x", slot = "status", text = "t", progress = { current = 3, total = 2 },
        }
      end,
      fractional = function()
        loom.ui.descriptor{
          id = "x", slot = "status", text = "t", progress = { current = 1.5 },
        }
      end,
      render_unknown = function()
        loom.ui.render_descriptor{
          kind = "entry", custom_type = "x", fallback_text = "f", extra = true,
        }
      end,
      render_spoof = function()
        loom.ui.render_descriptor{
          kind = "entry", custom_type = "x", fallback_text = "f", extension = "evil",
        }
      end,
      render_kind = function()
        loom.ui.render_descriptor{ kind = "bogus", custom_type = "x", fallback_text = "f" }
      end,
      render_fallback = function()
        loom.ui.render_descriptor{ kind = "entry", custom_type = "x", fallback_text = "" }
      end,
      remove_kind = function()
        loom.ui.remove_render_descriptor("bogus", "x")
      end,
      remove_empty_id = function()
        loom.ui.remove_descriptor("")
      end,
      bad_arg = function()
        loom.ui.descriptor("nope")
      end,
    }
    local ok, err = pcall(cases[args])
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#;

#[tokio::test]
async fn lua_ui_functions_forward_stamped_descriptors_to_sink() {
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", SCRIPT);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_descriptor_sink(sink_dyn),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let output = set.run_command("run", "").await.unwrap().unwrap();
    assert_eq!(output, "true,true,true,false,true");

    let log = sink.log.lock().unwrap();
    assert_eq!(log.descriptors.len(), 1);
    let (extension, generation, descriptor) = &log.descriptors[0];
    assert_eq!(extension, "ext");
    assert_eq!(generation.get(), 1);
    assert_eq!(descriptor.extension, "ext");
    assert_eq!(descriptor.id, "build-status");
    assert_eq!(descriptor.slot, UiSlot::Status);
    assert_eq!(descriptor.text, "building");
    assert_eq!(descriptor.title.as_deref(), Some("Build"));
    assert_eq!(descriptor.detail.as_deref(), Some("step 2"));
    assert_eq!(descriptor.level, Some(loom_ext::UiDescriptorLevel::Warning));
    assert_eq!(descriptor.progress.unwrap().current, 2);
    assert_eq!(descriptor.progress.unwrap().total, Some(5));
    assert_eq!(descriptor.custom_type.as_deref(), Some("build_status"));
    assert!(descriptor.ephemeral);
    assert_eq!(
        log.removed,
        vec![(
            "ext".to_string(),
            Generation::new(1),
            "build-status".to_string()
        )]
    );
    assert_eq!(log.renders.len(), 1);
    let (render_ext, render_gen, render) = &log.renders[0];
    assert_eq!(render_ext, "ext");
    assert_eq!(render_gen.get(), 1);
    assert_eq!(render.extension, "ext");
    assert_eq!(render.kind, UiRenderKind::Entry);
    assert_eq!(render.custom_type, "build_card");
    assert_eq!(render.fallback_text, "Build card");
    assert_eq!(render.title.as_deref(), Some("Card"));
    assert_eq!(render.label.as_deref(), Some("build"));
    assert_eq!(render.accent.as_deref(), Some("blue"));
    assert_eq!(
        render.structured_content,
        Some(json!({"ok": true, "count": 2}))
    );
    assert_eq!(
        log.render_removed,
        vec![(
            "ext".to_string(),
            Generation::new(1),
            UiRenderKind::Entry,
            "build_card".to_string()
        )]
    );
    assert_eq!(log.cleared, vec![("ext".to_string(), Generation::new(1))]);
}

#[tokio::test]
async fn lua_ui_rejects_invalid_tables_and_arguments() {
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", SCRIPT);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_descriptor_sink(sink_dyn),
    );
    let set = host.current();
    let cases = [
        ("unknown", "loom.ui.descriptor: invalid UI descriptor"),
        ("spoof", "extension"),
        ("slot", "unknown variant"),
        ("empty_text", "text"),
        ("zero_total", "progress total must be positive"),
        ("over_total", "progress current must not exceed total"),
        ("fractional", "invalid type"),
        (
            "render_unknown",
            "loom.ui.render_descriptor: invalid render descriptor",
        ),
        ("render_spoof", "extension"),
        ("render_kind", "unknown variant"),
        ("render_fallback", "fallback"),
        ("remove_kind", "kind"),
        ("remove_empty_id", "id"),
        ("bad_arg", "expected a table argument"),
    ];
    for (case, expected) in cases {
        let output = set.run_command("invalid", case).await.unwrap().unwrap();
        assert!(
            output.contains(expected),
            "{case}: expected `{expected}` in error, got {output}"
        );
        assert!(
            !output.contains("unexpected success"),
            "{case}: invalid call succeeded"
        );
    }
    let log = sink.log.lock().unwrap();
    assert!(log.descriptors.is_empty());
    assert!(log.renders.is_empty());
    assert!(log.removed.is_empty());
    assert!(log.cleared.is_empty());
}

#[tokio::test]
async fn lua_ui_fails_closed_without_capability_sink_or_fresh_generation() {
    let source = r#"
local calls = {
  descriptor = function() loom.ui.descriptor{ id = "x", slot = "status", text = "t" } end,
  remove = function() loom.ui.remove_descriptor("x") end,
  render = function()
    loom.ui.render_descriptor{ kind = "entry", custom_type = "x", fallback_text = "f" }
  end,
  remove_render = function() loom.ui.remove_render_descriptor("entry", "x") end,
  clear = function() loom.ui.clear_descriptors() end,
}
loom.register_command{
  name = "call",
  execute = function(args)
    local ok, err = pcall(calls[args])
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
loom.register_tool{
  name = "stale_ui",
  execute = function(args, ctx)
    local ops = {
      descriptor = function() loom.ui.descriptor{ id = "x", slot = "status", text = "t" } end,
      remove = function() loom.ui.remove_descriptor("x") end,
      render = function()
        loom.ui.render_descriptor{ kind = "entry", custom_type = "x", fallback_text = "f" }
      end,
      remove_render = function() loom.ui.remove_render_descriptor("entry", "x") end,
      clear = function() loom.ui.clear_descriptors() end,
    }
    local ok, err = pcall(ops[args.op])
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#;
    // No sink attached: every operation fails with a config error.
    let (_dir, host) = load_with(source, None, None);
    let set = host.current();
    for op in ["descriptor", "remove", "render", "remove_render", "clear"] {
        let output = set.run_command("call", op).await.unwrap().unwrap();
        assert!(
            output.contains("has no UI descriptor sink"),
            "{op}: {output}"
        );
    }

    // Sink errors propagate as Lua errors.
    let sink = RecordingSink::failing("sink rejected the descriptor");
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_descriptor_sink(sink_dyn),
    );
    let set = host.current();
    for op in ["descriptor", "remove", "render", "remove_render", "clear"] {
        let output = set.run_command("call", op).await.unwrap().unwrap();
        assert!(
            output.contains("sink rejected the descriptor"),
            "{op}: {output}"
        );
    }

    // Package without ui:request fails before touching the sink.
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "\"command:register\"",
        r#"
loom.register_command{
  name = "limited",
  execute = function()
    local ok, err = pcall(function()
      loom.ui.descriptor{ id = "x", slot = "status", text = "t" }
    end)
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#,
    );
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_descriptor_sink(sink_dyn),
    );
    let set = host.current();
    let output = set.run_command("limited", "").await.unwrap().unwrap();
    assert!(
        output.contains("missing capability: ui:request"),
        "{output}"
    );
    assert!(sink.log.lock().unwrap().descriptors.is_empty());

    // Stale generation tool callbacks fail with stale extension generation.
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_descriptor_sink(sink_dyn),
    );
    let old_tool = host.current().tools()[0].clone();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"fresh\", execute = function() return \"v2\" end }\n",
    );
    assert!(host.reload_if_changed());
    assert_eq!(host.current().generation(), 2);
    for op in ["descriptor", "remove", "render", "remove_render", "clear"] {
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
    let log = sink.log.lock().unwrap();
    assert!(log.descriptors.is_empty());
    assert!(log.renders.is_empty());
    assert!(log.removed.is_empty());
    assert!(log.render_removed.is_empty());
    assert!(log.cleared.is_empty());
}

#[tokio::test]
async fn scoped_lua_context_keeps_owner_identity_for_descriptors() {
    let source = r#"
loom.register_tool{
  name = "scoped_descriptor",
  execute = function()
    loom.ui.descriptor{ id = "scoped", slot = "widget", text = "scoped" }
    return "ok"
  end,
}
"#;
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_descriptor_sink(sink_dyn),
    );
    let set = host.current();
    let scope = ExecutionScope {
        session_id: "session-1".to_string(),
        agent_id: "agent-1".to_string(),
        parent_session_id: Some("parent".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("model-s".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary {
            active: 0,
            queued: 0,
        },
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
    };
    let tools = set.scoped(scope).tools();
    let tool = tools
        .iter()
        .find(|tool| tool.name() == "scoped_descriptor")
        .expect("scoped tool");
    let result = tool.execute(json!({}), tool_ctx("scoped_descriptor")).await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(text_of(&result), "ok");
    let log = sink.log.lock().unwrap();
    assert_eq!(log.descriptors.len(), 1);
    let (extension, generation, descriptor) = &log.descriptors[0];
    assert_eq!(extension, "ext");
    assert_eq!(generation.get(), 1);
    assert_eq!(descriptor.extension, "ext");
    assert_eq!(descriptor.id, "scoped");
    assert_eq!(descriptor.slot, UiSlot::Widget);
}

#[tokio::test]
async fn lua_ui_resources_delegate_to_broker_with_capability_checks() {
    let source = r#"
loom.register_command{
  name = "declare",
  execute = function(args)
    local declaration = {
      uri = args,
      title = "Panel",
      fallback_text = "Plain panel",
      structured_content = { rows = { 1, 2 } },
      csp = { script_src = {}, style_src = { "https://cdn.example.com" } },
      permissions = { "read_session", "clipboard_write" },
    }
    if args == "explicit" then
      declaration.uri = "ui://ext/panel"
      declaration.extension = "ext"
    elseif args == "mismatch" then
      declaration.uri = "ui://ext/panel"
      declaration.extension = "other"
    elseif args == "invalid_unknown" then
      declaration.uri = "ui://ext/panel"
      declaration.extra = true
    end
    local ok, err = pcall(function() return loom.ui.declare_resource(declaration) end)
    if not ok then return "error: " .. tostring(err) end
    return "ok"
  end,
}
loom.register_command{
  name = "withdraw",
  execute = function(args)
    local ok, err = pcall(function() return loom.ui.withdraw_resource(args) end)
    if not ok then return "error: " .. tostring(err) end
    return "ok"
  end,
}
"#;
    let broker = MockResourceBroker::new();
    let (_dir, host) = load_with(source, None, Some(broker.clone()));
    let set = host.current();
    assert_eq!(
        set.run_command("declare", "ui://ext/panel")
            .await
            .unwrap()
            .unwrap(),
        "ok"
    );
    assert_eq!(
        set.run_command("declare", "explicit")
            .await
            .unwrap()
            .unwrap(),
        "ok"
    );
    {
        let log = broker.log.lock().unwrap();
        assert_eq!(log.declared.len(), 2);
        let declaration = &log.declared[0];
        assert_eq!(declaration.uri, "ui://ext/panel");
        assert_eq!(declaration.extension, "ext");
        assert_eq!(declaration.title.as_deref(), Some("Panel"));
        assert_eq!(declaration.fallback_text, "Plain panel");
        assert_eq!(
            declaration.structured_content,
            Some(json!({"rows": [1, 2]}))
        );
        assert!(declaration.csp.script_src.is_empty());
        assert_eq!(
            declaration.csp.style_src,
            vec!["https://cdn.example.com".to_string()]
        );
        assert_eq!(declaration.permissions.len(), 2);
    }
    let mismatch = set
        .run_command("declare", "mismatch")
        .await
        .unwrap()
        .unwrap();
    assert!(
        mismatch.contains("belongs to extension `other`, not `ext`"),
        "{mismatch}"
    );
    let unknown = set
        .run_command("declare", "invalid_unknown")
        .await
        .unwrap()
        .unwrap();
    assert!(unknown.contains("unknown field"), "{unknown}");
    assert_eq!(
        set.run_command("withdraw", "ui://ext/panel")
            .await
            .unwrap()
            .unwrap(),
        "ok"
    );
    {
        let log = broker.log.lock().unwrap();
        assert_eq!(log.withdrawn, vec!["ui://ext/panel".to_string()]);
        assert_eq!(
            log.declared.len(),
            2,
            "rejected declarations must not reach the broker"
        );
    }

    // Package without ui:resource cannot declare or withdraw.
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "\"command:register\"",
        r#"
loom.register_command{
  name = "resource",
  execute = function(args)
    local ok, err = pcall(function()
      if args == "declare" then
        return loom.ui.declare_resource{ uri = "ui://limited/p", fallback_text = "p" }
      end
      return loom.ui.withdraw_resource("ui://limited/p")
    end)
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#,
    );
    let broker = MockResourceBroker::new();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_broker(broker.clone()),
    );
    let set = host.current();
    for op in ["declare", "withdraw"] {
        let output = set.run_command("resource", op).await.unwrap().unwrap();
        assert!(
            output.contains("missing capability: ui:resource"),
            "{op}: {output}"
        );
    }
    assert!(broker.log.lock().unwrap().declared.is_empty());

    // Broker without rich resource support fails closed with ui_unsupported.
    let (_dir, host) = load_with(source, None, Some(Arc::new(PlainBroker)));
    let set = host.current();
    let output = set
        .run_command("declare", "ui://ext/panel")
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.contains("ui resources are not supported"),
        "{output}"
    );
    let output = set
        .run_command("withdraw", "ui://ext/panel")
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.contains("ui resources are not supported"),
        "{output}"
    );

    // Missing broker fails closed before delegation.
    let (_dir, host) = load_with(source, None, None);
    let set = host.current();
    let output = set
        .run_command("declare", "ui://ext/panel")
        .await
        .unwrap()
        .unwrap();
    assert!(output.contains("has no UI broker"), "{output}");

    // Stale generation resource calls are rejected.
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "stale_resources",
  execute = function(args)
    local ok, err = pcall(function()
      if args == "declare" then
        return loom.ui.declare_resource{ uri = "ui://ext/panel", fallback_text = "p" }
      end
      return loom.ui.withdraw_resource("ui://ext/panel")
    end)
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#,
    );
    let broker = MockResourceBroker::new();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_ui_broker(broker.clone()),
    );
    let old_tool = host.current().tools()[0].clone();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"fresh\", execute = function() return \"v2\" end }\n",
    );
    assert!(host.reload_if_changed());
    for op in ["declare", "withdraw"] {
        let result = old_tool
            .execute(json!({"op": op}), tool_ctx("stale_resources"))
            .await;
        let text = text_of(&result);
        assert!(
            text.contains("stale extension generation"),
            "{op}: expected stale error, got {text}"
        );
    }
    let log = broker.log.lock().unwrap();
    assert!(log.declared.is_empty());
    assert!(log.withdrawn.is_empty());
}
