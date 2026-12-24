mod common;

use common::{TestEnv, spawn_server, spawn_server_with};
use loom_protocol::WorkspaceInfo;
use loom_protocol::jsonrpc::Request;
use serde_json::{Value, json};

#[tokio::test]
async fn initialize_handshake_sequence_and_capabilities() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);

    // Any request before initialize is rejected with not_initialized, and the
    // numeric id is preserved.
    let before = client.call_err("session/create", json!({})).await;
    assert_eq!(before["code"], -32001);
    assert!(
        before["message"]
            .as_str()
            .unwrap()
            .contains("not initialized")
    );

    // Unsupported protocol version: invalid_request (-32600) with data
    // listing supported versions.
    let bad_version = client
        .call_err(
            "initialize",
            json!({
                "client_info": {"name": "c", "version": "1"},
                "protocol_version": 2
            }),
        )
        .await;
    assert_eq!(bad_version["code"], -32600);
    assert_eq!(bad_version["data"]["kind"], "invalid_request");
    assert_eq!(
        bad_version["data"]["details"]["supported_protocol_versions"],
        json!([1])
    );

    // A valid initialize succeeds after the rejected attempt.
    let result = client.initialize().await;
    assert_eq!(result["protocol_version"], 1);
    assert_eq!(result["api_version"], 1);
    assert_eq!(result["server_info"]["name"], "loom-app-server-test");
    assert_eq!(result["server_info"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(result["capabilities"]["attachments"], true);
    assert_eq!(result["capabilities"]["streaming"]["text"], true);
    assert_eq!(result["capabilities"]["streaming"]["thinking"], true);
    assert_eq!(result["capabilities"]["streaming"]["tool_input"], true);
    assert_eq!(result["capabilities"]["streaming"]["tool_output"], true);
    assert_eq!(
        result["capabilities"]["media"],
        json!(["image", "audio", "video", "file"])
    );
    assert_eq!(
        result["capabilities"]["steering"],
        json!(["steer", "follow_up"])
    );
    assert_eq!(result["capabilities"]["compaction_events"], true);
    assert_eq!(result["capabilities"]["retry_events"], true);
    assert_eq!(result["capabilities"]["durable_journal"], false);
    assert!(result.get("workspace").is_none());
    assert_eq!(
        result["capabilities"]["permission_modes"],
        json!(["default", "accept-edits", "bypass", "dont-ask"])
    );
    let methods = result["capabilities"]["methods"]
        .as_array()
        .expect("methods array");
    let method_names: Vec<&str> = methods.iter().filter_map(Value::as_str).collect();
    assert!(!method_names.contains(&"files/search"));
    assert!(!method_names.contains(&"files/search/cancel"));
    for expected in [
        "initialize",
        "model/list",
        "session/create",
        "session/load",
        "session/read",
        "session/subscribe",
        "session/unsubscribe",
        "session/resume",
        "session/continue",
        "session/prompt",
        "session/cancel",
        "session/compact",
        "session/list",
        "session/set_model",
        "session/set_permission_mode",
        "session/set_thinking",
        "session/fork",
        "session/tree",
        "session/history",
        "session/switch_leaf",
        "session/plan",
        "session/set_name",
        "session/delete",
        "interaction/resolve",
        "attachment/begin",
        "attachment/chunk",
        "attachment/commit",
        "attachment/abort",
        "artifact/read",
        "command/list",
        "command/run",
        "extension/list",
        "extension/reload",
        "extension/ui/resolve",
    ] {
        assert!(
            method_names.contains(&expected),
            "missing capability method {expected}"
        );
    }

    // A second initialize is rejected as invalid_state (-32003).
    let duplicate = client
        .call_err(
            "initialize",
            json!({
                "client_info": {"name": "c", "version": "1"},
                "protocol_version": 1
            }),
        )
        .await;
    assert_eq!(duplicate["code"], -32003);
}

#[tokio::test]
async fn initialize_reports_configured_workspace() {
    let env = TestEnv::new(vec![]);
    let config = env.server_config().with_workspace(WorkspaceInfo {
        root: "/tmp/project".into(),
        name: Some("project".into()),
    });
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let result = client.initialize().await;
    assert_eq!(
        result["workspace"],
        json!({"root": "/tmp/project", "name": "project"})
    );

    // Without a display name only `root` is serialized.
    let env = TestEnv::new(vec![]);
    let config = env.server_config().with_workspace(WorkspaceInfo {
        root: "/tmp/project".into(),
        name: None,
    });
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let result = client.initialize().await;
    assert_eq!(result["workspace"], json!({"root": "/tmp/project"}));
}

#[tokio::test]
async fn unknown_method_invalid_params_and_string_ids() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;

    let unknown = client.call_err("no/such_method", json!({})).await;
    assert_eq!(unknown["code"], -32601);

    let invalid_params = client
        .call_err("session/create", json!({"model": 42}))
        .await;
    assert_eq!(invalid_params["code"], -32602);
    assert!(
        invalid_params["message"]
            .as_str()
            .unwrap()
            .contains("invalid params")
    );

    // String request ids round-trip through the wire.
    let request = Request::new("abc-123", "no/such_method");
    client
        .send_line(&serde_json::to_string(&request).unwrap())
        .await;
    let response = client.read_raw().await;
    assert_eq!(response["id"], "abc-123");
    assert_eq!(response["error"]["code"], -32601);
}

#[tokio::test]
async fn malformed_inputs_get_null_id_errors_and_connection_continues() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);

    // Blank lines are skipped without a response.
    client.send_line("").await;
    client.send_line("   ").await;

    client.send_line("this is not json").await;
    let parse_error = client.read_raw().await;
    assert!(parse_error["id"].is_null());
    assert_eq!(parse_error["error"]["code"], -32700);

    // Batch arrays are rejected with invalid_request (-32600).
    client
        .send_line(r#"[{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}]"#)
        .await;
    let batch_error = client.read_raw().await;
    assert!(batch_error["id"].is_null());
    assert_eq!(batch_error["error"]["code"], -32600);

    // Invalid UTF-8 payload.
    client.send_bytes(&[0xff, 0xfe, b'\n']).await;
    let utf8_error = client.read_raw().await;
    assert!(utf8_error["id"].is_null());
    assert_eq!(utf8_error["error"]["code"], -32700);

    // Client responses and unknown notifications are ignored silently.
    client
        .send_line(r#"{"jsonrpc":"2.0","id":77,"result":{"ok":true}}"#)
        .await;
    client
        .send_line(r#"{"jsonrpc":"2.0","method":"unknown/notification","params":{}}"#)
        .await;

    // The connection still works afterwards.
    let result = client.initialize().await;
    assert_eq!(result["protocol_version"], 1);
}

#[tokio::test]
async fn pre_initialize_request_uses_null_id_when_id_unrecoverable() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client
        .send_line(r#"{"jsonrpc":"2.0","id":true,"method":"session/create"}"#)
        .await;
    let error = client.read_raw().await;
    assert!(error["id"].is_null());
    assert_eq!(error["error"]["code"], -32600);
}

#[tokio::test]
async fn oversized_frame_gets_error_response_then_connection_closes() {
    let env = TestEnv::new(vec![]);
    let mut config = env.server_config();
    config.max_frame_bytes = 256;
    let (mut client, handle) = spawn_server_with(&env, config, 16 * 1024);
    client.initialize().await;

    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"{}\"}}",
        "x".repeat(300)
    );
    client.send_line(&huge).await;
    let error = client.read_raw().await;
    assert!(error["id"].is_null());
    assert_eq!(error["error"]["code"], -32600);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("exceeds")
    );
    assert!(client.read_raw_opt().await.is_none());
    let outcome: Result<(), loom_core::LoomError> = handle.await.expect("join");
    assert!(outcome.is_ok());
}

#[tokio::test]
async fn clean_eof_ends_serve_ok() {
    let env = TestEnv::new(vec![]);
    let (client, handle) = spawn_server(&env);
    drop(client);
    let outcome = handle.await.expect("join");
    assert!(outcome.is_ok());
}

#[allow(dead_code)]
fn _assert_value(_: Value) {}
