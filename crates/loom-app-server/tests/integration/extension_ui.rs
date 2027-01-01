use std::collections::BTreeMap;
use std::time::Duration;

use crate::common::extension_ui::{ExtensionUiCommand, ExtensionUiOutcome};
use crate::common::{TestClient, TestEnv, create_session, spawn_server, spawn_server_with};
use loom_core::ErrorKind;
use loom_protocol::{ExtensionUiAction, UiDocument, UiListItem, UiNode};
use serde_json::{Value, json};

fn document(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![
            UiNode::Text {
                text: "Pick a target".into(),
                link: Some("https://example.com".into()),
            },
            UiNode::Form {
                fields: vec![
                    UiNode::Select {
                        id: "target".into(),
                        label: "Target".into(),
                        options: vec!["staging".into(), "prod".into()],
                        default: Some("staging".into()),
                    },
                    UiNode::Confirm {
                        id: "confirm".into(),
                        label: "Proceed?".into(),
                        default: Some(false),
                    },
                ],
                submit_label: Some("Run".into()),
            },
        ],
        actions: Vec::new(),
    }
}

fn updated_document() -> UiDocument {
    UiDocument {
        title: Some("Updated".into()),
        body: vec![
            UiNode::List {
                items: vec![UiListItem {
                    label: "prod".into(),
                    detail: Some("production".into()),
                    link: None,
                }],
            },
            UiNode::Progress {
                label: Some("Deploying".into()),
                current: 1,
                total: Some(2),
            },
        ],
        actions: Vec::new(),
    }
}

fn invalid_document() -> UiDocument {
    UiDocument {
        title: Some("Broken".into()),
        body: vec![UiNode::Text {
            text: "bad link".into(),
            link: Some("javascript:alert(1)".into()),
        }],
        actions: Vec::new(),
    }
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

async fn next_notification(client: &mut TestClient, method: &str) -> Value {
    if let Some(position) = client
        .inbox
        .iter()
        .position(|message| message.get("method").and_then(Value::as_str) == Some(method))
    {
        return client.inbox.remove(position);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = client.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some(method) {
                return message;
            }
            if message.get("method").is_some() {
                client.inbox.push(message);
            } else {
                client.responses.push(message);
            }
        }
    })
    .await
    .expect("notification before timeout")
}

fn has_extension_ui_notification(client: &TestClient) -> bool {
    client.inbox.iter().any(|message| {
        message
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| method.starts_with("extension/ui/"))
    })
}

#[tokio::test]
async fn submitted_values_validate_and_resolve_idempotently() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: document("Deploy"),
        update: Some(updated_document()),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;

    let show = next_notification(&mut client, "extension/ui/show").await;
    let show_params = &show["params"];
    assert_eq!(show_params["session_id"], session_id);
    assert_eq!(show_params["extension"], "test-ext");
    assert_eq!(show_params["generation"], 1);
    assert_eq!(show_params["document"]["title"], "Deploy");
    let request_id = show_params["request_id"]
        .as_str()
        .expect("request id")
        .to_string();
    assert!(!request_id.is_empty());

    let update = next_notification(&mut client, "extension/ui/update").await;
    assert_eq!(update["params"]["request_id"], request_id);
    assert_eq!(update["params"]["document"]["title"], "Updated");

    // Wrong-session and unknown requests report resolved=false and leave the
    // pending request untouched.
    let wrong_session = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": "other-session",
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(
        wrong_session,
        json!({"request_id": request_id, "resolved": false})
    );
    let unknown = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": "missing",
                "action": "submitted",
                "values": {}
            }),
        )
        .await;
    assert_eq!(unknown, json!({"request_id": "missing", "resolved": false}));

    // Non-scalar response values fail closed and leave the request pending.
    let invalid_values = client
        .call_err(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted",
                "values": {"target": {"nested": true}}
            }),
        )
        .await;
    assert_eq!(invalid_values["code"], -32602);
    assert_eq!(invalid_values["data"]["kind"], "invalid_request");
    assert_eq!(
        invalid_values["data"]["details"]["reason"],
        "invalid_ui_values"
    );

    let resolved = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted",
                "values": {"target": "prod", "confirm": true}
            }),
        )
        .await;
    assert_eq!(
        resolved,
        json!({"request_id": request_id, "resolved": true})
    );
    let duplicate = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted",
                "values": {"target": "prod"}
            }),
        )
        .await;
    assert_eq!(
        duplicate,
        json!({"request_id": request_id, "resolved": false})
    );

    let command = client
        .wait_response(command_id)
        .await
        .expect("command succeeds");
    assert_eq!(command["output"], "ui command complete");
    let outcomes = env.extension_ui_outcomes();
    assert_eq!(outcomes.len(), 1);
    match &outcomes[0] {
        ExtensionUiOutcome::Response(response) => {
            assert_eq!(response.action, ExtensionUiAction::Submitted);
            assert_eq!(
                response.values,
                BTreeMap::from([
                    ("target".to_string(), json!("prod")),
                    ("confirm".to_string(), json!(true)),
                ])
            );
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn cancelled_resolution_completes_waiter() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: document("Deploy"),
        update: None,
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;

    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let resolved = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(
        resolved,
        json!({"request_id": request_id, "resolved": true})
    );
    let command = client
        .wait_response(command_id)
        .await
        .expect("command succeeds");
    assert_eq!(command["output"], "ui command complete");
    let outcomes = env.extension_ui_outcomes();
    match &outcomes[0] {
        ExtensionUiOutcome::Response(response) => {
            assert_eq!(response.action, ExtensionUiAction::Cancelled);
            assert!(response.values.is_empty());
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn capability_gating_fails_immediately_without_notification() {
    for capabilities in [None, Some(json!({"extension_ui": false})), Some(json!({}))] {
        let env = TestEnv::new(vec![]);
        env.push_extension_ui(ExtensionUiCommand::Submit {
            document: document("Deploy"),
            update: None,
        });
        let (mut client, _handle) = spawn_server(&env);
        initialize_with_capabilities(&mut client, capabilities).await;
        let session_id = create_session(&mut client).await;

        let error = tokio::time::timeout(
            Duration::from_secs(2),
            client.call_err(
                "command/run",
                json!({"session_id": session_id, "name": "ui"}),
            ),
        )
        .await
        .expect("unsupported capability must not hang");
        assert_eq!(error["code"], -32602);
        assert_eq!(error["data"]["kind"], "invalid_request");
        assert_eq!(
            error["data"]["details"]["reason"],
            "extension_ui_unsupported"
        );
        assert!(!has_extension_ui_notification(&client));
        assert!(client.inbox.is_empty());
        let outcomes = env.extension_ui_outcomes();
        assert!(matches!(
            &outcomes[0],
            ExtensionUiOutcome::Error {
                kind: ErrorKind::InvalidRequest,
                details: Some(details),
                ..
            } if details["reason"] == "extension_ui_unsupported"
        ));
        // No pending state was registered.
        let resolved = client
            .call(
                "extension/ui/resolve",
                json!({
                    "session_id": session_id,
                    "request_id": "anything",
                    "action": "cancelled"
                }),
            )
            .await;
        assert_eq!(resolved["resolved"], false);
    }
}

#[tokio::test]
async fn show_close_fails_waiter() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::ShowCloseWait {
        document: document("Deploy"),
        reason: Some("done".into()),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;

    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let close = next_notification(&mut client, "extension/ui/close").await;
    assert_eq!(close["params"]["request_id"], request_id);
    assert_eq!(close["params"]["reason"], "done");

    let error = client
        .wait_response(command_id)
        .await
        .expect_err("closed UI fails waiter");
    assert_eq!(error["data"]["kind"], "cancelled");
    assert_eq!(error["data"]["details"]["reason"], "done");
    let outcomes = env.extension_ui_outcomes();
    assert!(matches!(
        &outcomes[0],
        ExtensionUiOutcome::Error {
            kind: ErrorKind::Cancelled,
            details: Some(details),
            ..
        } if details["reason"] == "done"
    ));
    let after_close = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted",
                "values": {}
            }),
        )
        .await;
    assert_eq!(after_close["resolved"], false);
}

#[tokio::test]
async fn invalid_document_is_rejected_before_emitting() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: invalid_document(),
        update: None,
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    let error = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(error["code"], -32602);
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert_eq!(error["data"]["details"]["reason"], "invalid_ui_document");
    assert!(!has_extension_ui_notification(&client));
    assert!(client.inbox.is_empty());
    let outcomes = env.extension_ui_outcomes();
    assert!(matches!(
        &outcomes[0],
        ExtensionUiOutcome::Error {
            kind: ErrorKind::InvalidRequest,
            details: Some(details),
            ..
        } if details["reason"] == "invalid_ui_document"
    ));
}

#[tokio::test]
async fn invalid_update_is_rejected_before_emitting() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: document("Deploy"),
        update: Some(invalid_document()),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;

    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let error = client
        .wait_response(command_id)
        .await
        .expect_err("invalid update fails command");
    assert_eq!(error["code"], -32602);
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert_eq!(error["data"]["details"]["reason"], "invalid_ui_document");
    assert!(
        client
            .inbox
            .iter()
            .all(|message| message.get("method").and_then(Value::as_str)
                != Some("extension/ui/update")),
        "invalid update must not be emitted"
    );
    let outcomes = env.extension_ui_outcomes();
    assert!(matches!(
        &outcomes[0],
        ExtensionUiOutcome::Error {
            kind: ErrorKind::InvalidRequest,
            details: Some(details),
            ..
        } if details["reason"] == "invalid_ui_document"
    ));
    let resolved = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(resolved["resolved"], true);
}

#[tokio::test]
async fn wait_times_out_and_emits_close() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: document("Deploy"),
        update: None,
    });
    let config = env
        .server_config()
        .with_extension_ui_timeout(Duration::from_millis(100));
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;

    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let close = next_notification(&mut client, "extension/ui/close").await;
    assert_eq!(close["params"]["request_id"], request_id);
    assert_eq!(close["params"]["reason"], "timeout");

    let error = client
        .wait_response(command_id)
        .await
        .expect_err("timeout fails command");
    assert_eq!(error["data"]["kind"], "timeout");
    assert_eq!(error["data"]["details"]["reason"], "timeout");
    let outcomes = env.extension_ui_outcomes();
    assert!(matches!(
        &outcomes[0],
        ExtensionUiOutcome::Error {
            kind: ErrorKind::Timeout,
            details: Some(details),
            ..
        } if details["reason"] == "timeout"
    ));
    let late = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(late["resolved"], false);
}

#[tokio::test]
async fn session_delete_closes_pending_ui() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: document("Deploy"),
        update: None,
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    let command_id = client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;

    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let deleted = client
        .call("session/delete", json!({"session_id": session_id}))
        .await;
    assert_eq!(deleted["deleted"], true);
    let close = next_notification(&mut client, "extension/ui/close").await;
    assert_eq!(close["params"]["request_id"], request_id);
    assert_eq!(close["params"]["reason"], "session_deleted");

    let error = client
        .wait_response(command_id)
        .await
        .expect_err("deleted session fails waiter");
    assert_eq!(error["data"]["kind"], "cancelled");
    assert_eq!(error["data"]["details"]["reason"], "session_deleted");
    let outcomes = env.extension_ui_outcomes();
    assert!(matches!(
        &outcomes[0],
        ExtensionUiOutcome::Error {
            kind: ErrorKind::Cancelled,
            details: Some(details),
            ..
        } if details["reason"] == "session_deleted"
    ));
}

#[tokio::test]
async fn extension_reload_closes_pending_ui() {
    let env = TestEnv::new(vec![]);
    env.set_extension_reload_result(true);
    env.push_extension_ui(ExtensionUiCommand::ShowOnly {
        document: document("Deploy"),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert!(result["output"].as_str().unwrap().starts_with("ui shown "));
    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let reload = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(reload["reloaded"], true);
    let close = next_notification(&mut client, "extension/ui/close").await;
    assert_eq!(close["params"]["request_id"], request_id);
    assert_eq!(close["params"]["reason"], "extensions_reloaded");

    let resolved = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(resolved["resolved"], false);
}

#[tokio::test]
async fn extension_reload_noop_leaves_pending_ui_open() {
    let env = TestEnv::new(vec![]);
    env.set_extension_reload_result(false);
    env.push_extension_ui(ExtensionUiCommand::ShowOnly {
        document: document("Keep open"),
    });
    let (mut client, _handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert!(result["output"].as_str().unwrap().starts_with("ui shown "));
    let show = next_notification(&mut client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"].as_str().unwrap().to_string();
    let reload = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(reload["reloaded"], false);

    let resolved = client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "cancelled"
            }),
        )
        .await;
    assert_eq!(
        resolved["resolved"], true,
        "no-op extension/reload must leave pending extension UI open"
    );
}

#[tokio::test]
async fn connection_shutdown_closes_pending_ui() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: document("Deploy"),
        update: None,
    });
    let (mut client, handle) = spawn_server(&env);
    initialize_with_capabilities(&mut client, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut client).await;
    client
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    let show = next_notification(&mut client, "extension/ui/show").await;
    assert_eq!(show["params"]["session_id"], session_id);
    drop(client);

    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("server shutdown")
        .expect("join");
    assert!(outcome.is_ok());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let outcomes = env.extension_ui_outcomes();
        if !outcomes.is_empty() {
            assert!(matches!(
                &outcomes[0],
                ExtensionUiOutcome::Error {
                    kind: ErrorKind::Cancelled,
                    details: Some(details),
                    ..
                } if details["reason"] == "connection_closed"
            ));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "command task did not observe shutdown close"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
