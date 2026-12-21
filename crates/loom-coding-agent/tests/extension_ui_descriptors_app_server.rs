mod app_server_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use app_server_support::{
    Client, create_session, parse_event, spawn_server, test_config, text_prompt, text_response,
    tool_call_response, wait_idle,
};
use loom_coding_agent::config::Config;
use loom_core::ModelProvider;
use loom_protocol::ui_descriptors::{
    UiDescriptor, UiDescriptorLevel, UiRenderDescriptor, UiRenderKind, UiSlot,
};
use loom_protocol::{SessionEvent, SessionEventParams};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn empty_provider() -> Option<Arc<dyn ModelProvider>> {
    Some(Arc::new(ScriptedProvider::new(Vec::new())))
}

fn project_config() -> Config {
    let mut config = test_config();
    config.trust_project = true;
    config
}

async fn initialize(client: &mut Client, capabilities: Option<Value>) {
    let mut params = json!({
        "client_info": {"name": "coding-agent-test", "version": "0.1.0"},
        "protocol_version": 1
    });
    if let Some(capabilities) = capabilities {
        params["capabilities"] = capabilities;
    }
    client.call("initialize", params).await;
}

async fn load_snapshot(client: &mut Client, session_id: &str) -> Value {
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    loaded["snapshot"].clone()
}

async fn run_command(client: &mut Client, session_id: &str, name: &str) -> Value {
    client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": name, "arguments": ""}),
        )
        .await
}

fn without_host_descriptors(descriptors: &[UiDescriptor]) -> Vec<UiDescriptor> {
    descriptors
        .iter()
        .filter(|descriptor| descriptor.extension != "host")
        .cloned()
        .collect()
}

fn snapshot_ui_descriptors(snapshot: &Value) -> Value {
    let filtered = snapshot
        .get("ui_descriptors")
        .and_then(Value::as_array)
        .map(|descriptors| {
            descriptors
                .iter()
                .filter(|descriptor| descriptor["extension"] != "host")
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Value::Array(filtered)
}

async fn next_ui_descriptors(client: &mut Client) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let params = client.next_event().await;
            if let SessionEvent::UiDescriptors {
                descriptors,
                render_descriptors,
            } = params.event
            {
                return (without_host_descriptors(&descriptors), render_descriptors);
            }
        }
    })
    .await
    .expect("ui descriptor event before timeout")
}

fn has_ui_descriptors_event(events: &[SessionEventParams]) -> bool {
    events
        .iter()
        .any(|params| matches!(params.event, SessionEvent::UiDescriptors { .. }))
}

fn has_agent_end_event(events: &[SessionEventParams]) -> bool {
    events
        .iter()
        .any(|params| matches!(params.event, SessionEvent::AgentEnd { .. }))
}

fn latest_ui_descriptors(
    events: &[SessionEventParams],
) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
    events.iter().rev().find_map(|params| match &params.event {
        SessionEvent::UiDescriptors {
            descriptors,
            render_descriptors,
        } => Some((
            without_host_descriptors(descriptors),
            render_descriptors.clone(),
        )),
        _ => None,
    })
}

async fn collect_until(
    client: &mut Client,
    mut done: impl FnMut(&[SessionEventParams]) -> bool,
) -> Vec<SessionEventParams> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        loop {
            let params = client.next_event().await;
            events.push(params);
            if done(&events) {
                break;
            }
        }
        events
    })
    .await
    .expect("session events before timeout")
}

const LOAD_SCRIPT: &str = r#"
loom.ui.descriptor{ id = "status", slot = "status", text = "ready" }
loom.ui.descriptor{
  id = "footer",
  slot = "footer",
  text = "footer text",
  title = "Footer",
  level = "success",
  progress = { current = 1, total = 2 },
  ephemeral = true,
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
"#;

#[tokio::test]
async fn snapshot_hydrates_descriptors_and_filters_by_client_capabilities() {
    let footer = json!({
        "extension": "ui_load",
        "id": "footer",
        "slot": "footer",
        "text": "footer text",
        "title": "Footer",
        "level": "success",
        "progress": {"current": 1, "total": 2},
        "ephemeral": true
    });
    let status = json!({
        "extension": "ui_load",
        "id": "status",
        "slot": "status",
        "text": "ready"
    });
    let card = json!({
        "extension": "ui_load",
        "kind": "message",
        "custom_type": "card",
        "fallback_text": "card fallback",
        "title": "Card",
        "label": "card",
        "accent": "blue",
        "structured_content": {"rows": ["a", "b"], "ok": true}
    });

    // Without UI capabilities the snapshot omits everything.
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_load.lua", LOAD_SCRIPT);
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(&mut client, None).await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(snapshot.get("ui_descriptors").is_none(), "{snapshot}");
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");

    // Legacy boolean enables all descriptor slots and render descriptors.
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot_ui_descriptors(&snapshot),
        json!([footer.clone(), status.clone()])
    );
    assert_eq!(snapshot["ui_render_descriptors"], json!([card.clone()]));
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");

    // Slot filtering hides status; render descriptors need the render slot.
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(
        &mut client,
        Some(json!({"extension_ui": {"slots": ["footer"]}})),
    )
    .await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(snapshot_ui_descriptors(&snapshot), json!([footer.clone()]));
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );

    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(
        &mut client,
        Some(json!({"extension_ui": {"slots": ["footer", "render"]}})),
    )
    .await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(snapshot_ui_descriptors(&snapshot), json!([footer]));
    assert_eq!(snapshot["ui_render_descriptors"], json!([card]));
}

const APP_SCRIPT: &str = r#"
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
loom.register_command{
  name = "declare",
  execute = function()
    loom.ui.declare_resource{
      uri = "ui://ui_app/panel",
      title = "Panel",
      fallback_text = "panel fallback",
      structured_content = { rows = { "a", "b" } },
      csp = {
        script_src = { "https://cdn.example.com" },
        connect_src = {},
        style_src = {},
        img_src = {},
      },
      permissions = { "read_session" },
    }
    return "declared"
  end,
}
loom.register_command{
  name = "withdraw",
  execute = function()
    loom.ui.withdraw_resource("ui://ui_app/panel")
    return "withdrawn"
  end,
}
"#;

#[tokio::test]
async fn command_descriptor_mutations_emit_live_events_and_update_snapshots() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_app.lua", APP_SCRIPT);
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    assert_eq!(
        run_command(&mut client, &session_id, "set").await["output"],
        "set"
    );
    let (descriptors, renders) = next_ui_descriptors(&mut client).await;
    assert_eq!(
        descriptors
            .iter()
            .map(|descriptor| descriptor.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a-footer", "z-status"]
    );
    assert!(descriptors.iter().all(|d| d.extension == "ui_app"));
    let status = &descriptors[1];
    assert_eq!(status.slot, UiSlot::Status);
    assert_eq!(status.title.as_deref(), Some("Status"));
    assert_eq!(status.detail.as_deref(), Some("details"));
    assert_eq!(status.level, Some(UiDescriptorLevel::Warning));
    let progress = status.progress.expect("progress");
    assert_eq!(progress.current, 2);
    assert_eq!(progress.total, Some(5));
    assert_eq!(renders.len(), 1);
    let render = &renders[0];
    assert_eq!(render.kind, UiRenderKind::Message);
    assert_eq!(render.custom_type, "card");
    assert_eq!(render.fallback_text, "card fallback");
    assert_eq!(
        render.structured_content,
        Some(json!({"rows": ["a", "b"], "ok": true}))
    );
    let descriptor_json = serde_json::to_value(&descriptors).unwrap();
    let render_json = serde_json::to_value(&renders).unwrap();
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(snapshot_ui_descriptors(&snapshot), descriptor_json);
    assert_eq!(snapshot["ui_render_descriptors"], render_json);

    assert_eq!(
        run_command(&mut client, &session_id, "update").await["output"],
        "updated"
    );
    let (descriptors, renders) = next_ui_descriptors(&mut client).await;
    assert_eq!(descriptors.len(), 2);
    assert_eq!(descriptors[0].id, "a-footer");
    assert_eq!(descriptors[1].id, "z-status");
    assert_eq!(descriptors[1].text, "updated");
    assert_eq!(renders.len(), 1);
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot_ui_descriptors(&snapshot),
        serde_json::to_value(&descriptors).unwrap()
    );

    assert_eq!(
        run_command(&mut client, &session_id, "remove").await["output"],
        "true,true"
    );
    let (descriptors, renders) = next_ui_descriptors(&mut client).await;
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].id, "a-footer");
    assert!(renders.is_empty());
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot_ui_descriptors(&snapshot),
        serde_json::to_value(&descriptors).unwrap()
    );
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );

    assert_eq!(
        run_command(&mut client, &session_id, "clear").await["output"],
        "cleared"
    );
    let (descriptors, renders) = next_ui_descriptors(&mut client).await;
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(
        snapshot_ui_descriptors(&snapshot)
            .as_array()
            .unwrap()
            .is_empty(),
        "{snapshot}"
    );
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );
}

#[tokio::test]
async fn live_events_and_snapshots_filter_by_client_capabilities() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_app.lua", APP_SCRIPT);

    // Footer-only clients see one descriptor and no render descriptors.
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(
        &mut client,
        Some(json!({"extension_ui": {"slots": ["footer"]}})),
    )
    .await;
    let session_id = create_session(&mut client).await;
    assert_eq!(
        run_command(&mut client, &session_id, "set").await["output"],
        "set"
    );
    let (descriptors, renders) = next_ui_descriptors(&mut client).await;
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].id, "a-footer");
    assert_eq!(descriptors[0].slot, UiSlot::Footer);
    assert!(renders.is_empty());
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot_ui_descriptors(&snapshot),
        serde_json::to_value(&descriptors).unwrap()
    );
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );

    // Clients without extension_ui receive neither descriptors nor events.
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(&mut client, None).await;
    let session_id = create_session(&mut client).await;
    assert_eq!(
        run_command(&mut client, &session_id, "set").await["output"],
        "set"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(
        snapshot_ui_descriptors(&snapshot)
            .as_array()
            .unwrap()
            .is_empty(),
        "{snapshot}"
    );
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = load_snapshot(&mut client, &session_id).await;
    let saw_descriptor_event = client.inbox.iter().any(|message| {
        message.get("method").and_then(Value::as_str) == Some("session/event")
            && matches!(
                parse_event(message.clone()).event,
                SessionEvent::UiDescriptors { .. }
            )
    });
    assert!(
        !saw_descriptor_event,
        "unexpected descriptor event for client without extension_ui: {:?}",
        client.inbox
    );
}

#[tokio::test]
async fn resource_declarations_require_negotiated_rich_ui_and_can_be_withdrawn() {
    let expected_resource = json!({
        "uri": "ui://ui_app/panel",
        "extension": "ui_app",
        "title": "Panel",
        "fallback_text": "panel fallback",
        "structured_content": {"rows": ["a", "b"]},
        "csp": {"script_src": ["https://cdn.example.com"]},
        "permissions": ["read_session"]
    });

    for capabilities in [
        json!({"extension_ui": true}),
        json!({"extension_ui": {"slots": ["footer"], "rich_ui": true, "ui_resources": false}}),
    ] {
        let (_dir, workspace) = make_workspace();
        write_script(&workspace, "ui_app.lua", APP_SCRIPT);
        let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
        initialize(&mut client, Some(capabilities)).await;
        let session_id = create_session(&mut client).await;
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            client.call_err(
                "command/run",
                json!({"session_id": session_id, "name": "declare", "arguments": ""}),
            ),
        )
        .await
        .expect("unsupported resource declaration must not hang");
        assert_eq!(error["data"]["kind"], "tool_error", "{error}");
        let message = error["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("client does not support rich UI resources"),
            "{message}"
        );
        let snapshot = load_snapshot(&mut client, &session_id).await;
        assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");
    }

    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_app.lua", APP_SCRIPT);
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(
        &mut client,
        Some(json!({
            "extension_ui": {
                "slots": ["footer"],
                "rich_ui": true,
                "ui_resources": true
            }
        })),
    )
    .await;
    let session_id = create_session(&mut client).await;

    assert_eq!(
        run_command(&mut client, &session_id, "declare").await["output"],
        "declared"
    );
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(snapshot["ui_resources"], json!([expected_resource.clone()]));

    assert_eq!(
        run_command(&mut client, &session_id, "withdraw").await["output"],
        "withdrawn"
    );
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");
}

const RELOAD_APP_V1: &str = r#"
loom.register_command{
  name = "set",
  execute = function()
    loom.ui.descriptor{ id = "old", slot = "status", text = "old" }
    return "set"
  end,
}
"#;

const RELOAD_APP_V2: &str = r#"
-- reloaded generation without descriptors
loom.register_command{
  name = "ping",
  execute = function()
    return "pong"
  end,
}
"#;

#[tokio::test]
async fn extension_reload_clears_old_descriptors_and_emits_empty_update() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "reload.lua", RELOAD_APP_V1);
    let (mut client, _handle) = spawn_server(&workspace, project_config(), empty_provider());
    initialize(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    assert_eq!(
        run_command(&mut client, &session_id, "set").await["output"],
        "set"
    );
    let (descriptors, _) = next_ui_descriptors(&mut client).await;
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].id, "old");
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot_ui_descriptors(&snapshot),
        serde_json::to_value(&descriptors).unwrap()
    );

    write_script(&workspace, "reload.lua", RELOAD_APP_V2);
    let result = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(result["reloaded"], true);
    let (descriptors, renders) = next_ui_descriptors(&mut client).await;
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(
        snapshot_ui_descriptors(&snapshot)
            .as_array()
            .unwrap()
            .is_empty(),
        "{snapshot}"
    );
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );
}

const TOOL_SCRIPT: &str = r#"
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
async fn tool_set_ephemeral_descriptor_emits_event_and_clears_on_next_prompt() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ui_tool.lua", TOOL_SCRIPT);
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        tool_call_response("call-1", "toast", json!({})),
        text_response("first reply"),
        text_response("second reply"),
    ]));
    let (mut client, _handle) = spawn_server(&workspace, project_config(), Some(provider));
    initialize(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "show a toast", "follow_up"),
        )
        .await;
    let events = collect_until(&mut client, |events| {
        has_agent_end_event(events) && has_ui_descriptors_event(events)
    })
    .await;
    let (descriptors, renders) = latest_ui_descriptors(&events).expect("descriptor event");
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].extension, "ui_tool");
    assert_eq!(descriptors[0].id, "toast-1");
    assert_eq!(descriptors[0].slot, UiSlot::Toast);
    assert_eq!(descriptors[0].text, "turn done");
    assert!(descriptors[0].ephemeral);
    assert!(renders.is_empty());
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot_ui_descriptors(&snapshot),
        serde_json::to_value(&descriptors).unwrap()
    );

    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "next prompt", "follow_up"),
        )
        .await;
    let events = collect_until(&mut client, |events| {
        has_agent_end_event(events) && has_ui_descriptors_event(events)
    })
    .await;
    let (descriptors, renders) = latest_ui_descriptors(&events).expect("clear event");
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
    let snapshot = wait_idle(&mut client, &session_id).await;
    assert!(
        snapshot_ui_descriptors(&snapshot)
            .as_array()
            .unwrap()
            .is_empty(),
        "{snapshot}"
    );
}
