mod common;

use common::{TestEnv, spawn_server_with};
use loom_app_server::server::Outbound;
use loom_app_server::{BackendCapabilities, MethodOutcome};
use loom_protocol::jsonrpc::Notification;
use serde_json::{Value, json};

#[tokio::test]
async fn custom_methods_are_registered_advertised_and_dispatched() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_method("custom/echo", |_state, request| async move {
            Ok(MethodOutcome::Result(json!({
                "echo": request.params.unwrap_or(Value::Null)
            })))
        })
        .with_method("custom/stream", |state, request| async move {
            state
                .send_outbound(Outbound::Notification(
                    Notification::new("custom/notice").with_params(json!({"ready": true})),
                ))
                .await;
            state
                .send_result(request.id.clone(), json!({"streamed": true}))
                .await;
            Ok(MethodOutcome::Responded)
        });
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);

    let initialized = client.initialize().await;
    let methods = initialized["capabilities"]["methods"]
        .as_array()
        .expect("methods array");
    assert!(methods.iter().any(|method| method == "custom/echo"));
    assert!(methods.iter().any(|method| method == "custom/stream"));

    let echo = client.call("custom/echo", json!({"value": 42})).await;
    assert_eq!(echo, json!({"echo": {"value": 42}}));

    let streamed = client.call("custom/stream", json!({})).await;
    assert_eq!(streamed, json!({"streamed": true}));
    assert!(client.inbox.iter().any(|message| {
        message.get("method").and_then(Value::as_str) == Some("custom/notice")
            && message["params"]["ready"] == true
    }));

    let unknown = client.call_err("custom/missing", json!({})).await;
    assert_eq!(unknown["code"], -32601);
}

#[tokio::test]
async fn capabilities_filter_advertised_methods_and_reject_disabled_ones() {
    let env = TestEnv::new(vec![]);
    let capabilities = BackendCapabilities {
        attachments: false,
        steering: false,
        ui_descriptors: false,
        compaction_events: false,
        retry_events: false,
        durable_journal: false,
        media: vec![loom_core::MediaKind::Image],
        ..BackendCapabilities::default()
    };
    let config = env.server_config().with_capabilities(capabilities);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);

    let initialized = client.initialize().await;
    let served = &initialized["capabilities"];
    assert_eq!(served["attachments"], false);
    assert_eq!(served["media"], json!(["image"]));
    assert_eq!(served["steering"], json!([]));
    assert_eq!(served["compaction_events"], false);
    assert_eq!(served["retry_events"], false);
    assert_eq!(served["durable_journal"], false);
    assert!(served.get("ui_descriptors").is_none());
    assert!(served.get("ui_rich_documents").is_none());
    assert!(served.get("ui_resources").is_none());
    let methods: Vec<&str> = served["methods"]
        .as_array()
        .expect("methods array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for hidden in [
        "attachment/begin",
        "attachment/chunk",
        "attachment/commit",
        "attachment/abort",
        "artifact/read",
    ] {
        assert!(
            !methods.contains(&hidden),
            "{hidden} must not be advertised"
        );
    }
    for expected in ["model/list", "session/create"] {
        assert!(
            methods.contains(&expected),
            "{expected} must stay advertised"
        );
    }
    for hidden in [
        "files/search",
        "files/search/cancel",
        "extension/ui/resolve",
    ] {
        assert!(
            !methods.contains(&hidden),
            "{hidden} must be hidden when unconfigured or disabled"
        );
    }

    let attachment = client.call_err("attachment/begin", json!({})).await;
    assert_eq!(attachment["code"], -32601);

    let created = client.call("session/create", json!({})).await;
    assert!(created["session_id"].is_string());
    let requests = env.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].capabilities.attachments);
}

#[tokio::test]
async fn default_capabilities_match_previous_advertisement() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_workspace(loom_protocol::WorkspaceInfo {
            root: "/tmp/workspace".into(),
            name: None,
        });
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    let served = &initialized["capabilities"];
    assert_eq!(served["attachments"], true);
    assert_eq!(served["streaming"]["text"], true);
    assert_eq!(served["media"], json!(["image", "audio", "video", "file"]));
    assert_eq!(served["steering"], json!(["steer", "follow_up"]));
    assert_eq!(served["compaction_events"], true);
    assert_eq!(served["retry_events"], true);
    assert_eq!(
        served["ui_descriptors"],
        json!([
            "status",
            "widget",
            "header",
            "footer",
            "toast",
            "above_editor",
            "below_editor",
            "render"
        ])
    );
    assert_eq!(served["ui_rich_documents"], true);
    assert_eq!(served["ui_resources"], true);
    let methods = served["methods"].as_array().expect("methods array");
    let opt_in = [
        loom_protocol::methods::BOARD_LIST,
        loom_protocol::methods::BOARD_READ,
        loom_protocol::methods::BOARD_POST,
        loom_protocol::methods::BOARD_MARK_READ,
        loom_protocol::methods::ARTIFACT_LIST,
        loom_protocol::methods::TASK_LIST,
        loom_protocol::methods::TASK_READ_OUTPUT,
        loom_protocol::methods::TASK_STOP,
        loom_protocol::methods::TASK_SEND_INPUT,
    ];
    for expected in loom_protocol::methods::ALL {
        if opt_in.contains(expected) {
            assert!(
                !methods.iter().any(|method| method == expected),
                "opt-in method {expected} must be omitted by default"
            );
        } else {
            assert!(
                methods.iter().any(|method| method == expected),
                "missing default method {expected}"
            );
        }
    }
}
