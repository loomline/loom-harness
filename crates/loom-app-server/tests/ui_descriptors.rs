mod common;
mod support;

use std::time::Duration;

use common::extension_ui::ExtensionUiCommand;
use common::{TestClient, TestEnv, create_session, prompt_params, spawn_server};
use loom_protocol::ui_descriptors::{
    REASON_INVALID_UI_DESCRIPTOR, REASON_INVALID_UI_RESOURCE, REASON_UI_UNSUPPORTED, UiCspPolicy,
    UiDescriptor, UiDescriptorLevel, UiDescriptorProgress, UiRenderDescriptor, UiRenderKind,
    UiResourceDeclaration, UiResourcePermission, UiSlot,
};
use loom_protocol::{SessionEvent, UiCapabilitySlot};
use serde_json::{Value, json};
use support::collect_agent_ends;

fn descriptor(extension: &str, id: &str, slot: UiSlot, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: extension.to_string(),
        id: id.to_string(),
        slot,
        text: text.to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

fn render_descriptor(extension: &str, custom_type: &str) -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: extension.to_string(),
        kind: UiRenderKind::Message,
        custom_type: custom_type.to_string(),
        fallback_text: "plain fallback".to_string(),
        title: None,
        label: None,
        accent: None,
        structured_content: None,
        slots: None,
        group_key: None,
        group_label: None,
    }
}

fn resource(extension: &str, path: &str) -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: format!("ui://{extension}/{path}"),
        extension: extension.to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: Some(json!({"rows": [1, 2]})),
        csp: UiCspPolicy {
            script_src: vec!["https://cdn.example.com".to_string()],
            connect_src: vec!["https://api.example.com".to_string()],
            style_src: Vec::new(),
            img_src: Vec::new(),
        },
        permissions: vec![UiResourcePermission::ReadSession],
    }
}

fn fixture_state() -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
    let mut footer = descriptor("ext", "footer", UiSlot::Footer, "footer text");
    footer.level = Some(UiDescriptorLevel::Success);
    footer.progress = Some(UiDescriptorProgress {
        current: 1,
        total: Some(2),
    });
    (
        vec![
            footer,
            descriptor("ext", "status", UiSlot::Status, "status text"),
        ],
        vec![render_descriptor("ext", "card")],
    )
}

async fn initialize_with_capabilities(client: &mut TestClient, capabilities: Option<Value>) {
    let mut params = json!({
        "client_info": {"name": "test-client", "version": "0.1.0"},
        "protocol_version": 1
    });
    if let Some(capabilities) = capabilities {
        params["capabilities"] = capabilities;
    }
    let result = client.call("initialize", params).await;
    assert_eq!(result["protocol_version"], 1);
}

async fn load_snapshot(client: &mut TestClient, session_id: &str) -> Value {
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    loaded["snapshot"].clone()
}

#[tokio::test]
async fn initialize_advertises_ui_capabilities_and_rejects_invalid_shapes() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    let result = client.initialize().await;
    assert_eq!(result["protocol_version"], 1);
    assert_eq!(
        result["capabilities"]["ui_descriptors"],
        json!(
            UiCapabilitySlot::ALL
                .iter()
                .map(|slot| slot.as_str())
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(result["capabilities"]["ui_rich_documents"], true);
    assert_eq!(result["capabilities"]["ui_resources"], true);

    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    let error = client
        .call_err(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": {"extension_ui": {"slots": ["bogus"]}}
            }),
        )
        .await;
    assert_eq!(error["code"], -32600);
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert_eq!(
        error["data"]["details"]["reason"],
        REASON_INVALID_UI_DESCRIPTOR
    );
}

#[tokio::test]
async fn snapshot_filters_descriptors_renderers_and_resources_by_capabilities() {
    let env = TestEnv::new(vec![]);
    let (descriptors, render_descriptors) = fixture_state();
    env.set_ui_state(descriptors.clone(), render_descriptors.clone());
    env.set_ui_resources(vec![resource("ext", "panel")]);

    // Missing capabilities fail closed: no descriptors, renderers, or
    // resources are exposed and the fields stay omitted on the wire.
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, None).await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(snapshot.get("ui_descriptors").is_none(), "{snapshot}");
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");

    // Legacy boolean capability enables descriptor slots and render
    // descriptors but not rich UI resources.
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot["ui_descriptors"],
        serde_json::to_value(&descriptors).unwrap()
    );
    assert_eq!(
        snapshot["ui_render_descriptors"],
        serde_json::to_value(&render_descriptors).unwrap()
    );
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");

    // Object form restricts slots, ignores unknown fields, and exposes
    // resources only when both rich_ui and ui_resources are negotiated.
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(
        &mut client,
        Some(json!({
            "extension_ui": {
                "slots": ["footer", "render"],
                "rich_ui": true,
                "ui_resources": true,
                "future_field": {"ignored": true}
            }
        })),
    )
    .await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot["ui_descriptors"],
        json!([serde_json::to_value(&descriptors[0]).unwrap()])
    );
    assert_eq!(
        snapshot["ui_render_descriptors"],
        serde_json::to_value(&render_descriptors).unwrap()
    );
    assert_eq!(
        snapshot["ui_resources"],
        json!([serde_json::to_value(resource("ext", "panel")).unwrap()])
    );

    // A footer-only client without the render slot gets no render
    // descriptors, and rich_ui disabled suppresses resources.
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(
        &mut client,
        Some(json!({
            "extension_ui": {
                "slots": ["footer"],
                "rich_ui": true,
                "ui_resources": false
            }
        })),
    )
    .await;
    let session_id = create_session(&mut client).await;
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot["ui_descriptors"],
        json!([serde_json::to_value(&descriptors[0]).unwrap()])
    );
    assert!(
        snapshot.get("ui_render_descriptors").is_none(),
        "{snapshot}"
    );
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");
}

#[tokio::test]
async fn descriptor_updates_emit_filtered_replacement_events_and_replay_in_snapshots() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(
        &mut client,
        Some(json!({
            "extension_ui": {
                "slots": ["footer", "render"],
                "rich_ui": false,
                "ui_resources": false
            }
        })),
    )
    .await;
    let session_id = create_session(&mut client).await;
    let (descriptors, render_descriptors) = fixture_state();
    env.set_ui_update(descriptors.clone(), render_descriptors.clone());

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "finish", "follow_up"),
        )
        .await;
    let mut events = collect_agent_ends(&mut client, 1).await;
    let update = tokio::time::timeout(Duration::from_secs(2), client.next_event())
        .await
        .expect("descriptor update event before timeout");
    events.push(update);
    let update = events
        .iter()
        .find(|params| matches!(params.event, SessionEvent::UiDescriptors { .. }))
        .expect("ui_descriptors event");
    match &update.event {
        SessionEvent::UiDescriptors {
            descriptors: emitted,
            render_descriptors: emitted_render,
        } => {
            assert_eq!(
                serde_json::to_value(emitted).unwrap(),
                json!([serde_json::to_value(&descriptors[0]).unwrap()])
            );
            assert_eq!(
                serde_json::to_value(emitted_render).unwrap(),
                serde_json::to_value(&render_descriptors).unwrap()
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot["ui_descriptors"],
        json!([serde_json::to_value(&descriptors[0]).unwrap()])
    );
    assert_eq!(
        snapshot["ui_render_descriptors"],
        serde_json::to_value(&render_descriptors).unwrap()
    );
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");
}

#[tokio::test]
async fn invalid_descriptor_updates_fail_closed_and_keep_previous_state() {
    let env = TestEnv::new(vec![]);
    let (descriptors, render_descriptors) = fixture_state();
    env.set_ui_state(descriptors.clone(), render_descriptors.clone());
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    env.set_ui_update(
        vec![
            descriptor("ext", "dup", UiSlot::Footer, "one"),
            descriptor("ext", "dup", UiSlot::Status, "two"),
        ],
        Vec::new(),
    );
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "finish", "follow_up"),
        )
        .await;
    let events = collect_agent_ends(&mut client, 1).await;
    assert!(
        events
            .iter()
            .all(|params| !matches!(params.event, SessionEvent::UiDescriptors { .. })),
        "invalid updates must not emit events: {events:?}"
    );

    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot["ui_descriptors"],
        serde_json::to_value(&descriptors).unwrap()
    );
    assert_eq!(
        snapshot["ui_render_descriptors"],
        serde_json::to_value(&render_descriptors).unwrap()
    );
}

#[tokio::test]
async fn resource_broker_commands_fail_closed_without_capabilities_and_publish_with_them() {
    let declaration = resource("ext", "panel");

    // Default client (no UI capabilities) rejects resource declarations.
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::DeclareResource {
        declaration: declaration.clone(),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, None).await;
    let session_id = create_session(&mut client).await;
    let error = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(error["code"], -32602);
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert_eq!(error["data"]["details"]["reason"], REASON_UI_UNSUPPORTED);

    // A rich resource-capable client can declare, see, and withdraw it.
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::DeclareResource {
        declaration: declaration.clone(),
    });
    env.push_extension_ui(ExtensionUiCommand::WithdrawResource {
        uri: declaration.uri.clone(),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(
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
    let declared = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(
        declared["output"],
        format!("resource declared {}", declaration.uri)
    );
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert_eq!(
        snapshot["ui_resources"],
        json!([serde_json::to_value(&declaration).unwrap()])
    );

    let withdrawn = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(
        withdrawn["output"],
        format!("resource withdrawn {}", declaration.uri)
    );
    let snapshot = load_snapshot(&mut client, &session_id).await;
    assert!(snapshot.get("ui_resources").is_none(), "{snapshot}");

    // Malformed declarations fail with invalid_ui_resource before negotiating.
    let env = TestEnv::new(vec![]);
    let mut invalid = resource("ext", "panel");
    invalid.uri = "https://ext/panel".to_string();
    env.push_extension_ui(ExtensionUiCommand::DeclareResource {
        declaration: invalid,
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(
        &mut client,
        Some(json!({"extension_ui": {"rich_ui": true, "ui_resources": true}})),
    )
    .await;
    let session_id = create_session(&mut client).await;
    let error = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert_eq!(
        error["data"]["details"]["reason"],
        REASON_INVALID_UI_RESOURCE
    );
}
