mod extension_ecosystem_common;

use std::sync::Arc;

use extension_ecosystem_common::{
    assistant_text, assistant_tool_call, empty_provider, make_workspace, run, run_with_events,
    session_with_provider, test_config, write_package, write_script,
};
use loom_core::{AgentEndReason, CancellationToken, ContentBlock, ToolContext};
use loom_testing::ScriptedProvider;
use loom_ui_contract::{UiDescriptorLevel, UiRenderKind, UiSlot};
use serde_json::json;

const DESCRIPTOR_SCRIPT: &str = r#"
loom.register_command{
  name = "set",
  execute = function()
    loom.ui.descriptor{
      id = "z-status",
      slot = "status",
      text = "status text",
      title = "Status",
      detail = "details",
      level = "warning",
      progress = { current = 2, total = 5 },
      custom_type = "build_status",
    }
    loom.ui.descriptor{
      id = "a-footer",
      slot = "footer",
      text = "footer text",
      level = "success",
    }
    loom.ui.render_descriptor{
      kind = "message",
      custom_type = "card",
      fallback_text = "card fallback",
      title = "Card",
      label = "card",
      accent = "blue",
      structured_content = { rows = { "a", "b" }, ok = true },
    }
    return "set"
  end,
}
loom.register_command{
  name = "update",
  execute = function()
    loom.ui.descriptor{ id = "z-status", slot = "status", text = "updated" }
    return "updated"
  end,
}
loom.register_command{
  name = "remove",
  execute = function()
    local a = loom.ui.remove_descriptor("z-status")
    local b = loom.ui.remove_render_descriptor("message", "card")
    return tostring(a) .. "," .. tostring(b)
  end,
}
loom.register_command{
  name = "clear",
  execute = function()
    loom.ui.clear_descriptors()
    return "cleared"
  end,
}
"#;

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

fn tool_text(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

#[tokio::test]
async fn lua_descriptors_are_sorted_updates_drain_and_removals_mutate_state() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_ext.lua", DESCRIPTOR_SCRIPT);
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());

    assert!(session.take_ui_descriptor_updates().is_none());
    let (initial_descriptors, initial_renders) = session.ui_descriptor_state();
    assert!(initial_descriptors.is_empty());
    assert!(initial_renders.is_empty());

    assert_eq!(session.run_command("set", "").await.unwrap(), "set");
    let (descriptors, renders) = session.ui_descriptor_state();
    assert_eq!(
        descriptors
            .iter()
            .map(|descriptor| descriptor.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a-footer", "z-status"]
    );
    assert!(descriptors.iter().all(|d| d.extension == "ui_ext"));
    let footer = &descriptors[0];
    assert_eq!(footer.slot, UiSlot::Footer);
    assert_eq!(footer.text, "footer text");
    assert_eq!(footer.level, Some(UiDescriptorLevel::Success));
    let status = &descriptors[1];
    assert_eq!(status.slot, UiSlot::Status);
    assert_eq!(status.text, "status text");
    assert_eq!(status.title.as_deref(), Some("Status"));
    assert_eq!(status.detail.as_deref(), Some("details"));
    assert_eq!(status.level, Some(UiDescriptorLevel::Warning));
    let progress = status.progress.expect("progress");
    assert_eq!(progress.current, 2);
    assert_eq!(progress.total, Some(5));
    assert_eq!(status.custom_type.as_deref(), Some("build_status"));

    assert_eq!(renders.len(), 1);
    let render = &renders[0];
    assert_eq!(render.extension, "ui_ext");
    assert_eq!(render.kind, UiRenderKind::Message);
    assert_eq!(render.custom_type, "card");
    assert_eq!(render.fallback_text, "card fallback");
    assert_eq!(render.title.as_deref(), Some("Card"));
    assert_eq!(render.label.as_deref(), Some("card"));
    assert_eq!(render.accent.as_deref(), Some("blue"));
    assert_eq!(
        render.structured_content,
        Some(json!({"rows": ["a", "b"], "ok": true}))
    );

    let update = session
        .take_ui_descriptor_updates()
        .expect("set marks state dirty");
    assert_eq!(update.0, descriptors);
    assert_eq!(update.1, renders);
    assert!(session.take_ui_descriptor_updates().is_none());

    assert_eq!(session.run_command("update", "").await.unwrap(), "updated");
    let (descriptors, renders) = session.ui_descriptors();
    assert_eq!(descriptors.len(), 2);
    assert_eq!(descriptors[1].id, "z-status");
    assert_eq!(descriptors[1].text, "updated");
    assert_eq!(renders.len(), 1);
    let update = session
        .take_ui_descriptor_updates()
        .expect("update marks state dirty");
    assert_eq!(update.0, descriptors);

    assert_eq!(
        session.run_command("remove", "").await.unwrap(),
        "true,true"
    );
    let (descriptors, renders) = session.ui_descriptor_state();
    assert_eq!(
        descriptors
            .iter()
            .map(|descriptor| descriptor.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a-footer"]
    );
    assert!(renders.is_empty());
    let update = session
        .take_ui_descriptor_updates()
        .expect("removal marks state dirty");
    assert_eq!(update.0, descriptors);
    assert!(update.1.is_empty());

    assert_eq!(session.run_command("set", "").await.unwrap(), "set");
    assert!(session.take_ui_descriptor_updates().is_some());
    assert_eq!(session.run_command("clear", "").await.unwrap(), "cleared");
    let (descriptors, renders) = session.ui_descriptor_state();
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let update = session
        .take_ui_descriptor_updates()
        .expect("clear marks state dirty");
    assert!(update.0.is_empty());
    assert!(update.1.is_empty());

    assert_eq!(
        session.run_command("remove", "").await.unwrap(),
        "false,false"
    );
    assert!(
        session.take_ui_descriptor_updates().is_none(),
        "removing missing entries must not mark state dirty"
    );
}

const LIMIT_SCRIPT: &str = r#"
loom.register_command{
  name = "fill",
  execute = function()
    for i = 1, 128 do
      loom.ui.descriptor{ id = string.format("d%03d", i), slot = "status", text = "v" }
    end
    local ok, err = pcall(function()
      loom.ui.descriptor{ id = "d129", slot = "status", text = "v" }
    end)
    if ok then return "unexpected success" end
    if not string.find(
      tostring(err), "UI descriptor limit reached: maximum 128 entries", 1, true
    ) then
      return "unexpected error: " .. tostring(err)
    end
    loom.ui.descriptor{ id = "d001", slot = "status", text = "replaced" }
    return "limited"
  end,
}
loom.register_command{
  name = "fill_renders",
  execute = function()
    for i = 1, 64 do
      loom.ui.render_descriptor{
        kind = "tool",
        custom_type = string.format("r%03d", i),
        fallback_text = "f",
      }
    end
    local ok, err = pcall(function()
      loom.ui.render_descriptor{ kind = "tool", custom_type = "r065", fallback_text = "f" }
    end)
    if ok then return "unexpected success" end
    if not string.find(
      tostring(err), "UI render descriptor limit reached: maximum 64 entries", 1, true
    ) then
      return "unexpected error: " .. tostring(err)
    end
    loom.ui.render_descriptor{ kind = "tool", custom_type = "r001", fallback_text = "updated" }
    return "limited"
  end,
}
"#;

#[tokio::test]
async fn descriptor_collection_limits_reject_new_entries_but_allow_replacement() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "limits.lua", LIMIT_SCRIPT);
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());

    assert_eq!(session.run_command("fill", "").await.unwrap(), "limited");
    let (descriptors, _) = session.ui_descriptor_state();
    assert_eq!(descriptors.len(), 128);
    assert_eq!(descriptors[0].id, "d001");
    assert_eq!(descriptors[0].text, "replaced");

    assert_eq!(
        session.run_command("fill_renders", "").await.unwrap(),
        "limited"
    );
    let (_, renders) = session.ui_descriptor_state();
    assert_eq!(renders.len(), 64);
    assert_eq!(renders[0].custom_type, "r001");
    assert_eq!(renders[0].fallback_text, "updated");
}

const CAPABILITY_SCRIPT: &str = r#"
local ops = {
  descriptor = function() loom.ui.descriptor{ id = "x", slot = "status", text = "t" } end,
  render = function()
    loom.ui.render_descriptor{ kind = "message", custom_type = "x", fallback_text = "f" }
  end,
  clear = function() loom.ui.clear_descriptors() end,
  declare = function()
    loom.ui.declare_resource{ uri = "ui://limited/x", fallback_text = "fallback" }
  end,
  withdraw = function() loom.ui.withdraw_resource("ui://limited/x") end,
}
loom.register_command{
  name = "op",
  execute = function(args)
    local ok, err = pcall(ops[args])
    if ok then return "unexpected success" end
    return tostring(err)
  end,
}
"#;

#[tokio::test]
async fn package_without_ui_capabilities_fails_closed_without_mutating_state() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "limited",
        &["command:register"],
        CAPABILITY_SCRIPT,
    );
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());

    for (op, expected) in [
        ("descriptor", "missing capability: ui:request"),
        ("render", "missing capability: ui:request"),
        ("clear", "missing capability: ui:request"),
        ("declare", "missing capability: ui:resource"),
        ("withdraw", "missing capability: ui:resource"),
    ] {
        let output = session.run_command("op", op).await.unwrap();
        assert!(
            output.contains(expected),
            "{op}: expected `{expected}` in `{output}`"
        );
        assert!(!output.contains("unexpected success"), "{op}: {output}");
    }
    let (descriptors, renders) = session.ui_descriptor_state();
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    assert!(session.take_ui_descriptor_updates().is_none());
}

const RELOAD_SCRIPT_V1: &str = r#"
loom.register_command{
  name = "set",
  execute = function()
    loom.ui.descriptor{ id = "old", slot = "status", text = "old" }
    return "set"
  end,
}
loom.register_tool{
  name = "old_tool",
  description = "Old tool",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    loom.ui.descriptor{ id = "stale", slot = "status", text = "stale" }
    return "unexpected"
  end,
}
"#;

const RELOAD_SCRIPT_V2: &str = r#"
-- v2 generation
loom.register_tool{
  name = "fresh_tool",
  description = "Fresh tool",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    loom.ui.descriptor{ id = "fresh", slot = "status", text = "fresh" }
    return "fresh-set"
  end,
}
"#;

#[tokio::test]
async fn reload_clears_descriptors_and_old_generation_sink_calls_fail_stale() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_ext.lua", RELOAD_SCRIPT_V1);
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    let old_tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "old_tool")
        .cloned()
        .expect("old generation tool");

    assert_eq!(session.run_command("set", "").await.unwrap(), "set");
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    assert!(session.take_ui_descriptor_updates().is_some());

    write_script(&workspace, "ui_ext.lua", RELOAD_SCRIPT_V2);
    assert!(session.reload_extensions());
    let (descriptors, renders) = session.ui_descriptor_state();
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let update = session
        .take_ui_descriptor_updates()
        .expect("reload clearing marks state dirty");
    assert!(update.0.is_empty());
    assert!(update.1.is_empty());

    let result = old_tool.execute(json!({}), tool_ctx("old_tool")).await;
    let text = tool_text(&result);
    assert!(
        text.contains("stale extension generation"),
        "expected stale generation error, got {text}"
    );
    assert!(session.ui_descriptor_state().0.is_empty());

    let fresh_tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "fresh_tool")
        .cloned()
        .expect("new generation tool");
    let result = fresh_tool.execute(json!({}), tool_ctx("fresh_tool")).await;
    assert!(!result.is_error, "{}", tool_text(&result));
    assert_eq!(tool_text(&result), "fresh-set");
    let (descriptors, _) = session.ui_descriptor_state();
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].extension, "ui_ext");
    assert_eq!(descriptors[0].id, "fresh");
}

#[tokio::test]
async fn new_session_and_switch_session_clear_descriptors_and_mark_updates() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_ext.lua", DESCRIPTOR_SCRIPT);
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    let original_id = session.session_id().to_string();

    session.run_command("set", "").await.unwrap();
    assert_eq!(session.ui_descriptor_state().0.len(), 2);
    assert!(session.take_ui_descriptor_updates().is_some());

    session.new_session().unwrap();
    let (descriptors, renders) = session.ui_descriptor_state();
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let update = session
        .take_ui_descriptor_updates()
        .expect("new_session marks state dirty");
    assert!(update.0.is_empty());
    assert!(update.1.is_empty());

    session.run_command("set", "").await.unwrap();
    assert_eq!(session.ui_descriptor_state().0.len(), 2);
    assert!(session.take_ui_descriptor_updates().is_some());

    session.switch_session(&original_id).unwrap();
    let (descriptors, renders) = session.ui_descriptor_state();
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let update = session
        .take_ui_descriptor_updates()
        .expect("switch_session marks state dirty");
    assert!(update.0.is_empty());
    assert!(update.1.is_empty());
}

const EPHEMERAL_SCRIPT: &str = r#"
loom.register_command{
  name = "pin",
  execute = function()
    loom.ui.descriptor{ id = "pin", slot = "status", text = "pinned" }
    return "pinned"
  end,
}
loom.register_tool{
  name = "toast",
  description = "Set ephemeral toast",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    loom.ui.descriptor{
      id = "toast-1",
      slot = "toast",
      text = "turn done",
      ephemeral = true,
    }
    return "toasted"
  end,
}
"#;

#[tokio::test]
async fn ephemeral_descriptor_persists_after_turn_and_clears_at_next_turn_start() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ephemeral.lua", EPHEMERAL_SCRIPT);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-1", "toast", json!({})),
        assistant_text("first reply"),
        assistant_text("second reply"),
    ]));
    let mut session = session_with_provider(&workspace, test_config(), provider);

    assert_eq!(session.run_command("pin", "").await.unwrap(), "pinned");
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    assert!(session.take_ui_descriptor_updates().is_some());

    let (reason, _events) = run_with_events(&mut session, "do").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let (descriptors, _) = session.ui_descriptor_state();
    assert_eq!(
        descriptors
            .iter()
            .map(|descriptor| descriptor.id.as_str())
            .collect::<Vec<_>>(),
        vec!["pin", "toast-1"]
    );
    assert!(descriptors[1].ephemeral);
    let update = session
        .take_ui_descriptor_updates()
        .expect("tool descriptor update is pending");
    assert_eq!(update.0.len(), 2);

    assert_eq!(run(&mut session, "again").await, AgentEndReason::Completed);
    let (descriptors, _) = session.ui_descriptor_state();
    assert_eq!(
        descriptors
            .iter()
            .map(|descriptor| descriptor.id.as_str())
            .collect::<Vec<_>>(),
        vec!["pin"]
    );
    let update = session
        .take_ui_descriptor_updates()
        .expect("ephemeral clear marks state dirty");
    assert_eq!(update.0.len(), 1);
    assert_eq!(update.0[0].id, "pin");
}
