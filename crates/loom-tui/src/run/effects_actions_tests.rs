use loom_app_client::{ClientConfig, connect_stream, methods};
use loom_protocol::{read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::BufReader;

use super::effects::{execute_effect, failure_outcome, open_session};
use crate::app::{RpcEffect, RpcOutcome, SessionTarget};

#[tokio::test]
async fn open_session_preserves_command_diagnostics() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server_io);
        let mut reader = BufReader::new(read);
        while let Ok(Some(frame)) = read_frame(&mut reader, 1024 * 1024).await {
            let req: Value = serde_json::from_slice(&frame).unwrap();
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap();
            let result = match method {
                methods::INITIALIZE => json!({
                    "server_info": {"name": "mock", "version": "0.1.0"},
                    "protocol_version": 1,
                    "capabilities": {"methods": [methods::SESSION_SUBSCRIBE, methods::COMMAND_LIST]}
                }),
                methods::SESSION_SUBSCRIBE => json!({
                    "snapshot": {
                        "session_id": "s-1",
                        "log_epoch": 1,
                        "seq": 1,
                        "status": "idle",
                        "info": {},
                        "messages": [],
                        "pending_interactions": []
                    },
                    "replayed": false
                }),
                methods::COMMAND_LIST => json!({
                    "commands": [],
                    "diagnostics": [{
                        "code": "collision",
                        "severity": "warning",
                        "path": "/ws/skills/a/SKILL.md",
                        "message": "skill overridden"
                    }]
                }),
                _ => json!({}),
            };
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
            write_frame(&mut write, &serde_json::to_string(&resp).unwrap())
                .await
                .unwrap();
        }
    });

    let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
        .await
        .unwrap();
    client.initialize().await.unwrap();
    let opened = open_session(&client, &SessionTarget::Resume("s-1".to_string()))
        .await
        .unwrap();
    assert_eq!(opened.command_diagnostics.len(), 1);
    assert_eq!(opened.command_diagnostics[0].message, "skill overridden");

    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn reload_resources_and_continue_effects_hit_wire_and_map_failures() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server_io);
        let mut reader = BufReader::new(read);
        while let Ok(Some(frame)) = read_frame(&mut reader, 1024 * 1024).await {
            let req: Value = serde_json::from_slice(&frame).unwrap();
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap().to_string();
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let result = match method.as_str() {
                methods::INITIALIZE => json!({
                    "server_info": {"name": "mock", "version": "0.1.0"},
                    "protocol_version": 1,
                    "capabilities": {"methods": [methods::RESOURCE_RELOAD, methods::SESSION_CONTINUE]}
                }),
                methods::RESOURCE_RELOAD => {
                    let _ = seen_tx.send((method, params));
                    json!({
                        "added": ["a"],
                        "updated": [],
                        "removed": [],
                        "invalid": [],
                        "generation": 2,
                        "diagnostics": [],
                        "model_index_changed": true,
                        "commands_changed": true
                    })
                }
                methods::SESSION_CONTINUE => {
                    let _ = seen_tx.send((method, params));
                    json!({
                        "session_id": "s-1",
                        "invocation_id": "inv-2",
                        "parent_invocation_id": "inv-1"
                    })
                }
                _ => json!({}),
            };
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
            write_frame(&mut write, &serde_json::to_string(&resp).unwrap())
                .await
                .unwrap();
        }
    });

    let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
        .await
        .unwrap();
    client.initialize().await.unwrap();

    let reload_outcome = execute_effect(RpcEffect::ReloadResources, &client, "s-1").await;
    assert!(matches!(
        reload_outcome,
        RpcOutcome::ResourcesReloaded { session_id, result: Ok(res) }
            if session_id == "s-1" && res.generation == 2
    ));
    let (m1, p1) = seen_rx.recv().await.unwrap();
    assert_eq!(m1, methods::RESOURCE_RELOAD);
    assert_eq!(p1["session_id"], "s-1");

    let continue_outcome = execute_effect(
        RpcEffect::ContinueSession {
            recovery_note: Some("check state".to_string()),
        },
        &client,
        "s-1",
    )
    .await;
    assert!(matches!(
        continue_outcome,
        RpcOutcome::Continued { session_id, result: Ok(res) }
            if session_id == "s-1" && res.invocation_id == "inv-2"
    ));
    let (m2, p2) = seen_rx.recv().await.unwrap();
    assert_eq!(m2, methods::SESSION_CONTINUE);
    assert_eq!(p2["session_id"], "s-1");
    assert_eq!(p2["recovery_note"], "check state");

    let err = loom_app_client::ClientError::Disconnected;
    assert!(matches!(
        failure_outcome(RpcEffect::ReloadResources, "s-1", err),
        RpcOutcome::ResourcesReloaded { session_id, result: Err(_) } if session_id == "s-1"
    ));
    assert!(matches!(
        failure_outcome(
            RpcEffect::ContinueSession { recovery_note: None },
            "s-1",
            loom_app_client::ClientError::Disconnected,
        ),
        RpcOutcome::Continued { session_id, result: Err(_) } if session_id == "s-1"
    ));

    server.abort();
    let _ = server.await;
}

#[cfg(unix)]
#[tokio::test]
async fn attach_file_rejects_fifo_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.txt");
    let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let (client_io, _server_io) = tokio::io::duplex(4096);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
        .await
        .unwrap();

    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        execute_effect(RpcEffect::AttachFile { path: fifo }, &client, "s-1"),
    )
    .await
    .expect("attach_file blocked on FIFO");
    match outcome {
        RpcOutcome::Attachment {
            result: Err(err), ..
        } => {
            assert!(err.to_string().contains("not a regular file"), "got: {err}");
        }
        other => panic!("expected regular-file rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn attach_file_rejects_directory_and_oversized_file() {
    let dir = tempfile::tempdir().unwrap();
    let huge = dir.path().join("huge.bin");
    let file = std::fs::File::create(&huge).unwrap();
    file.set_len(loom_app_client::MAX_ATTACHMENT_BYTES as u64 + 1)
        .unwrap();
    drop(file);

    let (client_io, _server_io) = tokio::io::duplex(4096);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
        .await
        .unwrap();

    let dir_outcome = execute_effect(
        RpcEffect::AttachFile {
            path: dir.path().to_path_buf(),
        },
        &client,
        "s-1",
    )
    .await;
    match dir_outcome {
        RpcOutcome::Attachment {
            result: Err(err), ..
        } => {
            assert!(err.to_string().contains("not a regular file"), "got: {err}");
        }
        other => panic!("expected directory rejection, got {other:?}"),
    }

    let huge_outcome = execute_effect(RpcEffect::AttachFile { path: huge }, &client, "s-1").await;
    match huge_outcome {
        RpcOutcome::Attachment {
            result: Err(err), ..
        } => {
            assert!(
                err.to_string().contains("exceeds maximum size"),
                "got: {err}"
            );
        }
        other => panic!("expected oversized-file rejection, got {other:?}"),
    }
}
